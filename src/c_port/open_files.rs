// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause

//! Caller-buffered bookkeeping for open files, not a writable mount.
//!
//! A registry is scoped to one mount. Its owner must serialize operations,
//! keep every file and allocation registered, and invalidate allocator windows
//! when [`Registry::revision`] changes. A snapshot is only valid until the
//! next mutation. These records do not establish that the filesystem is
//! recovered, that identities are current, or that concurrent writes are safe.

use super::{Cache, allocator::InFlightChain};
use crate::types::{Error, Result};

/// An opaque, generation-checked identifier, scoped to one registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId {
    incarnation: u64,
    sequence: u64,
}

/// Location of an open file in its current metadata pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    pub pair: [u32; 2],
    pub id: u16,
}

/// A non-inline CTZ chain. Empty or inline files have no chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chain {
    pub head: u32,
    pub size: u32,
}

/// Caller-owned slot; its contents are managed exclusively by the registry.
pub struct FileSlot<'cache> {
    file: Option<TrackedFile<'cache>>,
}

impl FileSlot<'_> {
    pub const fn empty() -> Self {
        Self { file: None }
    }
}

struct TrackedFile<'cache> {
    id: FileId,
    identity: Option<Identity>,
    dirty: Option<Chain>,
    writing: Option<Chain>,
    inline_unpublished: bool,
    cache: Cache<'cache>,
}

/// Caller-owned reservation slot.
pub struct ReservationSlot {
    reservation: Option<(FileId, u32)>,
}

impl ReservationSlot {
    pub const fn empty() -> Self {
        Self { reservation: None }
    }
}

/// A snapshot for the existing allocator traversal interfaces.
pub struct Snapshot<'scratch, 'files> {
    pub revision: u64,
    pub chains: &'scratch [InFlightChain<'files>],
    pub reserved: &'scratch [u32],
}

/// Tracks file cache overlays, both C dirty/writing chains, and reservations.
///
/// The storage and cache buffers must remain owned by this mount. On uncertain
/// writes call [`Self::poison`]; create a new registry only after remount and
/// recovery, never by resetting this one. The owner must use a distinct,
/// nonzero incarnation for every registry, including after remount.
pub struct Registry<'slots, 'cache> {
    files: &'slots mut [FileSlot<'cache>],
    reservations: &'slots mut [ReservationSlot],
    block_count: u32,
    revision: u64,
    incarnation: u64,
    next_id: u64,
    poisoned: bool,
}

impl<'slots, 'cache> Registry<'slots, 'cache> {
    /// `incarnation` must never be reused by this filesystem's mount owner.
    pub fn new(
        files: &'slots mut [FileSlot<'cache>],
        reservations: &'slots mut [ReservationSlot],
        block_count: u32,
        incarnation: u64,
    ) -> Result<Self> {
        if block_count == 0
            || incarnation == 0
            || files.iter().any(|slot| slot.file.is_some())
            || reservations.iter().any(|slot| slot.reservation.is_some())
        {
            return Err(Error::InvalidConfig);
        }
        Ok(Self {
            files,
            reservations,
            block_count,
            revision: 0,
            incarnation,
            next_id: 1,
            poisoned: false,
        })
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn block_count(&self) -> u32 {
        self.block_count
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// An uncertain device write, sync, metadata commit, or failed fixup
    /// requires recovery. Existing records remain retained but unusable.
    pub fn poison(&mut self) {
        if !self.poisoned {
            if let Some(revision) = self.revision.checked_add(1) {
                self.revision = revision;
            }
        }
        self.poisoned = true;
    }

    fn check(&self) -> Result<()> {
        if self.poisoned {
            Err(Error::Unsupported)
        } else {
            Ok(())
        }
    }

    fn bump(&mut self) -> Result<()> {
        self.check()?;
        match self.revision.checked_add(1) {
            Some(revision) => {
                self.revision = revision;
                Ok(())
            }
            None => {
                self.poison();
                Err(Error::Unsupported)
            }
        }
    }

    fn index(&self, id: FileId) -> Result<usize> {
        self.files
            .iter()
            .position(|slot| slot.file.as_ref().is_some_and(|file| file.id == id))
            .ok_or(Error::BadFile)
    }

    fn valid_identity(&self, identity: Identity) -> bool {
        identity.pair[0] < self.block_count
            && identity.pair[1] < self.block_count
            && identity.pair[0] != identity.pair[1]
            && identity.id < 0x3ff
    }

    fn valid_chain(&self, chain: Chain) -> bool {
        chain.head < self.block_count && chain.size != 0
    }

    pub fn register(&mut self, identity: Identity, cache: Cache<'cache>) -> Result<FileId> {
        self.check()?;
        if !self.valid_identity(identity) {
            return Err(Error::Invalid);
        }
        let index = self
            .files
            .iter()
            .position(|slot| slot.file.is_none())
            .ok_or(Error::NoMemory)?;
        let next = match self.next_id.checked_add(1) {
            Some(next) => next,
            None => {
                self.poison();
                return Err(Error::Unsupported);
            }
        };
        self.bump()?;
        let id = FileId {
            incarnation: self.incarnation,
            sequence: self.next_id,
        };
        self.next_id = next;
        self.files[index].file = Some(TrackedFile {
            id,
            identity: Some(identity),
            dirty: None,
            writing: None,
            inline_unpublished: false,
            cache,
        });
        Ok(id)
    }

    pub fn identity(&self, id: FileId) -> Result<Option<Identity>> {
        self.check()?;
        Ok(self.files[self.index(id)?].file.as_ref().unwrap().identity)
    }

    /// Enumerate open-file identities so metadata code can calculate fixups.
    pub fn identities(&self) -> Result<impl Iterator<Item = (FileId, Option<Identity>)> + '_> {
        self.check()?;
        Ok(self
            .files
            .iter()
            .filter_map(|slot| slot.file.as_ref().map(|file| (file.id, file.identity))))
    }

    /// Atomically apply caller-computed metadata fixups. `None` detaches a
    /// removed file; its chains and reservations remain tracked. The metadata
    /// layer must compute all affected IDs, including splits and relocations.
    /// A failed or incomplete fixup after a commit requires poisoning.
    pub fn fixup(&mut self, updates: &[(FileId, Option<Identity>)]) -> Result<()> {
        self.check()?;
        for (i, (id, identity)) in updates.iter().enumerate() {
            self.index(*id)?;
            if identity.is_some_and(|identity| !self.valid_identity(identity))
                || updates[..i].iter().any(|(other, _)| other == id)
            {
                return Err(Error::Invalid);
            }
        }
        if !updates.is_empty() {
            self.bump()?;
            for (id, identity) in updates {
                let index = self.index(*id)?;
                self.files[index].file.as_mut().unwrap().identity = *identity;
            }
        }
        Ok(())
    }

    /// Update the dirty and writing CTZ roots. The caller must retain every
    /// unpublished live block in these chains or reservations throughout the
    /// transition. Clearing unpublished chains before verified publication is
    /// not permitted. This method does not validate CTZ reachability.
    pub fn set_chains(
        &mut self,
        id: FileId,
        dirty: Option<Chain>,
        writing: Option<Chain>,
    ) -> Result<()> {
        self.check()?;
        let index = self.index(id)?;
        if dirty.is_some_and(|chain| !self.valid_chain(chain))
            || writing.is_some_and(|chain| !self.valid_chain(chain))
        {
            return Err(Error::Invalid);
        }
        let file = self.files[index].file.as_ref().unwrap();
        if (file.dirty.is_some() && dirty.is_none() && file.dirty != writing)
            || (file.writing.is_some() && writing.is_none() && file.writing != dirty)
        {
            return Err(Error::Unsupported);
        }
        self.bump()?;
        let file = self.files[index].file.as_mut().unwrap();
        file.dirty = dirty;
        file.writing = writing;
        Ok(())
    }

    /// Retain an inline file with unpublished data until verified publication.
    /// Inline data does not contribute a CTZ chain to allocator snapshots.
    pub fn mark_inline_unpublished(&mut self, id: FileId) -> Result<()> {
        self.check()?;
        let index = self.index(id)?;
        self.bump()?;
        self.files[index].file.as_mut().unwrap().inline_unpublished = true;
        Ok(())
    }

    /// Mutable cache access invalidates allocator snapshots even if unchanged.
    /// Drop this borrow before taking a snapshot or allocating.
    pub fn cache_mut(&mut self, id: FileId) -> Result<&mut Cache<'cache>> {
        self.check()?;
        let index = self.index(id)?;
        self.bump()?;
        Ok(&mut self.files[index].file.as_mut().unwrap().cache)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        block_device::MemoryBlockDevice,
        c_port::{
            BlockIo, Geometry,
            allocator::{BlockAllocator, FilesystemTraversal, Lookahead, LookaheadAllocator},
            commit::Commit,
            ctz, metadata,
        },
        format::LFS_NULL,
        types::Config,
    };
    use alloc::vec::Vec;

    fn identity(id: u16) -> Identity {
        Identity { pair: [0, 1], id }
    }

    fn empty_chain<'a>() -> InFlightChain<'a> {
        InFlightChain {
            head: LFS_NULL,
            size: 0,
            pcache: None,
        }
    }

    #[test]
    fn snapshot_traverses_both_chains_and_per_file_cache_overlays() {
        let mut files = [FileSlot::empty(), FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty(), ReservationSlot::empty()];
        let mut first = [0; 128];
        let mut second = [0; 128];
        let mut read = [0; 128];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 1).unwrap();
        let a = registry
            .register(identity(1), Cache::new(&mut first))
            .unwrap();
        let b = registry
            .register(identity(2), Cache::new(&mut second))
            .unwrap();
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let mut io = BlockIo::new(
            &mut device,
            Geometry {
                read_size: 16,
                prog_size: 16,
                cache_size: 128,
            },
        )
        .unwrap();
        let mut rcache = Cache::new(&mut read);
        io.prog(
            registry.cache_mut(a).unwrap(),
            &mut rcache,
            false,
            11,
            0,
            &12u32.to_le_bytes(),
        )
        .unwrap();
        io.prog(
            registry.cache_mut(b).unwrap(),
            &mut rcache,
            false,
            9,
            0,
            &8u32.to_le_bytes(),
        )
        .unwrap();
        registry
            .set_chains(
                a,
                Some(Chain { head: 7, size: 1 }),
                Some(Chain {
                    head: 11,
                    size: 600,
                }),
            )
            .unwrap();
        registry
            .set_chains(b, Some(Chain { head: 9, size: 600 }), None)
            .unwrap();
        registry.reserve(a, 13).unwrap();
        registry.reserve(b, 14).unwrap();
        let mut chains = [empty_chain(), empty_chain(), empty_chain()];
        let mut reserved = [0; 2];
        let snapshot = registry.snapshot(&mut chains, &mut reserved).unwrap();
        assert_eq!(snapshot.revision, registry.revision());
        assert_eq!(snapshot.reserved, &[13, 14]);
        let mut visited = Vec::new();
        for chain in snapshot.chains {
            ctz::traverse(
                &mut io,
                chain.pcache,
                &mut rcache,
                chain.head,
                chain.size,
                &mut |block| {
                    visited.push(block);
                    Ok(())
                },
            )
            .unwrap();
        }
        visited.sort_unstable();
        assert_eq!(visited, [7, 8, 9, 11, 12]);
    }

    #[test]
    fn snapshot_excludes_unpublished_blocks_from_allocator() {
        let mut files = [FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty()];
        let mut file_cache = [0; 128];
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 1).unwrap();
        let id = registry
            .register(identity(0), Cache::new(&mut file_cache))
            .unwrap();
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let geometry = Geometry {
            read_size: 16,
            prog_size: 16,
            cache_size: 128,
        };
        let mut io = BlockIo::new(&mut device, geometry).unwrap();
        let mut rcache = Cache::new(&mut read);
        let mut pcache = Cache::new(&mut program);
        let commit = Commit::new_block(&mut io, &mut pcache, &mut rcache, 0, 0, None).unwrap();
        commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        let directory = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        io.prog(
            registry.cache_mut(id).unwrap(),
            &mut rcache,
            false,
            11,
            0,
            &12u32.to_le_bytes(),
        )
        .unwrap();
        registry
            .set_chains(
                id,
                Some(Chain { head: 7, size: 1 }),
                Some(Chain {
                    head: 11,
                    size: 600,
                }),
            )
            .unwrap();
        registry.reserve(id, 13).unwrap();
        let mut chains = [empty_chain(), empty_chain()];
        let mut reserved = [0];
        let snapshot = registry.snapshot(&mut chains, &mut reserved).unwrap();
        let traversal = FilesystemTraversal {
            disk_version: 0x0002_0001,
            in_flight: snapshot.chains,
            reserved: snapshot.reserved,
        };
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut bitmap).unwrap();
        let mut allocator = LookaheadAllocator::new(&mut lookahead, traversal);
        let mut allocated = Vec::new();
        for _ in 0..10 {
            allocated.push(
                allocator
                    .allocate(&mut io, &mut rcache, &directory)
                    .unwrap(),
            );
        }
        allocated.sort_unstable();
        assert_eq!(allocated, [2, 3, 4, 5, 6, 8, 9, 10, 14, 15]);
        assert_eq!(
            allocator.allocate(&mut io, &mut rcache, &directory),
            Err(Error::NoSpace)
        );
    }

    #[test]
    fn snapshot_scratch_can_be_reused_after_reserving_allocations() {
        let mut files = [FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty(), ReservationSlot::empty()];
        let mut file_cache = [0; 128];
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 1).unwrap();
        let id = registry
            .register(identity(0), Cache::new(&mut file_cache))
            .unwrap();
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let geometry = Geometry {
            read_size: 16,
            prog_size: 16,
            cache_size: 128,
        };
        let mut io = BlockIo::new(&mut device, geometry).unwrap();
        let mut rcache = Cache::new(&mut read);
        let mut pcache = Cache::new(&mut program);
        let commit = Commit::new_block(&mut io, &mut pcache, &mut rcache, 0, 0, None).unwrap();
        commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        let directory = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        io.prog(
            registry.cache_mut(id).unwrap(),
            &mut rcache,
            false,
            11,
            0,
            &12u32.to_le_bytes(),
        )
        .unwrap();
        registry
            .set_chains(
                id,
                None,
                Some(Chain {
                    head: 11,
                    size: 600,
                }),
            )
            .unwrap();
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut bitmap).unwrap();
        let mut reserved = [0; 2];
        for expected in [2, 3] {
            let block = registry
                .with_snapshot::<1, _>(&mut reserved, |snapshot| {
                    let traversal = FilesystemTraversal {
                        disk_version: 0x0002_0001,
                        in_flight: snapshot.chains,
                        reserved: snapshot.reserved,
                    };
                    LookaheadAllocator::new(&mut lookahead, traversal).allocate(
                        &mut io,
                        &mut rcache,
                        &directory,
                    )
                })
                .unwrap();
            assert_eq!(block, expected);
            registry.reserve(id, block).unwrap();
        }
    }

    #[test]
    fn scoped_snapshot_capacity_and_callback_errors_do_not_modify_registry() {
        let mut files = [FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty()];
        let mut cache = [0; 128];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 1).unwrap();
        let id = registry
            .register(identity(0), Cache::new(&mut cache))
            .unwrap();
        registry
            .set_chains(id, Some(Chain { head: 4, size: 1 }), None)
            .unwrap();
        registry.reserve(id, 5).unwrap();
        let revision = registry.revision();
        let mut called = false;
        let mut reserved = [77];
        assert_eq!(
            registry.with_snapshot::<0, _>(&mut reserved, |_| {
                called = true;
                Ok(())
            }),
            Err(Error::NoMemory)
        );
        assert!(!called);
        assert_eq!(reserved, [77]);
        assert_eq!(
            registry.with_snapshot::<1, _>(&mut [], |_| {
                called = true;
                Ok(())
            }),
            Err(Error::NoMemory)
        );
        assert!(!called);
        assert_eq!(
            registry.with_snapshot::<1, ()>(&mut reserved, |_| Err(Error::Io)),
            Err(Error::Io)
        );
        assert_eq!(registry.revision(), revision);
        assert!(!registry.is_poisoned());
        assert_eq!(registry.identity(id), Ok(Some(identity(0))));
        assert_eq!(
            registry.with_snapshot::<1, _>(&mut reserved, |snapshot| {
                assert_eq!(snapshot.chains[0].head, 4);
                assert_eq!(snapshot.reserved, &[5]);
                Ok(())
            }),
            Ok(())
        );
    }

    #[test]
    fn capacity_fixups_publication_and_stale_ids_fail_closed() {
        let mut files = [FileSlot::empty(), FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty()];
        let mut first = [0; 128];
        let mut second = [0; 128];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 42).unwrap();
        let a = registry
            .register(identity(1), Cache::new(&mut first))
            .unwrap();
        let b = registry
            .register(identity(2), Cache::new(&mut second))
            .unwrap();
        registry.mark_inline_unpublished(b).unwrap();
        assert!(matches!(registry.unregister(b), Err(Error::Unsupported)));
        registry
            .set_chains(
                a,
                Some(Chain { head: 4, size: 1 }),
                Some(Chain { head: 5, size: 1 }),
            )
            .unwrap();
        registry.reserve(a, 6).unwrap();
        assert_eq!(registry.available_reservations(), Ok(0));
        assert!(matches!(registry.unregister(a), Err(Error::Unsupported)));
        assert_eq!(registry.set_chains(a, None, None), Err(Error::Unsupported));
        let mut chains = [empty_chain()];
        let mut reserved = [99];
        assert!(matches!(
            registry.snapshot(&mut chains, &mut reserved),
            Err(Error::NoMemory)
        ));
        assert_eq!(chains[0].head, LFS_NULL);
        assert_eq!(reserved, [99]);
        let revision = registry.revision();
        assert_eq!(
            registry.fixup(&[(a, None), (b, Some(identity(0x3ff)))]),
            Err(Error::Invalid)
        );
        assert_eq!(registry.identity(a), Ok(Some(identity(1))));
        assert_eq!(registry.revision(), revision);
        registry
            .fixup(&[
                (a, None),
                (
                    b,
                    Some(Identity {
                        pair: [3, 2],
                        id: 8,
                    }),
                ),
            ])
            .unwrap();
        assert_eq!(registry.identity(a), Ok(None));
        registry.published(a).unwrap();
        let _cache = registry.unregister(a).unwrap();
        assert_eq!(registry.identity(a), Err(Error::BadFile));
        assert_eq!(
            registry.identity(b),
            Ok(Some(Identity {
                pair: [3, 2],
                id: 8
            }))
        );
        registry.published(b).unwrap();
        assert!(registry.unregister(b).is_ok());
    }

    #[test]
    fn poison_and_revision_exhaustion_require_remount() {
        let mut files = [FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty()];
        let mut cache = [0; 128];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 1).unwrap();
        let id = registry
            .register(identity(0), Cache::new(&mut cache))
            .unwrap();
        registry.reserve(id, 4).unwrap();
        assert_eq!(registry.reserve(id, 5), Err(Error::NoMemory));
        assert!(registry.is_poisoned());
        assert_eq!(registry.published(id), Err(Error::Unsupported));
        let mut chains = [];
        let mut reserved = [0];
        assert!(matches!(
            registry.snapshot(&mut chains, &mut reserved),
            Err(Error::Unsupported)
        ));
        registry.release_after_remount();
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 2).unwrap();
        let mut other = [0; 128];
        let next = registry
            .register(identity(0), Cache::new(&mut other))
            .unwrap();
        assert_ne!(id, next);
        assert_eq!(registry.identity(id), Err(Error::BadFile));
        registry.revision = u64::MAX;
        assert!(matches!(registry.cache_mut(next), Err(Error::Unsupported)));
        assert!(registry.is_poisoned());
    }
}

impl<'slots, 'cache> Registry<'slots, 'cache> {
    /// Available slots, to check before allocating a block.
    pub fn available_reservations(&self) -> Result<usize> {
        self.check()?;
        Ok(self
            .reservations
            .iter()
            .filter(|slot| slot.reservation.is_none())
            .count())
    }

    /// Check that a block is reserved by this open file.
    pub fn is_reserved(&self, id: FileId, block: u32) -> Result<bool> {
        self.check()?;
        self.index(id)?;
        Ok(self.reservations.iter().any(|slot| {
            slot.reservation
                .is_some_and(|(owner, reserved)| owner == id && reserved == block)
        }))
    }

    /// Record a fresh allocation before it can become visible to any rescan.
    /// A failed reservation poisons the registry because the block may already
    /// have been allocated and cannot safely be forgotten.
    pub fn reserve(&mut self, id: FileId, block: u32) -> Result<()> {
        self.check()?;
        let validation = (|| {
            self.index(id)?;
            if block >= self.block_count {
                return Err(Error::Invalid);
            }
            if self
                .reservations
                .iter()
                .any(|slot| slot.reservation.is_some_and(|(_, b)| b == block))
            {
                return Err(Error::AlreadyExists);
            }
            self.reservations
                .iter()
                .position(|slot| slot.reservation.is_none())
                .ok_or(Error::NoMemory)
        })();
        let index = match validation {
            Ok(index) => index,
            Err(error) => {
                self.poison();
                return Err(error);
            }
        };
        self.bump()?;
        self.reservations[index].reservation = Some((id, block));
        Ok(())
    }

    /// Only call after successful sync and verified metadata publication.
    /// Clears both chain records and all reservations for this file together.
    /// On any uncertain outcome poison instead and retain every reservation.
    pub fn published(&mut self, id: FileId) -> Result<()> {
        self.check()?;
        let index = self.index(id)?;
        self.bump()?;
        let file = self.files[index].file.as_mut().unwrap();
        file.dirty = None;
        file.writing = None;
        file.inline_unpublished = false;
        for slot in self.reservations.iter_mut() {
            if slot.reservation.is_some_and(|(owner, _)| owner == id) {
                slot.reservation = None;
            }
        }
        Ok(())
    }

    /// Close only after publication and release of all reservations.
    pub fn unregister(&mut self, id: FileId) -> Result<Cache<'cache>> {
        self.check()?;
        let index = self.index(id)?;
        let file = self.files[index].file.as_ref().unwrap();
        if file.inline_unpublished
            || file.dirty.is_some()
            || file.writing.is_some()
            || self
                .reservations
                .iter()
                .any(|slot| slot.reservation.is_some_and(|(owner, _)| owner == id))
        {
            return Err(Error::Unsupported);
        }
        self.bump()?;
        Ok(self.files[index].file.take().unwrap().cache)
    }

    /// Fill scratch arrays atomically, retaining both chains and each cache
    /// overlay. Too-small arrays fail without modifying either output.
    pub fn snapshot<'files, 'scratch>(
        &'files self,
        chains: &'scratch mut [InFlightChain<'files>],
        reserved: &'scratch mut [u32],
    ) -> Result<Snapshot<'scratch, 'files>>
    where
        'files: 'scratch,
    {
        self.check()?;
        let chain_count: usize = self
            .files
            .iter()
            .filter_map(|s| s.file.as_ref())
            .map(|f| usize::from(f.dirty.is_some()) + usize::from(f.writing.is_some()))
            .sum();
        let reserved_count = self
            .reservations
            .iter()
            .filter(|s| s.reservation.is_some())
            .count();
        if chains.len() < chain_count || reserved.len() < reserved_count {
            return Err(Error::NoMemory);
        }
        let mut i = 0;
        for file in self.files.iter().filter_map(|s| s.file.as_ref()) {
            for chain in [file.dirty, file.writing].into_iter().flatten() {
                chains[i] = InFlightChain {
                    head: chain.head,
                    size: chain.size,
                    pcache: Some(&file.cache),
                };
                i += 1;
            }
        }
        let mut i = 0;
        for (_, block) in self.reservations.iter().filter_map(|s| s.reservation) {
            reserved[i] = block;
            i += 1;
        }
        Ok(Snapshot {
            revision: self.revision,
            chains: &chains[..chain_count],
            reserved: &reserved[..reserved_count],
        })
    }

    /// Borrow a snapshot only for a callback, allowing the registry and
    /// reservation scratch to be reused immediately afterward. `N` is the
    /// maximum number of dirty plus writing chains, allocated on the stack.
    /// Callback errors leave the registry unchanged; the caller must poison it
    /// if the callback made allocation or device state uncertain.
    pub fn with_snapshot<const N: usize, R>(
        &self,
        reserved: &mut [u32],
        callback: impl for<'a> FnOnce(Snapshot<'a, 'a>) -> Result<R>,
    ) -> Result<R> {
        let mut chains = [const {
            InFlightChain {
                head: 0,
                size: 0,
                pcache: None,
            }
        }; N];
        let snapshot = self.snapshot(&mut chains, reserved)?;
        callback(snapshot)
    }

    /// Discard mount-local records only after the device has been remounted
    /// and recovered. The next registry must use a never-reused incarnation.
    pub fn release_after_remount(self) {
        for slot in self.files.iter_mut() {
            slot.file = None;
        }
        for slot in self.reservations.iter_mut() {
            slot.reservation = None;
        }
    }
}
