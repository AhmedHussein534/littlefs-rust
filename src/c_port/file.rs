// Derived from littlefs lfs.c's file read and write operations.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// See LICENSE-littlefs for the full license.

//! Caller-buffered file operations on one already-fetched metadata directory.

use super::{
    BlockIo, Cache,
    allocator::BlockAllocator,
    attributes::OpenAttribute,
    commit::{Commit, Source},
    ctz,
    metadata::{self, Directory, GlobalState, Query},
    open_files::{AutomaticChanges, MetadataChange, Registry, TrackedMutation, TrackedMutations},
};
use crate::{
    block_device::BlockDevice,
    format::{
        LFS_NULL, LFS_TYPE_CREATE, LFS_TYPE_CTZSTRUCT, LFS_TYPE_DELETE, LFS_TYPE_DIR,
        LFS_TYPE_DIRSTRUCT, LFS_TYPE_HARDTAIL, LFS_TYPE_INLINESTRUCT, LFS_TYPE_MOVESTATE,
        LFS_TYPE_REG, LFS_TYPE_SOFTTAIL, LFS_TYPE_SUPERBLOCK, LFS_TYPE_USERATTR, Tag,
    },
    types::{Error, Result},
};

const MAX_TAG_PAYLOAD: usize = 0x3fe;

/// File limits and metadata commit settings supplied by the mounted caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileConfig {
    pub disk_version: u32,
    pub file_max: u32,
    pub name_max: u32,
    pub inline_max: usize,
    pub metadata_max: Option<usize>,
    /// Erase-cycle interval for metadata relocation; negative disables it.
    /// Zero is invalid, matching littlefs configuration.
    pub block_cycles: i32,
}

impl FileConfig {
    /// Whether the next compaction should relocate this metadata pair.
    ///
    /// This matches littlefs v2.9's revision trigger and excludes the fixed
    /// superblock pair. Call before compaction or splitting; a `true` result
    /// requires reference-safe relocation before retrying the mutation.
    pub fn metadata_relocation_due(self, directory: &Directory) -> Result<bool> {
        if self.block_cycles == 0 {
            return Err(Error::InvalidConfig);
        }
        if self.block_cycles < 0 || directory.pair == [0, 1] || directory.pair == [1, 0] {
            return Ok(false);
        }
        let period = ((self.block_cycles as u32) + 1) | 1;
        Ok(directory.revision.wrapping_add(1) % period == 0)
    }
}

/// The kind of entry described by [`FileStat`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Regular,
}

/// Stat information for a regular file in a fetched metadata directory.
///
/// The file name is copied into the buffer supplied to [`File::stat`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    pub id: u16,
    pub kind: FileKind,
    pub size: u32,
    pub name_len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Storage {
    Inline,
    Ctz { head: u32 },
}

/// A file descriptor addressed by its ID in a fetched metadata directory.
///
/// The caller owns live-block traversal, caches, and the device. After a
/// successful mutation, replace both this descriptor and the supplied
/// directory with the returned values before doing further operations.
/// Insertions and removals shift IDs, so reopen other descriptors afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct File {
    id: u16,
    size: u32,
    storage: Storage,
    global: Option<GlobalState>,
}

impl File {
    /// Opens a regular file by its metadata ID.
    pub fn open<D: BlockDevice>(
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        global: Option<GlobalState>,
        id: u16,
    ) -> Result<Self> {
        let reg = match get_tag(io, rcache, directory, global, LFS_TYPE_REG, id, &mut []) {
            Ok(tag) => tag,
            Err(Error::NotFound) => {
                return match get_tag(io, rcache, directory, global, LFS_TYPE_DIR, id, &mut []) {
                    Ok(_) => Err(Error::IsDir),
                    Err(Error::NotFound) => Err(Error::NotFound),
                    Err(error) => Err(error),
                };
            }
            Err(error) => return Err(error),
        };
        if Tag(reg).type3() != LFS_TYPE_REG {
            return Err(Error::Corrupt);
        }

        let mut payload = [0; 8];
        let struct_tag = get_struct_tag(io, rcache, directory, global, id, 0, &mut payload)?;
        match Tag(struct_tag).type3() {
            LFS_TYPE_INLINESTRUCT => Ok(Self {
                id,
                size: Tag(struct_tag).size() as u32,
                storage: Storage::Inline,
                global,
            }),
            LFS_TYPE_CTZSTRUCT => {
                if Tag(struct_tag).size() != 8 {
                    return Err(Error::Corrupt);
                }
                let head = u32::from_le_bytes(payload[..4].try_into().unwrap());
                let size = u32::from_le_bytes(payload[4..].try_into().unwrap());
                if size != 0 && head as usize >= io.device.config().block_count {
                    return Err(Error::Corrupt);
                }
                Ok(Self {
                    id,
                    size,
                    storage: Storage::Ctz { head },
                    global,
                })
            }
            _ => Err(Error::Corrupt),
        }
    }

    pub fn id(self) -> u16 {
        self.id
    }

    pub fn size(self) -> u32 {
        self.size
    }

    pub fn is_inline(self) -> bool {
        matches!(self.storage, Storage::Inline)
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn ctz_chain(self) -> Option<super::open_files::Chain> {
        match self.storage {
            Storage::Ctz { head } if self.size != 0 => Some(super::open_files::Chain {
                head,
                size: self.size,
            }),
            Storage::Inline | Storage::Ctz { .. } => None,
        }
    }

    /// Reads this file's name and returns its stat information.
    ///
    /// Returns [`Error::OutOfBounds`](crate::types::Error::OutOfBounds) without
    /// modifying `name` if it cannot hold the complete name. Directory entries
    /// and path-based lookup are not available in this low-level API.
    pub fn stat<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        name: &mut [u8],
    ) -> Result<FileStat> {
        let tag = get_tag(
            io,
            rcache,
            directory,
            self.global,
            LFS_TYPE_REG,
            self.id,
            &mut [],
        )?;
        let name_len = Tag(tag).size() as usize;
        if name_len > name.len() {
            return Err(Error::OutOfBounds);
        }
        let copied_tag = get_tag(
            io,
            rcache,
            directory,
            self.global,
            LFS_TYPE_REG,
            self.id,
            &mut name[..name_len],
        )?;
        if copied_tag != tag || Tag(copied_tag).type3() != LFS_TYPE_REG {
            return Err(Error::Corrupt);
        }
        Ok(FileStat {
            id: self.id,
            kind: FileKind::Regular,
            size: self.size,
            name_len,
        })
    }

    /// Reads up to `out.len()` bytes starting at `offset`.
    pub fn read_at<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        offset: usize,
        out: &mut [u8],
    ) -> Result<usize> {
        let size = self.size as usize;
        if offset >= size || out.is_empty() {
            return Ok(0);
        }
        let wanted = core::cmp::min(out.len(), size - offset);
        match self.storage {
            Storage::Inline => {
                let tag = get_struct_tag(
                    io,
                    rcache,
                    directory,
                    self.global,
                    self.id,
                    offset,
                    &mut out[..wanted],
                )?;
                if Tag(tag).type3() != LFS_TYPE_INLINESTRUCT {
                    return Err(Error::Corrupt);
                }
                Ok(wanted)
            }
            Storage::Ctz { head } => {
                let mut copied = 0;
                while copied < wanted {
                    let position =
                        u32::try_from(offset + copied).map_err(|_| Error::OutOfBounds)?;
                    let (block, block_off) =
                        ctz::find(io, None, rcache, head, self.size, position)?;
                    let len =
                        core::cmp::min(wanted - copied, io.device.config().block_size - block_off);
                    io.read(
                        None,
                        rcache,
                        len,
                        block,
                        block_off,
                        &mut out[copied..copied + len],
                    )?;
                    copied += len;
                }
                Ok(copied)
            }
        }
    }

    /// Creates a file at its sorted metadata ID in an unsplit directory.
    ///
    /// The caller must ensure the pair is not part of a split directory,
    /// including its final segment (which cannot be identified from its tail).
    pub fn create<D: BlockDevice>(
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        name: &[u8],
        data: &[u8],
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        mut allocate: impl BlockAllocator<D>,
    ) -> Result<(Directory, Self)> {
        validate_name(name, config.name_max)?;
        if directory.split {
            return Err(Error::Unsupported);
        }
        let lookup = metadata::lookup_name(io, rcache, directory, None, name)?;
        if lookup.entry_type.is_some() {
            return Err(Error::AlreadyExists);
        }
        if directory.count >= 0x3ff {
            return Err(Error::NoSpace);
        }
        let id = lookup.id;
        publish(
            io,
            pcache,
            rcache,
            directory,
            id,
            Some(name),
            data.len(),
            scratch,
            config,
            seed,
            None,
            &[],
            |_, _, offset, out| {
                let end = offset.checked_add(out.len()).ok_or(Error::NoSpace)?;
                out.copy_from_slice(data.get(offset..end).ok_or(Error::Corrupt)?);
                Ok(())
            },
            &mut allocate,
        )
    }

    /// Create in an unsplit directory and apply the derived insertion fixup.
    /// All safety restrictions of `create` remain in force.
    pub fn create_tracked<D: BlockDevice>(
        registry: &mut Registry<'_, '_>,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        name: &[u8],
        data: &[u8],
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<TrackedMutation<(Directory, Self)>> {
        validate_name(name, config.name_max)?;
        if directory.split {
            return Err(Error::Unsupported);
        }
        let lookup = metadata::lookup_name(io, rcache, directory, None, name)?;
        if lookup.entry_type.is_some() {
            return Err(Error::AlreadyExists);
        }
        let change = MetadataChange::Insert {
            pair: directory.pair,
            id: lookup.id,
        };
        let value = registry.metadata_transaction(&[change], |_| {
            Self::create(
                io, pcache, rcache, directory, name, data, scratch, config, seed, allocate,
            )
        })?;
        Ok(TrackedMutation { value, change })
    }

    /// Creates a file in the appropriate segment of a sorted hard-tail chain.
    ///
    /// `directory` must be the freshly fetched chain head, and `global` must be
    /// the complete normalized mount-time state. The caller must ensure a
    /// stable, consistent filesystem and reopen all affected handles after
    /// mutation. No automatic splitting, relocation, or recovery is performed.
    pub fn create_in_chain<D: BlockDevice>(
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        global: GlobalState,
        name: &[u8],
        data: &[u8],
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        mut allocate: impl BlockAllocator<D>,
    ) -> Result<(Directory, Self)> {
        validate_name(name, config.name_max)?;
        global.require_no_pending_state()?;
        let mut lookup_seed = seed;
        let found = metadata::lookup_name_chain(
            io,
            rcache,
            directory,
            Some(global),
            name,
            config.disk_version,
            &mut lookup_seed,
        )?;
        if found.entry_type.is_some() {
            return Err(Error::AlreadyExists);
        }
        if found.directory.count >= 0x3ff {
            return Err(Error::NoSpace);
        }
        publish(
            io,
            pcache,
            rcache,
            &found.directory,
            found.id,
            Some(name),
            data.len(),
            scratch,
            config,
            seed,
            Some(global),
            &[],
            |_, _, offset, out| {
                let end = offset.checked_add(out.len()).ok_or(Error::NoSpace)?;
                out.copy_from_slice(data.get(offset..end).ok_or(Error::Corrupt)?);
                Ok(())
            },
            &mut allocate,
        )
    }

    /// Create in a chain and apply the selected segment's insertion fixup.
    /// All safety restrictions of `create_in_chain` remain in force.
    pub fn create_in_chain_tracked<D: BlockDevice>(
        registry: &mut Registry<'_, '_>,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        global: GlobalState,
        name: &[u8],
        data: &[u8],
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<TrackedMutation<(Directory, Self)>> {
        validate_name(name, config.name_max)?;
        global.require_no_pending_state()?;
        let mut lookup_seed = seed;
        let lookup = metadata::lookup_name_chain(
            io,
            rcache,
            directory,
            Some(global),
            name,
            config.disk_version,
            &mut lookup_seed,
        )?;
        if lookup.entry_type.is_some() {
            return Err(Error::AlreadyExists);
        }
        let change = MetadataChange::Insert {
            pair: lookup.directory.pair,
            id: lookup.id,
        };
        let value = registry.metadata_transaction(&[change], |_| {
            Self::create_in_chain(
                io, pcache, rcache, directory, global, name, data, scratch, config, seed, allocate,
            )
        })?;
        Ok(TrackedMutation { value, change })
    }

    /// Create in a chain, splitting the selected segment when compaction alone
    /// cannot fit the new entry. The root superblock remains in the head.
    ///
    /// In addition to `create_in_chain`'s requirements, the caller must ensure
    /// that metadata contains only the supported v2.9 tags and that the
    /// allocator reserves every allocation until the transaction completes.
    /// No handles or cursors may be active. After any error discard caches and
    /// remount/rebuild allocation state; the split may already be committed.
    /// This does not relocate bad blocks or repair pending global state.
    pub fn create_in_chain_with_split<D: BlockDevice>(
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        global: GlobalState,
        name: &[u8],
        data: &[u8],
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<(Directory, Self)> {
        Self::create_in_chain_with_split_reported(
            io, pcache, rcache, directory, global, name, data, scratch, config, seed, allocate,
        )
        .map(|(value, _)| value)
    }

    /// Create with an automatically applied insert and, if needed, split plan.
    /// All safety restrictions of `create_in_chain_with_split` still apply.
    pub fn create_in_chain_with_split_tracked<D: BlockDevice>(
        registry: &mut Registry<'_, '_>,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        global: GlobalState,
        name: &[u8],
        data: &[u8],
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<TrackedMutations<(Directory, Self)>> {
        let (value, changes) = registry.metadata_reported_transaction(|_| {
            Self::create_in_chain_with_split_reported(
                io, pcache, rcache, directory, global, name, data, scratch, config, seed, allocate,
            )
        })?;
        Ok(TrackedMutations { value, changes })
    }

    pub(super) fn create_in_chain_with_split_reported<D: BlockDevice>(
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        global: GlobalState,
        name: &[u8],
        data: &[u8],
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        mut allocate: impl BlockAllocator<D>,
    ) -> Result<((Directory, Self), AutomaticChanges)> {
        validate_name(name, config.name_max)?;
        global.require_no_pending_state()?;
        if data.len() > config.file_max as usize {
            return Err(Error::FileTooLarge);
        }
        let mut lookup_seed = seed;
        let found = metadata::lookup_name_chain(
            io,
            rcache,
            directory,
            Some(global),
            name,
            config.disk_version,
            &mut lookup_seed,
        )?;
        if found.entry_type.is_some() {
            return Err(Error::AlreadyExists);
        }
        let current = found.directory;
        let block_size = io.device.config().block_size;
        let limit = config.metadata_max.unwrap_or(block_size);
        if block_size < 128
            || limit < 128
            || limit > block_size
            || limit % io.geometry.prog_size != 0
        {
            return Err(Error::InvalidConfig);
        }
        let fixed = 8usize.checked_add(name.len()).ok_or(Error::NoSpace)?;
        let inline = data.is_empty()
            || (data.len() <= config.inline_max.min(MAX_TAG_PAYLOAD)
                && data.len() <= scratch.len());
        let needed = if data.is_empty() {
            fixed.checked_add(4)
        } else if inline {
            fixed.checked_add(4 + data.len().min(8))
        } else {
            if scratch.is_empty() {
                return Err(Error::InvalidConfig);
            }
            fixed.checked_add(12)
        }
        .ok_or(Error::NoSpace)?;
        let has_attrs = metadata::has_user_attributes(io, rcache, &current)?;
        let total = split_copy_range(
            io,
            pcache,
            rcache,
            &current,
            0,
            current.count,
            has_attrs,
            None,
        )?;
        let capacity = metadata_capacity(limit, 4, config.disk_version);
        let old_tail = usize::from(current.tail[0] != LFS_NULL) * 12;
        let mut share = GlobalState::default();
        metadata::xor_global_state(io, rcache, &current, &mut share)?;
        let share_size = usize::from(share != GlobalState::default()) * 16;
        let prog_size = io.geometry.prog_size;
        let fits_append = |size: usize| {
            size <= capacity
                && size
                    .checked_add(24)
                    .and_then(|n| n.checked_add(prog_size - 1))
                    .map(|n| n / prog_size * prog_size)
                    .is_some_and(|offset| {
                        metadata_capacity(limit, offset, config.disk_version) >= needed
                    })
        };
        if current.count < 0x3ff
            && total
                .checked_add(old_tail + share_size)
                .is_some_and(fits_append)
        {
            return publish(
                io,
                pcache,
                rcache,
                &current,
                found.id,
                Some(name),
                data.len(),
                scratch,
                config,
                seed,
                Some(global),
                &[],
                |_, _, offset, out| {
                    let end = offset.checked_add(out.len()).ok_or(Error::NoSpace)?;
                    out.copy_from_slice(data.get(offset..end).ok_or(Error::Corrupt)?);
                    Ok(())
                },
                &mut allocate,
            )
            .map(|value| {
                (
                    value,
                    AutomaticChanges::One([MetadataChange::Insert {
                        pair: current.pair,
                        id: found.id,
                    }]),
                )
            });
        }

        let mut choice: Option<(usize, u16)> = None;
        let mut head = 0usize;
        for split in 1..current.count {
            head = head
                .checked_add(split_copy_range(
                    io,
                    pcache,
                    rcache,
                    &current,
                    split - 1,
                    split,
                    has_attrs,
                    None,
                )?)
                .ok_or(Error::NoSpace)?;
            let tail = total.checked_sub(head).ok_or(Error::Corrupt)?;
            let head_size = head.checked_add(12 + share_size).ok_or(Error::NoSpace)?;
            let tail_size = tail.checked_add(old_tail).ok_or(Error::NoSpace)?;
            let score = head_size.max(tail_size);
            if score <= capacity
                && fits_append(if found.id < split {
                    head_size
                } else {
                    tail_size
                })
                && choice.is_none_or(|(best, _)| score < best)
            {
                choice = Some((score, split));
            }
        }
        let split = choice.ok_or(Error::NoSpace)?.1;
        allocate.begin()?;
        let result = (|| {
            let (head, tail) = loop {
                let a = allocate.allocate(io, rcache, &current)?;
                let b = allocate.allocate(io, rcache, &current)?;
                let mut attempt = super::allocator::MetadataAttempt::new(&mut *io.device, [a, b]);
                let outcome = {
                    let mut traced = BlockIo::new(&mut attempt, io.geometry)?;
                    split_directory(
                        &mut traced,
                        pcache,
                        rcache,
                        &current,
                        global,
                        split,
                        [a, b],
                        config,
                        seed,
                    )
                };
                match outcome {
                    Ok(pair) => break pair,
                    Err(Error::Corrupt)
                        if attempt.can_retry()
                            && allocate.retry_bad_block(a)
                            && allocate.retry_bad_block(b) =>
                    {
                        pcache.zero();
                        rcache.drop_contents();
                    }
                    Err(error) => return Err(error),
                }
            };
            let (selected, id) = if found.id < split {
                (head, found.id)
            } else {
                (tail, found.id - split)
            };
            publish_inner(
                io,
                pcache,
                rcache,
                &selected,
                id,
                Some(name),
                data.len(),
                scratch,
                config,
                seed,
                Some(global),
                &[],
                |_, _, offset, out| {
                    let end = offset.checked_add(out.len()).ok_or(Error::NoSpace)?;
                    out.copy_from_slice(data.get(offset..end).ok_or(Error::Corrupt)?);
                    Ok(())
                },
                &mut allocate,
            )
            .map(|value| {
                (
                    value,
                    AutomaticChanges::Two([
                        MetadataChange::Split {
                            pair: current.pair,
                            tail: tail.pair,
                            at: split,
                        },
                        MetadataChange::Insert {
                            pair: selected.pair,
                            id,
                        },
                    ]),
                )
            })
        })();
        if result.is_err() {
            allocate.failed();
        }
        result
    }

    /// Replaces all file contents with `data`.
    pub fn replace<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        data: &[u8],
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        mut allocate: impl BlockAllocator<D>,
    ) -> Result<(Directory, Self)> {
        self.rewrite(
            io,
            pcache,
            rcache,
            directory,
            data.len(),
            scratch,
            config,
            seed,
            &[],
            |_, _, offset, out| {
                let end = offset.checked_add(out.len()).ok_or(Error::NoSpace)?;
                out.copy_from_slice(data.get(offset..end).ok_or(Error::Corrupt)?);
                Ok(())
            },
            &mut allocate,
        )
    }

    /// Writes at `offset`, preserving unaffected bytes and filling any gap
    /// with zero bytes.
    pub fn write_at<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        offset: usize,
        data: &[u8],
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        mut allocate: impl BlockAllocator<D>,
    ) -> Result<(Directory, Self)> {
        self.write_at_inner(
            io,
            pcache,
            rcache,
            directory,
            offset,
            data,
            scratch,
            config,
            seed,
            &mut allocate,
        )
    }

    fn write_at_inner<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        offset: usize,
        data: &[u8],
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        allocate: &mut impl BlockAllocator<D>,
    ) -> Result<(Directory, Self)> {
        if data.is_empty() {
            return Ok((*directory, *self));
        }
        let patch_end = offset.checked_add(data.len()).ok_or(Error::FileTooLarge)?;
        let new_size = core::cmp::max(self.size as usize, patch_end);
        self.rewrite(
            io,
            pcache,
            rcache,
            directory,
            new_size,
            scratch,
            config,
            seed,
            &[],
            |io, rcache, source_off, out| {
                out.fill(0);
                let source_end = source_off.checked_add(out.len()).ok_or(Error::NoSpace)?;
                let old_len =
                    core::cmp::min(out.len(), (self.size as usize).saturating_sub(source_off));
                if old_len > 0
                    && self.read_at(io, rcache, directory, source_off, &mut out[..old_len])?
                        != old_len
                {
                    return Err(Error::Corrupt);
                }
                let start = core::cmp::max(source_off, offset);
                let end = core::cmp::min(source_end, patch_end);
                if start < end {
                    out[start - source_off..end - source_off]
                        .copy_from_slice(&data[start - offset..end - offset]);
                }
                Ok(())
            },
            allocate,
        )
    }

    /// Appends bytes by copy-on-write; the old file remains visible until the
    /// replacement metadata commit succeeds.
    pub fn append<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        data: &[u8],
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        mut allocate: impl BlockAllocator<D>,
    ) -> Result<(Directory, Self)> {
        self.write_at_inner(
            io,
            pcache,
            rcache,
            directory,
            self.size as usize,
            data,
            scratch,
            config,
            seed,
            &mut allocate,
        )
    }

    /// Changes the file length. Extensions contain zero bytes.
    pub fn truncate<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        new_size: usize,
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        mut allocate: impl BlockAllocator<D>,
    ) -> Result<(Directory, Self)> {
        if new_size == self.size as usize {
            return Ok((*directory, *self));
        }
        self.rewrite(
            io,
            pcache,
            rcache,
            directory,
            new_size,
            scratch,
            config,
            seed,
            &[],
            |io, rcache, source_off, out| {
                out.fill(0);
                let old_len =
                    core::cmp::min(out.len(), (self.size as usize).saturating_sub(source_off));
                if old_len > 0
                    && self.read_at(io, rcache, directory, source_off, &mut out[..old_len])?
                        != old_len
                {
                    return Err(Error::Corrupt);
                }
                Ok(())
            },
            &mut allocate,
        )
    }

    /// Removes the file record. Its data blocks become reclaimable to the
    /// caller's allocator after the updated directory is accepted.
    pub fn remove<D: BlockDevice>(
        self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        config: FileConfig,
        seed: u32,
        mut allocate: impl BlockAllocator<D>,
    ) -> Result<Directory> {
        allocate.begin()?;
        let result = (|| {
            Self::open(io, rcache, directory, self.global, self.id)?;
            let metadata_limit = config.metadata_max.unwrap_or(io.device.config().block_size);
            let mut current_directory = *directory;
            if !current_directory.erased
                || metadata_capacity(
                    metadata_limit,
                    current_directory.offset,
                    config.disk_version,
                ) < 4
            {
                current_directory = compact_directory(
                    io,
                    pcache,
                    rcache,
                    &current_directory,
                    self.global,
                    config,
                    seed,
                )?;
            }
            let updated = commit_metadata_attrs(
                io,
                pcache,
                rcache,
                &current_directory,
                self.global,
                config,
                seed,
                &[(Tag::new(LFS_TYPE_DELETE, self.id, 0).0, Source::Memory(&[]))],
            )?;
            allocate.committed();
            Ok(updated)
        })();
        if result.is_err() {
            allocate.failed();
        }
        result
    }

    /// Remove a file and apply the deletion fixup. Detached registry entries
    /// retain their reservations; `remove`'s safety restrictions still apply.
    pub fn remove_tracked<D: BlockDevice>(
        self,
        registry: &mut Registry<'_, '_>,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        config: FileConfig,
        seed: u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<TrackedMutation<Directory>> {
        let change = MetadataChange::Remove {
            pair: directory.pair,
            id: self.id,
        };
        let value = registry.metadata_transaction(&[change], |_| {
            self.remove(io, pcache, rcache, directory, config, seed, allocate)
        })?;
        Ok(TrackedMutation { value, change })
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    fn snapshot_commit_size(
        chain: Option<super::open_files::Chain>,
        inline_len: usize,
        attrs: &[OpenAttribute<'_>],
    ) -> Result<usize> {
        attrs
            .iter()
            .try_fold(
                if chain.is_some() {
                    12usize
                } else {
                    4 + inline_len
                },
                |total, attr| {
                    if attr.buffer.len() > MAX_TAG_PAYLOAD {
                        return None;
                    }
                    total.checked_add(4)?.checked_add(attr.buffer.len())
                },
            )
            .ok_or(Error::NoSpace)
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn snapshot_requires_compaction(
        directory: &Directory,
        chain: Option<super::open_files::Chain>,
        inline: &[u8],
        attrs: &[OpenAttribute<'_>],
        config: FileConfig,
        block_size: usize,
    ) -> Result<bool> {
        let needed = Self::snapshot_commit_size(chain, inline.len(), attrs)?;
        let limit = config.metadata_max.unwrap_or(block_size);
        Ok(!directory.erased
            || metadata_capacity(limit, directory.offset, config.disk_version) < needed)
    }

    /// Publish an independently buffered inline value or a flushed, reserved
    /// CTZ chain. The caller must sync CTZ data first and poison the metadata
    /// transaction on any failure.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn publish_snapshot<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        chain: Option<super::open_files::Chain>,
        inline: &[u8],
        attrs: &[OpenAttribute<'_>],
        config: FileConfig,
        seed: u32,
    ) -> Result<()> {
        if let Some(chain) = chain {
            if !inline.is_empty()
                || chain.size == 0
                || chain.size > config.file_max
                || chain.head as usize >= io.device.config().block_count
            {
                return Err(Error::Invalid);
            }
        } else if inline.len() > MAX_TAG_PAYLOAD || inline.len() > config.file_max as usize {
            return Err(Error::Invalid);
        }
        Self::open(io, rcache, directory, self.global, self.id)?;
        let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
        let needed = Self::snapshot_commit_size(chain, inline.len(), attrs)?;
        let mut current = *directory;
        if !current.erased || metadata_capacity(limit, current.offset, config.disk_version) < needed
        {
            current = compact_directory(io, pcache, rcache, &current, self.global, config, seed)?;
        }
        if metadata_capacity(limit, current.offset, config.disk_version) < needed {
            return Err(Error::NoSpace);
        }
        let mut payload = [0; 8];
        let (tag, data) = if let Some(chain) = chain {
            payload[..4].copy_from_slice(&chain.head.to_le_bytes());
            payload[4..].copy_from_slice(&chain.size.to_le_bytes());
            (
                Tag::new(LFS_TYPE_CTZSTRUCT, self.id, 8).0,
                payload.as_slice(),
            )
        } else {
            (
                Tag::new(LFS_TYPE_INLINESTRUCT, self.id, inline.len() as u16).0,
                inline,
            )
        };
        let mut retried = false;
        loop {
            let mut attempt =
                super::allocator::MetadataAttempt::new(&mut *io.device, [current.pair[0]; 2]);
            let outcome = {
                let mut traced = BlockIo::new(&mut attempt, io.geometry)?;
                (|| {
                    let mut commit =
                        Commit::append(&mut traced, pcache, &current, config.metadata_max)?;
                    commit.attr(&mut traced, pcache, rcache, tag, Source::Memory(data))?;
                    for attr in attrs {
                        commit.attr(
                            &mut traced,
                            pcache,
                            rcache,
                            Tag::new(
                                LFS_TYPE_USERATTR + u16::from(attr.kind),
                                self.id,
                                attr.buffer.len() as u16,
                            )
                            .0,
                            Source::Memory(attr.buffer),
                        )?;
                    }
                    commit.finish(&mut traced, pcache, rcache, config.disk_version)
                })()
            };
            match outcome {
                Ok(_) => break,
                Err(Error::Corrupt) if !retried && attempt.can_retry_active() => {
                    pcache.zero();
                    rcache.drop_contents();
                    current =
                        compact_directory(io, pcache, rcache, &current, self.global, config, seed)?;
                    retried = true;
                }
                Err(error) => return Err(error),
            }
        }
        let updated = refresh_directory(io, rcache, &current, config.disk_version, seed)?;
        let reopened = Self::open(io, rcache, &updated, self.global, self.id)?;
        if reopened.ctz_chain() != chain
            || (chain.is_none() && reopened.size() as usize != inline.len())
        {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    pub(super) fn rewrite<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        size: usize,
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        attrs: &[OpenAttribute<'_>],
        read_data: impl FnMut(&mut BlockIo<'_, D>, &mut Cache<'_>, usize, &mut [u8]) -> Result<()>,
        allocate: &mut impl BlockAllocator<D>,
    ) -> Result<(Directory, Self)> {
        Self::open(io, rcache, directory, self.global, self.id)?;
        publish(
            io,
            pcache,
            rcache,
            directory,
            self.id,
            None,
            size,
            scratch,
            config,
            seed,
            self.global,
            attrs,
            read_data,
            allocate,
        )
    }
}

/// Unlinks the empty hard-tail successor of a freshly fetched predecessor.
///
/// The caller must guarantee a consistent filesystem, supported metadata,
/// no other references to the successor, and no active handles or cursors.
/// A failed commit requires cache discard and remount before reclaiming blocks.
/// On disk v2.1 the successor's raw global-state share is transferred
/// atomically with the tail update. Disk v2.0 still rejects local shares.
/// Relocation and orphan repair are not implemented.
pub fn drop_empty_segment<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    predecessor: &Directory,
    global: GlobalState,
    config: FileConfig,
    seed: u32,
) -> Result<Directory> {
    global.require_no_pending_state()?;
    if !predecessor.split
        || predecessor.tail.contains(&LFS_NULL)
        || predecessor.tail[0] == predecessor.tail[1]
        || predecessor
            .tail
            .iter()
            .any(|b| predecessor.pair.contains(b))
    {
        return Err(Error::InvalidConfig);
    }
    let mut fetch_seed = seed;
    let successor = metadata::fetch(
        io,
        rcache,
        predecessor.tail,
        config.disk_version,
        &mut fetch_seed,
    )?;
    if successor.count != 0 {
        return Err(Error::Unsupported);
    }
    if (successor.tail[0] == LFS_NULL) != (successor.tail[1] == LFS_NULL)
        || (successor.split && successor.tail[0] == LFS_NULL)
        || (successor.tail[0] != LFS_NULL
            && (successor.tail[0] == successor.tail[1]
                || successor.tail.iter().any(|b| {
                    *b as usize >= io.device.config().block_count
                        || successor.pair.contains(b)
                        || predecessor.pair.contains(b)
                })))
    {
        return Err(Error::Corrupt);
    }
    if config.disk_version == 0x0002_0000 {
        for dir in [predecessor, &successor] {
            match find_attribute(io, rcache, dir, None, LFS_TYPE_MOVESTATE, 0x3ff) {
                Ok(_) => return Err(Error::Unsupported),
                Err(Error::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        let mut current = *predecessor;
        let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
        if !current.erased || metadata_capacity(limit, current.offset, config.disk_version) < 12 {
            current = compact_directory(io, pcache, rcache, &current, Some(global), config, seed)?;
        }
        if metadata_capacity(limit, current.offset, config.disk_version) < 12 {
            return Err(Error::NoSpace);
        }
        let mut bytes = [0; 8];
        bytes[..4].copy_from_slice(&successor.tail[0].to_le_bytes());
        bytes[4..].copy_from_slice(&successor.tail[1].to_le_bytes());
        let mut commit = Commit::append(io, pcache, &current, config.metadata_max)?;
        commit.attr(
            io,
            pcache,
            rcache,
            Tag::new(
                if successor.split {
                    LFS_TYPE_HARDTAIL
                } else {
                    LFS_TYPE_SOFTTAIL
                },
                0x3ff,
                8,
            )
            .0,
            Source::Memory(&bytes),
        )?;
        commit.finish(io, pcache, rcache, config.disk_version)?;
        return refresh_directory(io, rcache, &current, config.disk_version, seed);
    }
    metadata::validate_recovery_compaction(io, rcache, &successor)?;
    let mut share = GlobalState::default();
    metadata::xor_global_state(io, rcache, &successor, &mut share)?;
    commit_tail_and_state(
        io,
        pcache,
        rcache,
        predecessor,
        Some((successor.tail, successor.split)),
        None,
        share,
        config,
        seed,
    )
}

/// Atomically update a tail, delete an entry, and XOR an on-disk state share.
///
/// The caller must provide a freshly fetched pair, exclude all other writers
/// and handles, and establish that any tail, deletion and state delta preserve
/// the filesystem's invariants. The deletion ID must name a regular file or
/// directory, not the superblock. `share_delta` is the exact XOR applied to this
/// pair's *unnormalized* share; this function does not derive orphan counts or
/// repair references. The caller must reserve any newly referenced blocks.
/// Only supported v2.1 metadata is accepted. A failed operation may have
/// committed: discard caches and remount before retrying or reclaiming blocks.
///
/// This same-pair primitive retries an active append failure by compaction;
/// it cannot split, relocate, fix handles, or replace a bad compaction target.
/// It must not be used to bypass recovery guards when those are required.
pub fn commit_tail_and_state<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    tail: Option<([u32; 2], bool)>,
    delete_id: Option<u16>,
    share_delta: GlobalState,
    config: FileConfig,
    seed: u32,
) -> Result<Directory> {
    let block_size = io.device.config().block_size;
    let limit = config.metadata_max.unwrap_or(block_size);
    io.check_cache(pcache)?;
    io.check_cache(rcache)?;
    if pcache.block.is_some()
        || config.disk_version != 0x0002_0001
        || block_size < 128
        || limit < 128
        || limit > block_size
        || limit % io.geometry.prog_size != 0
    {
        return Err(Error::InvalidConfig);
    }
    if directory.pair[0] == directory.pair[1] {
        return Err(Error::InvalidConfig);
    }
    if let Some((tail, split)) = tail {
        if (tail[0] == LFS_NULL) != (tail[1] == LFS_NULL)
            || (split && tail[0] == LFS_NULL)
            || (tail[0] != LFS_NULL
                && (tail[0] == tail[1]
                    || tail.iter().any(|b| {
                        *b as usize >= io.device.config().block_count || directory.pair.contains(b)
                    })))
        {
            return Err(Error::InvalidConfig);
        }
    }
    let mut fetch_seed = seed;
    let current = metadata::fetch(
        io,
        rcache,
        directory.pair,
        config.disk_version,
        &mut fetch_seed,
    )?;
    if current != *directory {
        return Err(Error::InvalidConfig);
    }
    if (directory.tail[0] == LFS_NULL) != (directory.tail[1] == LFS_NULL)
        || (directory.split && directory.tail[0] == LFS_NULL)
        || (directory.tail[0] != LFS_NULL
            && (directory.tail[0] == directory.tail[1]
                || directory.tail.iter().any(|b| {
                    *b as usize >= io.device.config().block_count || directory.pair.contains(b)
                })))
    {
        return Err(Error::Corrupt);
    }
    metadata::validate_recovery_compaction(io, rcache, directory)?;
    if let Some(id) = delete_id {
        if id >= directory.count {
            return Err(Error::InvalidConfig);
        }
        match find_attribute(io, rcache, directory, None, LFS_TYPE_REG, id) {
            Ok(_) => {}
            Err(Error::NotFound) => {
                find_attribute(io, rcache, directory, None, LFS_TYPE_DIR, id)?;
            }
            Err(error) => return Err(error),
        }
        find_struct(io, rcache, directory, None, id)?;
    }
    let mut share = GlobalState::default();
    metadata::xor_global_state(io, rcache, directory, &mut share)?;
    share.xor(share_delta);
    let needed = usize::from(tail.is_some()) * 12
        + usize::from(delete_id.is_some()) * 4
        + usize::from(share_delta != GlobalState::default()) * 16;
    if needed == 0 {
        return Ok(current);
    }
    if !directory.erased || metadata_capacity(limit, directory.offset, config.disk_version) < needed
    {
        let mut updated = *directory;
        if let Some((tail, split)) = tail {
            updated.tail = tail;
            updated.split = split;
        }
        return compact_tail_state(
            io,
            pcache,
            rcache,
            &updated,
            config,
            seed,
            RecoveryCompaction {
                delete_id,
                share,
                superblock: None,
            },
        );
    }

    let mut attempt =
        super::allocator::MetadataAttempt::new(&mut *io.device, [directory.pair[0]; 2]);
    let outcome = {
        let mut traced = BlockIo::new(&mut attempt, io.geometry)?;
        (|| {
            let mut commit = Commit::append(&traced, pcache, directory, config.metadata_max)?;
            if let Some(id) = delete_id {
                commit.attr(
                    &mut traced,
                    pcache,
                    rcache,
                    Tag::new(LFS_TYPE_DELETE, id, 0).0,
                    Source::Memory(&[]),
                )?;
            }
            if let Some((tail, split)) = tail {
                let mut bytes = [0; 8];
                bytes[..4].copy_from_slice(&tail[0].to_le_bytes());
                bytes[4..].copy_from_slice(&tail[1].to_le_bytes());
                commit.attr(
                    &mut traced,
                    pcache,
                    rcache,
                    Tag::new(
                        if split {
                            LFS_TYPE_HARDTAIL
                        } else {
                            LFS_TYPE_SOFTTAIL
                        },
                        0x3ff,
                        8,
                    )
                    .0,
                    Source::Memory(&bytes),
                )?;
            }
            if share_delta != GlobalState::default() {
                commit.attr(
                    &mut traced,
                    pcache,
                    rcache,
                    Tag::new(LFS_TYPE_MOVESTATE, 0x3ff, 12).0,
                    Source::Memory(&share.to_le_bytes()),
                )?;
            }
            commit.finish(&mut traced, pcache, rcache, config.disk_version)
        })()
    };
    match outcome {
        Ok(_) => {}
        Err(Error::Corrupt) if attempt.can_retry_active() => {
            pcache.zero();
            rcache.drop_contents();
            let mut updated = *directory;
            if let Some((tail, split)) = tail {
                updated.tail = tail;
                updated.split = split;
            }
            return compact_tail_state(
                io,
                pcache,
                rcache,
                &updated,
                config,
                seed,
                RecoveryCompaction {
                    delete_id,
                    share,
                    superblock: None,
                },
            );
        }
        Err(error) => return Err(error),
    }
    refresh_directory(io, rcache, directory, config.disk_version, seed)
}

fn compact_tail_state<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    config: FileConfig,
    seed: u32,
    recovery: RecoveryCompaction,
) -> Result<Directory> {
    if directory.pair == [0, 1] || directory.pair == [1, 0] {
        let mut attempt =
            super::allocator::MetadataAttempt::new(&mut *io.device, [directory.pair[1]; 2]);
        let result = {
            let mut traced = BlockIo::new(&mut attempt, io.geometry)?;
            compact_directory_inner(
                &mut traced,
                pcache,
                rcache,
                directory,
                None,
                config,
                seed,
                Some(recovery),
            )
        };
        return match result {
            Err(Error::Corrupt) if attempt.can_retry() => Err(Error::NoSpace),
            other => other,
        };
    }
    compact_directory_inner(
        io,
        pcache,
        rcache,
        directory,
        None,
        config,
        seed,
        Some(recovery),
    )
}

/// Relocate a hard-tail-only successor to one reserved replacement block.
///
/// The caller must establish that `successor` is referenced only by
/// `predecessor`'s hard tail (in particular, it is not a directory head), the
/// complete normalized global state is clean, all metadata is supported, and
/// there are no active handles or concurrent writers, except for registered
/// files satisfying [`super::open_files::Registry::metadata_transaction`]'s
/// snapshot requirements and operated through the tracked wrapper. `replacement` must
/// be unreachable and reserved throughout the operation and any remount. This
/// function does not discover references, fix handles, retry a bad replacement,
/// or relocate a parent or the root.
///
/// The replacement is committed before the predecessor's pointer is changed.
/// On any error the pointer update may nevertheless have committed: discard
/// caches, remount and rebuild allocation state before releasing blocks.
pub fn relocate_hard_tail<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    predecessor: &Directory,
    successor: &Directory,
    global: GlobalState,
    replacement: u32,
    config: FileConfig,
    seed: u32,
) -> Result<(Directory, Directory)> {
    global.require_no_pending_state()?;
    config.metadata_relocation_due(successor)?;
    if !predecessor.split
        || !(predecessor.tail == successor.pair
            || predecessor.tail == [successor.pair[1], successor.pair[0]])
        || successor
            .pair
            .iter()
            .any(|&b| b < 2 || predecessor.pair.contains(&b))
        || replacement < 2
        || replacement as usize >= io.device.config().block_count
        || predecessor.pair.contains(&replacement)
        || successor.pair.contains(&replacement)
        || successor.tail.contains(&replacement)
    {
        return Err(Error::InvalidConfig);
    }

    // Validate both snapshots and their supported tags before erasing.
    for directory in [predecessor, successor] {
        commit_tail_and_state(
            io,
            pcache,
            rcache,
            directory,
            None,
            None,
            GlobalState::default(),
            config,
            seed,
        )?;
    }
    let mut share = GlobalState::default();
    metadata::xor_global_state(io, rcache, successor, &mut share)?;
    let mut candidate = *successor;
    candidate.pair[1] = replacement;
    let relocated = compact_directory_inner(
        io,
        pcache,
        rcache,
        &candidate,
        None,
        FileConfig {
            block_cycles: -1,
            ..config
        },
        seed,
        Some(RecoveryCompaction {
            delete_id: None,
            share,
            superblock: None,
        }),
    )?;
    let predecessor = commit_tail_and_state(
        io,
        pcache,
        rcache,
        predecessor,
        Some((relocated.pair, true)),
        None,
        GlobalState::default(),
        config,
        seed,
    )?;
    Ok((predecessor, relocated))
}

fn commit_relocated_child_reference<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    parent: &Directory,
    child_id: u16,
    pair: &[u8; 8],
    share: Option<GlobalState>,
    global: GlobalState,
    config: FileConfig,
    seed: u32,
) -> Result<Directory> {
    let mut current = *parent;
    let mut retried = false;
    loop {
        let mut attempt =
            super::allocator::MetadataAttempt::new(&mut *io.device, [current.pair[0]; 2]);
        let outcome = {
            let mut traced = BlockIo::new(&mut attempt, io.geometry)?;
            (|| {
                let mut commit = Commit::append(&traced, pcache, &current, config.metadata_max)?;
                commit.attr(
                    &mut traced,
                    pcache,
                    rcache,
                    Tag::new(LFS_TYPE_DIRSTRUCT, child_id, 8).0,
                    Source::Memory(pair),
                )?;
                if let Some(share) = share {
                    commit.attr(
                        &mut traced,
                        pcache,
                        rcache,
                        Tag::new(LFS_TYPE_MOVESTATE, 0x3ff, 12).0,
                        Source::Memory(&share.to_le_bytes()),
                    )?;
                } else {
                    commit.attr(
                        &mut traced,
                        pcache,
                        rcache,
                        Tag::new(LFS_TYPE_SOFTTAIL, 0x3ff, 8).0,
                        Source::Memory(pair),
                    )?;
                }
                commit.finish(&mut traced, pcache, rcache, config.disk_version)
            })()
        };
        match outcome {
            Ok(_) => return refresh_directory(io, rcache, &current, config.disk_version, seed),
            Err(Error::Corrupt) if !retried && attempt.can_retry_active() => {
                pcache.zero();
                rcache.drop_contents();
                current =
                    compact_directory(io, pcache, rcache, &current, Some(global), config, seed)?;
                let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
                let needed = if share.is_some() { 28 } else { 24 };
                if metadata_capacity(limit, current.offset, config.disk_version) < needed {
                    return Err(Error::Unsupported);
                }
                retried = true;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Relocate a child whose sole parent and soft-tail predecessor are the same pair.
///
/// Both references are replaced in one append commit, so interruption leaves
/// either both old references or both new references. The caller must establish
/// that these are the child's only references, the filesystem has complete
/// clean global state and supported metadata, and all writers and handles are
/// excluded. `replacement` must be unreachable and remain reserved through
/// remount. Both directory snapshots must be fresh. This does not discover
/// references, fix handles, retry a bad replacement, or relocate the parent.
///
/// The parent must have space for a single append; compaction and split of the
/// parent are not attempted. On any write error, discard caches and remount
/// before reclaiming blocks, since either commit may have reached storage.
pub fn relocate_child_in_parent_tail<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    parent: &Directory,
    child_id: u16,
    child: &Directory,
    global: GlobalState,
    replacement: u32,
    config: FileConfig,
    seed: u32,
) -> Result<(Directory, Directory)> {
    global.require_no_pending_state()?;
    config.metadata_relocation_due(child)?;
    let same_pair = |a: [u32; 2], b: [u32; 2]| a == b || a == [b[1], b[0]];
    if parent.split
        || !same_pair(parent.tail, child.pair)
        || child_id >= parent.count
        || child.pair.iter().any(|b| *b < 2 || parent.pair.contains(b))
        || replacement < 2
        || replacement as usize >= io.device.config().block_count
        || parent.pair.contains(&replacement)
        || child.pair.contains(&replacement)
        || child.tail.contains(&replacement)
    {
        return Err(Error::InvalidConfig);
    }
    for directory in [parent, child] {
        commit_tail_and_state(
            io,
            pcache,
            rcache,
            directory,
            None,
            None,
            GlobalState::default(),
            config,
            seed,
        )?;
    }
    find_attribute(io, rcache, parent, None, LFS_TYPE_DIR, child_id)?;
    let mut previous = [0; 8];
    let tag = Tag(get_struct_tag(
        io,
        rcache,
        parent,
        None,
        child_id,
        0,
        &mut previous,
    )?);
    if tag.type3() != LFS_TYPE_DIRSTRUCT || tag.size() != 8 {
        return Err(Error::Corrupt);
    }
    let reference = [
        u32::from_le_bytes(previous[..4].try_into().unwrap()),
        u32::from_le_bytes(previous[4..].try_into().unwrap()),
    ];
    if !same_pair(reference, child.pair) {
        return Err(Error::InvalidConfig);
    }
    let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
    if !parent.erased || metadata_capacity(limit, parent.offset, config.disk_version) < 24 {
        return Err(Error::Unsupported);
    }
    let mut share = GlobalState::default();
    metadata::xor_global_state(io, rcache, child, &mut share)?;
    let mut candidate = *child;
    candidate.pair[1] = replacement;
    let relocated = compact_directory_inner(
        io,
        pcache,
        rcache,
        &candidate,
        None,
        FileConfig {
            block_cycles: -1,
            ..config
        },
        seed,
        Some(RecoveryCompaction {
            delete_id: None,
            share,
            superblock: None,
        }),
    )?;
    let mut pair = [0; 8];
    pair[..4].copy_from_slice(&relocated.pair[0].to_le_bytes());
    pair[4..].copy_from_slice(&relocated.pair[1].to_le_bytes());
    let parent = commit_relocated_child_reference(
        io, pcache, rcache, parent, child_id, &pair, None, global, config, seed,
    )?;
    Ok((parent, relocated))
}

/// Relocate a directory head with distinct parent and soft-tail predecessor.
///
/// The caller must establish that the parent entry and predecessor tail are
/// the only references to `child`, that all three snapshots are fresh and
/// belong to a consistent filesystem with complete clean global state, and
/// that all handles and concurrent writers are excluded. `replacement` must
/// be unreachable and remain reserved until remount and traversal. This does
/// not discover references, relocate either referring pair, retry a bad
/// replacement, or update handles.
///
/// The replacement preserves the child's successor tail and raw state share.
/// The parent entry and a C-compatible orphan marker are committed together,
/// then the predecessor tail and marker removal are committed together. The
/// parent must have space for an append. On any failure discard caches and
/// remount; a half-orphan may require `recovery::recover_orphans` before writes
/// or block reclamation. Disk v2.1 is required.
pub fn relocate_child_with_predecessor<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    parent: &Directory,
    child_id: u16,
    predecessor: &Directory,
    child: &Directory,
    global: GlobalState,
    replacement: u32,
    config: FileConfig,
    seed: u32,
) -> Result<(Directory, Directory, Directory)> {
    global.require_no_pending_state()?;
    config.metadata_relocation_due(child)?;
    let same_pair = |a: [u32; 2], b: [u32; 2]| a == b || a == [b[1], b[0]];
    let overlaps = |a: [u32; 2], b: [u32; 2]| a.iter().any(|block| b.contains(block));
    if predecessor.split
        || !same_pair(predecessor.tail, child.pair)
        || child_id >= parent.count
        || overlaps(parent.pair, predecessor.pair)
        || overlaps(parent.pair, child.pair)
        || overlaps(predecessor.pair, child.pair)
        || child.pair.iter().any(|b| *b < 2)
        || replacement < 2
        || replacement as usize >= io.device.config().block_count
        || parent.pair.contains(&replacement)
        || predecessor.pair.contains(&replacement)
        || child.pair.contains(&replacement)
        || child.tail.contains(&replacement)
    {
        return Err(Error::InvalidConfig);
    }
    for directory in [parent, predecessor, child] {
        commit_tail_and_state(
            io,
            pcache,
            rcache,
            directory,
            None,
            None,
            GlobalState::default(),
            config,
            seed,
        )?;
    }
    find_attribute(io, rcache, parent, None, LFS_TYPE_DIR, child_id)?;
    let mut previous = [0; 8];
    let tag = Tag(get_struct_tag(
        io,
        rcache,
        parent,
        None,
        child_id,
        0,
        &mut previous,
    )?);
    if tag.type3() != LFS_TYPE_DIRSTRUCT || tag.size() != 8 {
        return Err(Error::Corrupt);
    }
    let reference = [
        u32::from_le_bytes(previous[..4].try_into().unwrap()),
        u32::from_le_bytes(previous[4..].try_into().unwrap()),
    ];
    if !same_pair(reference, child.pair) {
        return Err(Error::InvalidConfig);
    }
    let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
    if !parent.erased || metadata_capacity(limit, parent.offset, config.disk_version) < 28 {
        return Err(Error::Unsupported);
    }
    let mut child_share = GlobalState::default();
    metadata::xor_global_state(io, rcache, child, &mut child_share)?;
    let mut parent_share = GlobalState::default();
    metadata::xor_global_state(io, rcache, parent, &mut parent_share)?;
    let orphan_delta = GlobalState {
        tag: 0x8000_0000,
        pair: [0, 0],
    };
    parent_share.xor(orphan_delta);
    let mut candidate = *child;
    candidate.pair[1] = replacement;
    let relocated = compact_directory_inner(
        io,
        pcache,
        rcache,
        &candidate,
        None,
        FileConfig {
            block_cycles: -1,
            ..config
        },
        seed,
        Some(RecoveryCompaction {
            delete_id: None,
            share: child_share,
            superblock: None,
        }),
    )?;
    let mut pair = [0; 8];
    pair[..4].copy_from_slice(&relocated.pair[0].to_le_bytes());
    pair[4..].copy_from_slice(&relocated.pair[1].to_le_bytes());
    let parent = commit_relocated_child_reference(
        io,
        pcache,
        rcache,
        parent,
        child_id,
        &pair,
        Some(parent_share),
        global,
        config,
        seed,
    )?;
    let predecessor = commit_tail_and_state(
        io,
        pcache,
        rcache,
        predecessor,
        Some((relocated.pair, false)),
        None,
        orphan_delta,
        config,
        seed,
    )?;
    Ok((parent, predecessor, relocated))
}

/// Split a directory and automatically apply its open-file identity change.
/// All handles must satisfy [`super::open_files::Registry::metadata_transaction`]'s
/// snapshot and identity requirements; no directory cursors, other handles or
/// writers may exist. All reservation and serialization
/// restrictions of [`split_directory`] remain in force.
pub fn split_directory_tracked<D: BlockDevice>(
    registry: &mut Registry<'_, '_>,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: GlobalState,
    split_id: u16,
    new_pair: [u32; 2],
    config: FileConfig,
    seed: u32,
) -> Result<TrackedMutation<(Directory, Directory)>> {
    let change = MetadataChange::Split {
        pair: directory.pair,
        tail: new_pair,
        at: split_id,
    };
    let value = registry.metadata_transaction(&[change], |_| {
        split_directory(
            io, pcache, rcache, directory, global, split_id, new_pair, config, seed,
        )
    })?;
    Ok(TrackedMutation { value, change })
}

/// Relocate a hard-tail successor and automatically apply its identity change.
/// Registered files must satisfy [`super::open_files::Registry::metadata_transaction`]'s
/// snapshot and identity requirements. No directory cursors, other handles or
/// writers may exist. All other restrictions of
/// [`relocate_hard_tail`] remain in force.
pub fn relocate_hard_tail_tracked<D: BlockDevice>(
    registry: &mut Registry<'_, '_>,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    predecessor: &Directory,
    successor: &Directory,
    global: GlobalState,
    replacement: u32,
    config: FileConfig,
    seed: u32,
) -> Result<TrackedMutation<(Directory, Directory)>> {
    let change = MetadataChange::Relocate {
        from: successor.pair,
        to: [replacement, successor.pair[0]],
    };
    let value = registry.metadata_transaction(&[change], |_| {
        relocate_hard_tail(
            io,
            pcache,
            rcache,
            predecessor,
            successor,
            global,
            replacement,
            config,
            seed,
        )
    })?;
    Ok(TrackedMutation { value, change })
}

/// Relocate a child with co-located references and apply its identity change.
/// The same restrictions as [`relocate_child_in_parent_tail`] remain in force.
pub fn relocate_child_in_parent_tail_tracked<D: BlockDevice>(
    registry: &mut Registry<'_, '_>,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    parent: &Directory,
    child_id: u16,
    child: &Directory,
    global: GlobalState,
    replacement: u32,
    config: FileConfig,
    seed: u32,
) -> Result<TrackedMutation<(Directory, Directory)>> {
    let change = MetadataChange::Relocate {
        from: child.pair,
        to: [replacement, child.pair[0]],
    };
    let value = registry.metadata_transaction(&[change], |_| {
        relocate_child_in_parent_tail(
            io,
            pcache,
            rcache,
            parent,
            child_id,
            child,
            global,
            replacement,
            config,
            seed,
        )
    })?;
    Ok(TrackedMutation { value, change })
}

/// Relocate a child with distinct references and apply its identity change.
/// The same restrictions as [`relocate_child_with_predecessor`] remain in force.
pub fn relocate_child_with_predecessor_tracked<D: BlockDevice>(
    registry: &mut Registry<'_, '_>,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    parent: &Directory,
    child_id: u16,
    predecessor: &Directory,
    child: &Directory,
    global: GlobalState,
    replacement: u32,
    config: FileConfig,
    seed: u32,
) -> Result<TrackedMutation<(Directory, Directory, Directory)>> {
    let change = MetadataChange::Relocate {
        from: child.pair,
        to: [replacement, child.pair[0]],
    };
    let value = registry.metadata_transaction(&[change], |_| {
        relocate_child_with_predecessor(
            io,
            pcache,
            rcache,
            parent,
            child_id,
            predecessor,
            child,
            global,
            replacement,
            config,
            seed,
        )
    })?;
    Ok(TrackedMutation { value, change })
}

/// Splits an existing segment at `split_id`, publishing the new tail before
/// replacing the old segment. IDs in the tail are rebased to zero; the old
/// pair's raw global-state share remains in the head.
///
/// `directory` must be freshly fetched. The caller must reserve both distinct,
/// unreachable blocks in `new_pair` throughout this operation and any
/// subsequent remount/traversal, supply complete normalized global state, and
/// ensure the filesystem is consistent, contains only supported v2.9
/// metadata, and has no active handles or other writers, except for fully
/// buffered registered files operated through the tracked wrapper. A failed operation may
/// have published the split; discard caches, remount and rebuild allocation
/// state before reusing either block. This does not retry bad blocks, relocate,
/// recover or automatically select a split point.
pub fn split_directory<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: GlobalState,
    split_id: u16,
    new_pair: [u32; 2],
    config: FileConfig,
    seed: u32,
) -> Result<(Directory, Directory)> {
    split_directory_inner(
        io, pcache, rcache, directory, global, split_id, new_pair, config, seed, false,
    )
}

/// Expand the fixed superblock pair by copying its entire directory to a fresh
/// tail while preserving the original superblock entry in the fixed head.
/// The pair must be unreachable and reserved, and all open identities fixed up.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub(super) fn expand_root<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: GlobalState,
    new_pair: [u32; 2],
    config: FileConfig,
    seed: u32,
) -> Result<(Directory, Directory)> {
    split_directory_inner(
        io, pcache, rcache, directory, global, 0, new_pair, config, seed, true,
    )
}

fn split_directory_inner<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: GlobalState,
    split_id: u16,
    new_pair: [u32; 2],
    config: FileConfig,
    seed: u32,
    expand_root: bool,
) -> Result<(Directory, Directory)> {
    global.require_no_pending_state()?;
    if config.metadata_relocation_due(directory)? {
        return Err(Error::Unsupported);
    }
    if expand_root {
        let name = find_attribute(io, rcache, directory, None, LFS_TYPE_SUPERBLOCK, 0)?;
        let mut magic = [0; 8];
        if name.size != magic.len() {
            return Err(Error::Corrupt);
        }
        io.read(
            None,
            rcache,
            magic.len(),
            name.block,
            name.offset,
            &mut magic,
        )?;
        if &magic != b"littlefs" {
            return Err(Error::Corrupt);
        }
    }
    let block_size = io.device.config().block_size;
    let limit = config.metadata_max.unwrap_or(block_size);
    io.check_cache(pcache)?;
    io.check_cache(rcache)?;
    if pcache.block.is_some()
        || block_size < 128
        || limit < 128
        || limit > block_size
        || limit % io.geometry.prog_size != 0
        || u32::try_from(io.geometry.prog_size).is_err()
        || directory.count > 0x3ff
        || (expand_root
            && (!directory.pair.contains(&0)
                || !directory.pair.contains(&1)
                || directory.count == 0))
        || (!expand_root && (split_id == 0 || split_id >= directory.count))
        || new_pair[0] == new_pair[1]
        || new_pair.iter().any(|&b| {
            b as usize >= io.device.config().block_count
                || b < 2
                || directory.pair.contains(&b)
                || directory.tail.contains(&b)
        })
    {
        return Err(Error::InvalidConfig);
    }
    if directory.pair[0] == directory.pair[1]
        || directory
            .pair
            .iter()
            .any(|&b| b as usize >= io.device.config().block_count)
        || (directory.tail[0] == LFS_NULL) != (directory.tail[1] == LFS_NULL)
        || (directory.split && directory.tail[0] == LFS_NULL)
        || (directory.tail[0] != LFS_NULL
            && (directory.tail[0] == directory.tail[1]
                || directory.tail.iter().any(|&b| {
                    b as usize >= io.device.config().block_count || directory.pair.contains(&b)
                })))
    {
        return Err(Error::Corrupt);
    }
    metadata::validate_recovery_compaction(io, rcache, directory)?;
    let mut share = GlobalState::default();
    metadata::xor_global_state(io, rcache, directory, &mut share)?;
    let has_attrs = metadata::has_user_attributes(io, rcache, directory)?;
    let head_end = if expand_root { 1 } else { split_id };
    let head_size = split_copy_range(io, pcache, rcache, directory, 0, head_end, has_attrs, None)?;
    let tail_size = split_copy_range(
        io,
        pcache,
        rcache,
        directory,
        split_id,
        directory.count,
        has_attrs,
        None,
    )?;
    let capacity = metadata_capacity(limit, 4, config.disk_version);
    if head_size
        .checked_add(12 + usize::from(share != GlobalState::default()) * 16)
        .is_none_or(|size| size > capacity)
        || tail_size
            .checked_add(if directory.tail[0] == LFS_NULL { 0 } else { 12 })
            .is_none_or(|size| size > capacity)
    {
        return Err(Error::NoSpace);
    }

    // The unused half may contain a valid stale revision from a former owner.
    io.erase_validate(rcache, new_pair[1])?;
    let mut tail_commit =
        Commit::new_block(io, pcache, rcache, new_pair[0], 0, config.metadata_max)?;
    split_copy_range(
        io,
        pcache,
        rcache,
        directory,
        split_id,
        directory.count,
        has_attrs,
        Some(&mut tail_commit),
    )?;
    split_write_tail(
        io,
        pcache,
        rcache,
        &mut tail_commit,
        directory.tail,
        directory.split,
    )?;
    tail_commit.finish(io, pcache, rcache, config.disk_version)?;
    let mut verification_seed = seed;
    let tail = metadata::fetch(
        io,
        rcache,
        new_pair,
        config.disk_version,
        &mut verification_seed,
    )?;

    let mut head_commit = Commit::new_block(
        io,
        pcache,
        rcache,
        directory.pair[1],
        directory.revision.wrapping_add(1),
        config.metadata_max,
    )?;
    split_copy_range(
        io,
        pcache,
        rcache,
        directory,
        0,
        head_end,
        has_attrs,
        Some(&mut head_commit),
    )?;
    split_write_tail(io, pcache, rcache, &mut head_commit, tail.pair, true)?;
    if share != GlobalState::default() {
        head_commit.attr(
            io,
            pcache,
            rcache,
            Tag::new(LFS_TYPE_MOVESTATE, 0x3ff, 12).0,
            Source::Memory(&share.to_le_bytes()),
        )?;
    }
    head_commit.finish(io, pcache, rcache, config.disk_version)?;
    let head = refresh_directory(io, rcache, directory, config.disk_version, seed)?;
    Ok((head, tail))
}

pub(super) fn split_point_for_insert<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    insertion_id: u16,
    required: usize,
    config: FileConfig,
) -> Result<Option<u16>> {
    let block_size = io.device.config().block_size;
    let limit = config.metadata_max.unwrap_or(block_size);
    if block_size < 128 || limit < 128 || limit > block_size || limit % io.geometry.prog_size != 0 {
        return Err(Error::InvalidConfig);
    }
    let has_attrs = metadata::has_user_attributes(io, rcache, directory)?;
    let total = split_copy_range(
        io,
        pcache,
        rcache,
        directory,
        0,
        directory.count,
        has_attrs,
        None,
    )?;
    let capacity = metadata_capacity(limit, 4, config.disk_version);
    let old_tail = usize::from(directory.tail[0] != LFS_NULL) * 12;
    let mut share = GlobalState::default();
    metadata::xor_global_state(io, rcache, directory, &mut share)?;
    let share_size = usize::from(share != GlobalState::default()) * 16;
    let prog = io.geometry.prog_size;
    let fits = |size: usize| {
        size <= capacity
            && size
                .checked_add(24)
                .and_then(|n| n.checked_add(prog - 1))
                .map(|n| n / prog * prog)
                .is_some_and(|offset| {
                    metadata_capacity(limit, offset, config.disk_version) >= required
                })
    };
    if directory.count < 0x3ff && total.checked_add(old_tail + share_size).is_some_and(fits) {
        return Ok(None);
    }
    let mut choice: Option<(usize, u16)> = None;
    let mut head = 0usize;
    for split in 1..directory.count {
        head = head
            .checked_add(split_copy_range(
                io,
                pcache,
                rcache,
                directory,
                split - 1,
                split,
                has_attrs,
                None,
            )?)
            .ok_or(Error::NoSpace)?;
        let tail = total.checked_sub(head).ok_or(Error::Corrupt)?;
        let head_size = head.checked_add(12 + share_size).ok_or(Error::NoSpace)?;
        let tail_size = tail.checked_add(old_tail).ok_or(Error::NoSpace)?;
        let score = head_size.max(tail_size);
        if score <= capacity
            && fits(if insertion_id < split {
                head_size
            } else {
                tail_size
            })
            && choice.is_none_or(|(best, _)| score < best)
        {
            choice = Some((score, split));
        }
    }
    choice.map(|(_, split)| Some(split)).ok_or(Error::NoSpace)
}

fn split_copy_range<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    begin: u16,
    end: u16,
    has_attrs: bool,
    mut commit: Option<&mut Commit>,
) -> Result<usize> {
    let mut size = 0usize;
    for id in begin..end {
        let name = match find_attribute(io, rcache, directory, None, LFS_TYPE_SUPERBLOCK, id) {
            Ok(tag) if id == 0 && begin == 0 => tag,
            Ok(_) => return Err(Error::Corrupt),
            Err(Error::NotFound) => {
                match find_attribute(io, rcache, directory, None, LFS_TYPE_REG, id) {
                    Ok(tag) => tag,
                    Err(Error::NotFound) => {
                        find_attribute(io, rcache, directory, None, LFS_TYPE_DIR, id)?
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        let structure = find_struct(io, rcache, directory, None, id)?;
        let structure_tag = Tag(structure.tag);
        match (Tag(name.tag).type3(), structure_tag.type3(), structure.size) {
            (LFS_TYPE_SUPERBLOCK, LFS_TYPE_INLINESTRUCT, 24)
            | (LFS_TYPE_REG, LFS_TYPE_INLINESTRUCT, _)
            | (LFS_TYPE_REG, LFS_TYPE_CTZSTRUCT, 8)
            | (LFS_TYPE_DIR, LFS_TYPE_DIRSTRUCT, 8) => {}
            _ => return Err(Error::Unsupported),
        }
        for attribute in [name, structure] {
            size = size
                .checked_add(Tag(attribute.tag).dsize()?)
                .ok_or(Error::NoSpace)?;
            if let Some(writer) = commit.as_deref_mut() {
                split_copy_attribute(io, pcache, rcache, writer, attribute, id - begin)?;
            }
        }
        if has_attrs {
            for kind in 0..=u8::MAX {
                match metadata::find_tag(
                    io,
                    rcache,
                    directory,
                    None,
                    Query {
                        mask: (0x7ff << 20) | (0x3ff << 10),
                        tag: Tag::new(LFS_TYPE_USERATTR + u16::from(kind), id, 0).0,
                        offset: 0,
                    },
                ) {
                    Ok(attribute) => {
                        size = size
                            .checked_add(Tag(attribute.tag).dsize()?)
                            .ok_or(Error::NoSpace)?;
                        if let Some(writer) = commit.as_deref_mut() {
                            split_copy_attribute(
                                io,
                                pcache,
                                rcache,
                                writer,
                                attribute,
                                id - begin,
                            )?;
                        }
                    }
                    Err(Error::NotFound) => {}
                    Err(error) => return Err(error),
                }
            }
        }
    }
    Ok(size)
}

fn split_copy_attribute<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    commit: &mut Commit,
    attribute: metadata::LocatedTag,
    id: u16,
) -> Result<()> {
    let tag = Tag(attribute.tag);
    commit.attr(
        io,
        pcache,
        rcache,
        Tag::new(tag.type3(), id, tag.size()).0,
        Source::Disk {
            block: attribute.block,
            offset: attribute.offset,
        },
    )
}

fn split_write_tail<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    commit: &mut Commit,
    pair: [u32; 2],
    split: bool,
) -> Result<()> {
    if pair == [LFS_NULL; 2] {
        return Ok(());
    }
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&pair[0].to_le_bytes());
    bytes[4..].copy_from_slice(&pair[1].to_le_bytes());
    commit.attr(
        io,
        pcache,
        rcache,
        Tag::new(
            if split {
                LFS_TYPE_HARDTAIL
            } else {
                LFS_TYPE_SOFTTAIL
            },
            0x3ff,
            8,
        )
        .0,
        Source::Memory(&bytes),
    )
}

fn publish<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    id: u16,
    create_name: Option<&[u8]>,
    size: usize,
    scratch: &mut [u8],
    config: FileConfig,
    seed: u32,
    global: Option<GlobalState>,
    attrs: &[OpenAttribute<'_>],
    read_data: impl FnMut(&mut BlockIo<'_, D>, &mut Cache<'_>, usize, &mut [u8]) -> Result<()>,
    allocate: &mut impl BlockAllocator<D>,
) -> Result<(Directory, File)> {
    allocate.begin()?;
    let result = publish_inner(
        io,
        pcache,
        rcache,
        directory,
        id,
        create_name,
        size,
        scratch,
        config,
        seed,
        global,
        attrs,
        read_data,
        allocate,
    );
    if result.is_err() {
        allocate.failed();
    }
    result
}

// Match the compaction decision in publish_inner before allocating file data.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub(super) fn rewrite_requires_compaction(
    directory: &Directory,
    size: usize,
    scratch_len: usize,
    attrs: &[OpenAttribute<'_>],
    config: FileConfig,
    block_size: usize,
) -> Result<bool> {
    if size > config.file_max as usize {
        return Err(Error::FileTooLarge);
    }
    let attrs = attrs
        .iter()
        .try_fold(0usize, |total, attr| {
            total.checked_add(4)?.checked_add(attr.buffer.len())
        })
        .ok_or(Error::NoSpace)?;
    let inline =
        size == 0 || (size <= config.inline_max.min(MAX_TAG_PAYLOAD) && size <= scratch_len);
    let needed = if inline {
        attrs.checked_add(4).and_then(|n| n.checked_add(size))
    } else {
        attrs.checked_add(12)
    }
    .ok_or(Error::NoSpace)?;
    let limit = config.metadata_max.unwrap_or(block_size);
    Ok(!directory.erased
        || needed > metadata_capacity(limit, directory.offset, config.disk_version))
}

fn publish_inner<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    id: u16,
    create_name: Option<&[u8]>,
    size: usize,
    scratch: &mut [u8],
    config: FileConfig,
    seed: u32,
    global: Option<GlobalState>,
    attrs: &[OpenAttribute<'_>],
    mut read_data: impl FnMut(&mut BlockIo<'_, D>, &mut Cache<'_>, usize, &mut [u8]) -> Result<()>,
    allocate: &mut impl BlockAllocator<D>,
) -> Result<(Directory, File)> {
    if size > config.file_max as usize {
        return Err(Error::FileTooLarge);
    }
    if create_name.is_some() && id > directory.count {
        return Err(Error::InvalidConfig);
    }
    let mut current_directory = *directory;
    let block_size = io.device.config().block_size;
    let metadata_limit = config.metadata_max.unwrap_or(block_size);
    let attr_size = attrs
        .iter()
        .try_fold(0usize, |total, attr| {
            total.checked_add(4)?.checked_add(attr.buffer.len())
        })
        .ok_or(Error::NoSpace)?;
    let fixed_size = if let Some(name) = create_name {
        8usize.checked_add(name.len()).ok_or(Error::NoSpace)?
    } else {
        0
    }
    .checked_add(attr_size)
    .ok_or(Error::NoSpace)?;
    let inline_attr_size = fixed_size
        .checked_add(4)
        .and_then(|attrs| attrs.checked_add(size))
        .ok_or(Error::NoSpace)?;
    let ctz_size = fixed_size.checked_add(12).ok_or(Error::NoSpace)?;
    let inline_limit = core::cmp::min(config.inline_max, MAX_TAG_PAYLOAD);
    let will_inline = size == 0 || (size <= inline_limit && size <= scratch.len());
    let required = if will_inline {
        inline_attr_size
    } else {
        ctz_size
    };
    let available = metadata_capacity(
        metadata_limit,
        current_directory.offset,
        config.disk_version,
    );
    if !current_directory.erased || required > available {
        current_directory =
            compact_directory(io, pcache, rcache, &current_directory, global, config, seed)?;
    }

    let available = metadata_capacity(
        metadata_limit,
        current_directory.offset,
        config.disk_version,
    );
    let can_inline = inline_attr_size <= available;
    let can_ctz = ctz_size <= available;
    if size == 0 && !can_inline {
        return Err(Error::NoSpace);
    }
    let is_inline = size == 0 || (size <= inline_limit && size <= scratch.len() && can_inline);
    if !is_inline && !can_ctz {
        return Err(Error::NoSpace);
    }
    if !is_inline && scratch.is_empty() {
        return Err(Error::InvalidConfig);
    }
    let mut ctz_payload = [0; 8];
    let inline_size;
    if is_inline {
        if size > 0 {
            read_data(io, rcache, 0, &mut scratch[..size])?;
        }
        inline_size = Some(size);
    } else {
        let (head, written) = ctz::write_new_from_retry(
            io,
            pcache,
            rcache,
            size,
            scratch,
            |io, rcache, offset, out| read_data(io, rcache, offset, out),
            allocate,
            directory,
        )?;
        if written as usize != size || head == LFS_NULL {
            return Err(Error::Corrupt);
        }
        ctz_payload[..4].copy_from_slice(&head.to_le_bytes());
        ctz_payload[4..].copy_from_slice(&written.to_le_bytes());
        inline_size = None;
    }

    let mut retried = false;
    loop {
        let mut attempt =
            super::allocator::MetadataAttempt::new(&mut *io.device, [current_directory.pair[0]; 2]);
        let outcome = {
            let mut traced = BlockIo::new(&mut attempt, io.geometry)?;
            (|| {
                let mut commit =
                    Commit::append(&traced, pcache, &current_directory, config.metadata_max)?;
                if let Some(name) = create_name {
                    commit.attr(
                        &mut traced,
                        pcache,
                        rcache,
                        Tag::new(LFS_TYPE_CREATE, id, 0).0,
                        Source::Memory(&[]),
                    )?;
                    commit.attr(
                        &mut traced,
                        pcache,
                        rcache,
                        Tag::new(
                            LFS_TYPE_REG,
                            id,
                            u16::try_from(name.len()).map_err(|_| Error::NameTooLong)?,
                        )
                        .0,
                        Source::Memory(name),
                    )?;
                }

                if let Some(size) = inline_size {
                    commit.attr(
                        &mut traced,
                        pcache,
                        rcache,
                        Tag::new(
                            LFS_TYPE_INLINESTRUCT,
                            id,
                            u16::try_from(size).map_err(|_| Error::FileTooLarge)?,
                        )
                        .0,
                        Source::Memory(&scratch[..size]),
                    )?;
                } else {
                    commit.attr(
                        &mut traced,
                        pcache,
                        rcache,
                        Tag::new(LFS_TYPE_CTZSTRUCT, id, 8).0,
                        Source::Memory(&ctz_payload),
                    )?;
                }
                for attr in attrs {
                    commit.attr(
                        &mut traced,
                        pcache,
                        rcache,
                        Tag::new(
                            LFS_TYPE_USERATTR + u16::from(attr.kind),
                            id,
                            attr.buffer.len() as u16,
                        )
                        .0,
                        Source::Memory(attr.buffer),
                    )?;
                }
                commit.finish(&mut traced, pcache, rcache, config.disk_version)
            })()
        };
        match outcome {
            Ok(_) => break,
            Err(Error::Corrupt) if !retried && attempt.can_retry_active() => {
                pcache.zero();
                rcache.drop_contents();
                current_directory = compact_directory(
                    io,
                    pcache,
                    rcache,
                    &current_directory,
                    global,
                    config,
                    seed,
                )?;
                retried = true;
            }
            Err(error) => return Err(error),
        }
    }

    let updated = refresh_directory(io, rcache, &current_directory, config.disk_version, seed)?;
    let file = File::open(io, rcache, &updated, global, id)?;
    allocate.committed();
    Ok((updated, file))
}

pub(super) fn commit_metadata_attrs<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    config: FileConfig,
    seed: u32,
    attrs: &[(u32, Source<'_>)],
) -> Result<Directory> {
    commit_metadata_attrs_signalling(
        io, pcache, rcache, directory, global, config, seed, attrs, &mut false,
    )
}

pub(super) fn commit_metadata_attrs_signalling<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    config: FileConfig,
    seed: u32,
    attrs: &[(u32, Source<'_>)],
    needs_relocation: &mut bool,
) -> Result<Directory> {
    let mut current = *directory;
    let mut retried = false;
    loop {
        let mut attempt =
            super::allocator::MetadataAttempt::new(&mut *io.device, [current.pair[0]; 2]);
        let outcome = {
            let mut traced = BlockIo::new(&mut attempt, io.geometry)?;
            (|| {
                let mut commit = Commit::append(&traced, pcache, &current, config.metadata_max)?;
                for (tag, source) in attrs {
                    let source = match source {
                        Source::Memory(data) => Source::Memory(data),
                        Source::Disk { block, offset } => Source::Disk {
                            block: *block,
                            offset: *offset,
                        },
                    };
                    commit.attr(&mut traced, pcache, rcache, *tag, source)?;
                }
                commit.finish(&mut traced, pcache, rcache, config.disk_version)
            })()
        };
        match outcome {
            Ok(_) => return refresh_directory(io, rcache, &current, config.disk_version, seed),
            Err(Error::Corrupt) if !retried && attempt.can_retry_active() => {
                pcache.zero();
                rcache.drop_contents();
                if config.metadata_relocation_due(&current)? {
                    *needs_relocation = true;
                    return Err(Error::Unsupported);
                }
                current = compact_directory(io, pcache, rcache, &current, global, config, seed)?;
                retried = true;
            }
            Err(error) => return Err(error),
        }
    }
}

pub(super) fn compact_directory<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    config: FileConfig,
    seed: u32,
) -> Result<Directory> {
    if directory.pair == [0, 1] || directory.pair == [1, 0] {
        let mut attempt =
            super::allocator::MetadataAttempt::new(&mut *io.device, [directory.pair[1]; 2]);
        let result = {
            let mut traced = BlockIo::new(&mut attempt, io.geometry)?;
            compact_directory_inner(
                &mut traced,
                pcache,
                rcache,
                directory,
                global,
                config,
                seed,
                None,
            )
        };
        return match result {
            Err(Error::Corrupt) if attempt.can_retry() => Err(Error::NoSpace),
            other => other,
        };
    }
    compact_directory_inner(io, pcache, rcache, directory, global, config, seed, None)
}

pub(super) struct RecoveryCompaction {
    pub delete_id: Option<u16>,
    pub share: GlobalState,
    pub superblock: Option<[u8; 24]>,
}

pub(super) fn compact_directory_inner<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    config: FileConfig,
    seed: u32,
    recovery: Option<RecoveryCompaction>,
) -> Result<Directory> {
    if config.metadata_relocation_due(directory)? {
        return Err(Error::Unsupported);
    }
    if directory.pair[0] == directory.pair[1] {
        return Err(Error::Corrupt);
    }
    if directory.split && directory.tail == [LFS_NULL; 2]
        || (directory.tail[0] == LFS_NULL) != (directory.tail[1] == LFS_NULL)
    {
        return Err(Error::Corrupt);
    }
    let mut preserved_share = GlobalState::default();
    if recovery.is_none() {
        match find_attribute(io, rcache, directory, global, LFS_TYPE_MOVESTATE, 0x3ff) {
            Ok(_) => {
                if global != Some(GlobalState::default()) {
                    return Err(Error::Unsupported);
                }
                metadata::validate_recovery_compaction(io, rcache, directory)?;
                metadata::xor_global_state(io, rcache, directory, &mut preserved_share)?;
            }
            Err(Error::NotFound) => {}
            Err(error) => return Err(error),
        }
    } else {
        metadata::validate_recovery_compaction(io, rcache, directory)?;
    }
    let delete_id = recovery.as_ref().and_then(|r| r.delete_id);
    if delete_id.is_some_and(|id| id >= directory.count) {
        return Err(Error::Corrupt);
    }
    let has_user_attributes = metadata::has_user_attributes(io, rcache, directory)?;
    let target = directory.pair[1];
    let mut commit = Commit::new_block(
        io,
        pcache,
        rcache,
        target,
        directory.revision.wrapping_add(1),
        config.metadata_max,
    )?;

    for id in 0..directory.count {
        if delete_id == Some(id) {
            continue;
        }
        let superblock = if id == 0 {
            find_attribute(io, rcache, directory, global, LFS_TYPE_SUPERBLOCK, id)
        } else {
            Err(Error::NotFound)
        };
        let name = match superblock {
            Ok(located) => located,
            Err(Error::NotFound) => {
                match find_attribute(io, rcache, directory, global, LFS_TYPE_REG, id) {
                    Ok(located) => located,
                    Err(Error::NotFound) => {
                        find_attribute(io, rcache, directory, global, LFS_TYPE_DIR, id)?
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        let shift = delete_id.is_some_and(|deleted| id > deleted);
        copy_compacted_attribute(io, pcache, rcache, &mut commit, name, shift)?;

        let structure = find_struct(io, rcache, directory, global, id)?;
        let replacement = recovery.as_ref().and_then(|r| r.superblock.as_ref());
        if let (0, Some(superblock)) = (id, replacement) {
            if Tag(name.tag).type3() != LFS_TYPE_SUPERBLOCK
                || Tag(structure.tag).type3() != LFS_TYPE_INLINESTRUCT
                || structure.size != 24
            {
                return Err(Error::Corrupt);
            }
            commit.attr(
                io,
                pcache,
                rcache,
                Tag::new(LFS_TYPE_INLINESTRUCT, 0, 24).0,
                Source::Memory(superblock),
            )?;
        } else {
            copy_compacted_attribute(io, pcache, rcache, &mut commit, structure, shift)?;
        }

        if has_user_attributes {
            for attr_type in 0..=u8::MAX {
                let tag = Tag::new(LFS_TYPE_USERATTR + u16::from(attr_type), id, 0);
                match metadata::find_tag(
                    io,
                    rcache,
                    directory,
                    global,
                    Query {
                        mask: (0x7ff << 20) | (0x3ff << 10),
                        tag: tag.0,
                        offset: 0,
                    },
                ) {
                    Ok(attribute) => {
                        copy_compacted_attribute(io, pcache, rcache, &mut commit, attribute, shift)?
                    }
                    Err(Error::NotFound) => {}
                    Err(error) => return Err(error),
                }
            }
        }
    }

    let share = recovery.map_or(preserved_share, |recovery| recovery.share);
    if share != GlobalState::default() {
        commit.attr(
            io,
            pcache,
            rcache,
            Tag::new(LFS_TYPE_MOVESTATE, 0x3ff, 12).0,
            Source::Memory(&share.to_le_bytes()),
        )?;
    }

    if directory.tail != [LFS_NULL; 2] {
        let mut tail = [0; 8];
        tail[..4].copy_from_slice(&directory.tail[0].to_le_bytes());
        tail[4..].copy_from_slice(&directory.tail[1].to_le_bytes());
        commit.attr(
            io,
            pcache,
            rcache,
            Tag::new(
                if directory.split {
                    LFS_TYPE_HARDTAIL
                } else {
                    LFS_TYPE_SOFTTAIL
                },
                0x3ff,
                8,
            )
            .0,
            Source::Memory(&tail),
        )?;
    }

    commit.finish(io, pcache, rcache, config.disk_version)?;
    let mut verification_seed = seed;
    metadata::fetch(
        io,
        rcache,
        [target, directory.pair[0]],
        config.disk_version,
        &mut verification_seed,
    )
}

fn copy_compacted_attribute<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    commit: &mut Commit,
    mut attribute: metadata::LocatedTag,
    shift: bool,
) -> Result<()> {
    if shift {
        attribute.tag -= 1 << 10;
    }
    copy_attribute(io, pcache, rcache, commit, attribute)
}

fn find_attribute<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    type3: u16,
    id: u16,
) -> Result<metadata::LocatedTag> {
    let query = Tag::new(type3, id, 0);
    metadata::find_tag(
        io,
        rcache,
        directory,
        global,
        Query {
            mask: query.lookup_mask().0,
            tag: query.0,
            offset: 0,
        },
    )
}

fn find_struct<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    id: u16,
) -> Result<metadata::LocatedTag> {
    let tag = Tag::new(LFS_TYPE_DIRSTRUCT, id, 0);
    metadata::find_tag(
        io,
        rcache,
        directory,
        global,
        Query {
            mask: (0x700 << 20) | (0x3ff << 10),
            tag: tag.0,
            offset: 0,
        },
    )
}

fn copy_attribute<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    commit: &mut Commit,
    attribute: metadata::LocatedTag,
) -> Result<()> {
    commit.attr(
        io,
        pcache,
        rcache,
        attribute.tag,
        Source::Disk {
            block: attribute.block,
            offset: attribute.offset,
        },
    )
}

pub(super) fn metadata_capacity(limit: usize, offset: usize, disk_version: u32) -> usize {
    let reserve = if disk_version > 0x0002_0000 { 20 } else { 8 };
    limit
        .checked_sub(reserve)
        .and_then(|end| end.checked_sub(offset))
        .unwrap_or(0)
}

pub(super) fn refresh_directory<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    disk_version: u32,
    seed: u32,
) -> Result<Directory> {
    let mut verification_seed = seed;
    metadata::fetch(
        io,
        rcache,
        directory.pair,
        disk_version,
        &mut verification_seed,
    )
}

fn get_tag<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    type3: u16,
    id: u16,
    out: &mut [u8],
) -> Result<u32> {
    let tag = Tag::new(type3, id, 0);
    get_tag_with_mask(io, rcache, directory, global, tag, tag.lookup_mask().0, out)
}

fn get_struct_tag<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    id: u16,
    offset: usize,
    out: &mut [u8],
) -> Result<u32> {
    let tag = Tag::new(LFS_TYPE_DIRSTRUCT, id, 0);
    let mask = (0x700 << 20) | (0x3ff << 10);
    metadata::get_slice(
        io,
        rcache,
        directory,
        global,
        Query {
            mask,
            tag: tag.0,
            offset,
        },
        if out.is_empty() { &mut [] } else { out },
    )
}

fn get_tag_with_mask<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    tag: Tag,
    mask: u32,
    out: &mut [u8],
) -> Result<u32> {
    let mut empty = [];
    metadata::get_slice(
        io,
        rcache,
        directory,
        global,
        Query {
            mask,
            tag: tag.0,
            offset: 0,
        },
        if out.is_empty() { &mut empty } else { out },
    )
}

pub(super) fn validate_name(name: &[u8], name_max: u32) -> Result<()> {
    if name.len() > name_max as usize || name.len() > MAX_TAG_PAYLOAD {
        return Err(Error::NameTooLong);
    }
    if name.is_empty() || name.contains(&0) || name.contains(&b'/') || name == b"." || name == b".."
    {
        return Err(Error::InvalidPath);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c_port::file_handle::{FileHandle, HandleTracker, OpenFlags, SeekFrom};
    use crate::{
        MemoryBlockDevice,
        c_port::allocator::{BlockTraversal, FilesystemTraversal, Lookahead, LookaheadAllocator},
        types::Config as DeviceConfig,
    };

    fn empty_root_image(cfg: DeviceConfig) -> alloc::vec::Vec<u8> {
        let mut device = MemoryBlockDevice::new_erased(cfg).unwrap();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        Commit::new_block(&mut io, &mut pcache, &mut rcache, 0, 0, None)
            .unwrap()
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        drop(io);
        device.as_bytes().to_vec()
    }

    fn file_config() -> FileConfig {
        FileConfig {
            disk_version: 0x0002_0001,
            file_max: i32::MAX as u32,
            name_max: 255,
            inline_max: 64,
            metadata_max: None,
            block_cycles: -1,
        }
    }

    fn geometry() -> super::super::Geometry {
        super::super::Geometry {
            read_size: 16,
            prog_size: 16,
            cache_size: 128,
        }
    }

    #[test]
    fn split_rebases_entries_and_attributes_and_preserves_successor() {
        let cfg = DeviceConfig {
            block_size: 512,
            block_count: 16,
        };
        let mut device = MemoryBlockDevice::from_bytes(cfg, &empty_root_image(cfg)).unwrap();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut scratch = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut seed = 0;
        let mut dir =
            metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut seed).unwrap();
        let large = [0x5a; 200];
        for name in [b"alpha", b"bravo", b"zebra"] {
            dir = File::create(
                &mut io,
                &mut pcache,
                &mut rcache,
                &dir,
                name,
                if name == b"zebra" { &large[..] } else { name },
                &mut scratch,
                file_config(),
                seed,
                || Ok(12),
            )
            .unwrap()
            .0;
        }
        dir = super::super::attributes::set(
            &mut io,
            &mut pcache,
            &mut rcache,
            &dir,
            None,
            2,
            42,
            b"attribute",
            1022,
            file_config(),
            seed,
        )
        .unwrap();
        dir = super::super::attributes::set(
            &mut io,
            &mut pcache,
            &mut rcache,
            &dir,
            None,
            2,
            7,
            b"other",
            1022,
            file_config(),
            seed,
        )
        .unwrap();
        Commit::new_block(&mut io, &mut pcache, &mut rcache, 4, 0, None)
            .unwrap()
            .finish(
                &mut io,
                &mut pcache,
                &mut rcache,
                file_config().disk_version,
            )
            .unwrap();
        let mut commit = Commit::append(&io, &pcache, &dir, None).unwrap();
        commit
            .attr(
                &mut io,
                &mut pcache,
                &mut rcache,
                Tag::new(LFS_TYPE_SOFTTAIL, 0x3ff, 8).0,
                Source::Memory(&[4, 0, 0, 0, 5, 0, 0, 0]),
            )
            .unwrap();
        commit
            .finish(
                &mut io,
                &mut pcache,
                &mut rcache,
                file_config().disk_version,
            )
            .unwrap();
        dir = refresh_directory(&mut io, &mut rcache, &dir, file_config().disk_version, seed)
            .unwrap();

        Commit::new_block(&mut io, &mut pcache, &mut rcache, 7, 100, None)
            .unwrap()
            .finish(
                &mut io,
                &mut pcache,
                &mut rcache,
                file_config().disk_version,
            )
            .unwrap();
        let (head, tail) = split_directory(
            &mut io,
            &mut pcache,
            &mut rcache,
            &dir,
            GlobalState::default(),
            2,
            [6, 7],
            file_config(),
            seed,
        )
        .unwrap();
        assert!(head.split);
        assert_eq!(head.tail, tail.pair);
        assert_eq!(
            (head.count, tail.count, tail.split, tail.tail),
            (2, 1, false, [4, 5])
        );
        let (head, middle) = split_directory(
            &mut io,
            &mut pcache,
            &mut rcache,
            &head,
            GlobalState::default(),
            1,
            [8, 9],
            file_config(),
            seed,
        )
        .unwrap();
        assert_eq!(
            (head.count, middle.count, middle.split, middle.tail),
            (1, 1, true, tail.pair)
        );
        let found = metadata::lookup_name_chain(
            &mut io,
            &mut rcache,
            &head,
            None,
            b"zebra",
            file_config().disk_version,
            &mut seed,
        )
        .unwrap();
        assert_eq!((found.directory.pair, found.id), (tail.pair, 0));
        let mut value = [0; 9];
        assert_eq!(
            super::super::attributes::get(
                &mut io,
                &mut rcache,
                &tail,
                None,
                0,
                42,
                1022,
                &mut value,
            )
            .unwrap(),
            9
        );
        assert_eq!(&value, b"attribute");
        let mut other = [0; 5];
        assert_eq!(
            super::super::attributes::get(
                &mut io,
                &mut rcache,
                &tail,
                None,
                0,
                7,
                1022,
                &mut other,
            )
            .unwrap(),
            5
        );
        assert_eq!(&other, b"other");
        let file = File::open(&mut io, &mut rcache, &tail, None, 0).unwrap();
        let mut contents = [0; 200];
        assert_eq!(
            file.read_at(&mut io, &mut rcache, &tail, 0, &mut contents)
                .unwrap(),
            200
        );
        assert_eq!(contents, large);
    }

    #[test]
    fn split_rejects_unsafe_inputs_without_writes() {
        let cfg = DeviceConfig {
            block_size: 512,
            block_count: 8,
        };
        let mut device = MemoryBlockDevice::from_bytes(cfg, &empty_root_image(cfg)).unwrap();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut scratch = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut seed = 0;
        let mut dir =
            metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut seed).unwrap();
        for name in [b"alpha", b"bravo"] {
            dir = File::create(
                &mut io,
                &mut pcache,
                &mut rcache,
                &dir,
                name,
                name,
                &mut scratch,
                file_config(),
                seed,
                || Err(Error::NoSpace),
            )
            .unwrap()
            .0;
        }
        let before = io.device.as_bytes().to_vec();
        for (global, split, pair, expected) in [
            (
                GlobalState {
                    tag: 1,
                    pair: [0; 2],
                },
                1,
                [2, 3],
                Error::Unsupported,
            ),
            (GlobalState::default(), 0, [2, 3], Error::InvalidConfig),
            (GlobalState::default(), 1, [2, 2], Error::InvalidConfig),
            (GlobalState::default(), 1, [0, 3], Error::InvalidConfig),
        ] {
            assert_eq!(
                split_directory(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    &dir,
                    global,
                    split,
                    pair,
                    file_config(),
                    seed,
                ),
                Err(expected)
            );
            assert_eq!(io.device.as_bytes(), before);
        }
        assert!(matches!(
            File::create_in_chain(
                &mut io,
                &mut pcache,
                &mut rcache,
                &dir,
                GlobalState {
                    tag: 1,
                    pair: [0; 2]
                },
                b"new",
                b"",
                &mut scratch,
                file_config(),
                seed,
                || Err(Error::NoSpace),
            ),
            Err(Error::Unsupported)
        ));
        assert_eq!(io.device.as_bytes(), before);

        dir = super::super::attributes::set(
            &mut io,
            &mut pcache,
            &mut rcache,
            &dir,
            None,
            0,
            0,
            &[0x55; 80],
            1022,
            file_config(),
            seed,
        )
        .unwrap();
        let before = io.device.as_bytes().to_vec();
        let small = FileConfig {
            metadata_max: Some(128),
            ..file_config()
        };
        assert_eq!(
            split_directory(
                &mut io,
                &mut pcache,
                &mut rcache,
                &dir,
                GlobalState::default(),
                1,
                [2, 3],
                small,
                seed,
            ),
            Err(Error::NoSpace)
        );
        assert_eq!(io.device.as_bytes(), before);

        let mut commit = Commit::append(&io, &pcache, &dir, None).unwrap();
        commit
            .attr(
                &mut io,
                &mut pcache,
                &mut rcache,
                Tag::new(LFS_TYPE_MOVESTATE, 0x3ff, 11).0,
                Source::Memory(&[0; 11]),
            )
            .unwrap();
        commit
            .finish(
                &mut io,
                &mut pcache,
                &mut rcache,
                file_config().disk_version,
            )
            .unwrap();
        dir = refresh_directory(&mut io, &mut rcache, &dir, file_config().disk_version, seed)
            .unwrap();
        let before = io.device.as_bytes().to_vec();
        assert_eq!(
            split_directory(
                &mut io,
                &mut pcache,
                &mut rcache,
                &dir,
                GlobalState::default(),
                1,
                [2, 3],
                file_config(),
                seed,
            ),
            Err(Error::Corrupt)
        );
        assert_eq!(io.device.as_bytes(), before);
    }

    #[test]
    fn stateful_handle_buffers_syncs_and_reopens() {
        let cfg = DeviceConfig {
            block_size: 512,
            block_count: 64,
        };
        let mut device = MemoryBlockDevice::from_bytes(cfg, &empty_root_image(cfg)).unwrap();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut scratch = [0; 128];
        let mut contents = [0; 256];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut seed = 0;
        let mut directory =
            metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut seed).unwrap();
        let mut next = 2;
        let mut tracker = HandleTracker::new();
        let mut handle = FileHandle::open(
            &mut tracker,
            &mut io,
            &mut pcache,
            &mut rcache,
            &mut directory,
            GlobalState::default(),
            b"file",
            OpenFlags::RDWR | OpenFlags::CREATE,
            &mut contents,
            &mut scratch,
            file_config(),
            seed,
            || {
                let n = next;
                next += 1;
                Ok(n)
            },
        )
        .unwrap();
        assert_eq!(handle.write(b"abc"), Ok(3));
        assert_eq!(handle.seek(5, SeekFrom::Start), Ok(5));
        assert_eq!(handle.write(b"z"), Ok(1));
        assert_eq!(handle.size(), 6);
        assert_eq!(handle.seek(-2, SeekFrom::End), Ok(4));
        let mut read = [0; 8];
        assert_eq!(handle.read(&mut read), Ok(2));
        assert_eq!(&read[..2], b"\0z");
        assert_eq!(handle.seek(-7, SeekFrom::Current), Err(Error::OutOfBounds));
        assert_eq!(handle.tell(), 6);
        handle
            .sync(
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut scratch,
                seed,
                || {
                    let n = next;
                    next += 1;
                    Ok(n)
                },
            )
            .unwrap();
        let persisted =
            metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut seed).unwrap();
        let saved = File::open(&mut io, &mut rcache, &persisted, None, 0).unwrap();
        assert_eq!(
            saved.read_at(&mut io, &mut rcache, &persisted, 0, &mut read),
            Ok(6)
        );
        assert_eq!(&read[..6], b"abc\0\0z");
        handle.truncate(3).unwrap();
        assert_eq!(handle.tell(), 6);
        handle
            .close(
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut scratch,
                seed,
                || {
                    let n = next;
                    next += 1;
                    Ok(n)
                },
            )
            .unwrap();
        assert!(!tracker.is_poisoned());

        let mut handle = FileHandle::open(
            &mut tracker,
            &mut io,
            &mut pcache,
            &mut rcache,
            &mut directory,
            GlobalState::default(),
            b"file",
            OpenFlags::RDWR | OpenFlags::APPEND,
            &mut contents,
            &mut scratch,
            file_config(),
            seed,
            || Err(Error::NoSpace),
        )
        .unwrap();
        assert_eq!(handle.write(b"d"), Ok(1));
        handle.rewind();
        assert_eq!(handle.read(&mut read), Ok(4));
        assert_eq!(&read[..4], b"abcd");
        handle
            .close(
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut scratch,
                seed,
                || {
                    let n = next;
                    next += 1;
                    Ok(n)
                },
            )
            .unwrap();

        let mut handle = FileHandle::open(
            &mut tracker,
            &mut io,
            &mut pcache,
            &mut rcache,
            &mut directory,
            GlobalState::default(),
            b"file",
            OpenFlags::RDONLY,
            &mut contents,
            &mut scratch,
            file_config(),
            seed,
            || Err(Error::NoSpace),
        )
        .unwrap();
        assert_eq!(handle.read(&mut read), Ok(4));
        assert_eq!(&read[..4], b"abcd");
        assert_eq!(handle.write(b"x"), Err(Error::Unsupported));
        handle
            .close(
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut scratch,
                seed,
                || Err(Error::NoSpace),
            )
            .unwrap();
        let mut handle = FileHandle::open(
            &mut tracker,
            &mut io,
            &mut pcache,
            &mut rcache,
            &mut directory,
            GlobalState::default(),
            b"file",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            &mut contents,
            &mut scratch,
            file_config(),
            seed,
            || Ok(2),
        )
        .unwrap();
        assert_eq!(handle.size(), 0);
        let persisted =
            metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut seed).unwrap();
        let saved = File::open(&mut io, &mut rcache, &persisted, None, 0).unwrap();
        assert_eq!(
            saved.read_at(&mut io, &mut rcache, &persisted, 0, &mut read),
            Ok(4)
        );
        assert_eq!(&read[..4], b"abcd");
        let large = [0x5a; 130];
        assert_eq!(handle.write(&large), Ok(large.len()));
        handle
            .close(
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut scratch,
                seed,
                || {
                    let n = next;
                    next += 1;
                    Ok(n)
                },
            )
            .unwrap();
        let saved = File::open(&mut io, &mut rcache, &directory, None, 0).unwrap();
        assert!(!saved.is_inline());
        let mut short = [0; 8];
        assert!(matches!(
            FileHandle::open(
                &mut tracker,
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut directory,
                GlobalState::default(),
                b"file",
                OpenFlags::RDONLY,
                &mut short,
                &mut scratch,
                file_config(),
                seed,
                || Ok(2),
            ),
            Err(Error::NoSpace)
        ));
        let mut handle = FileHandle::open(
            &mut tracker,
            &mut io,
            &mut pcache,
            &mut rcache,
            &mut directory,
            GlobalState::default(),
            b"file",
            OpenFlags::RDONLY,
            &mut contents,
            &mut scratch,
            file_config(),
            seed,
            || Ok(2),
        )
        .unwrap();
        let mut large_read = [0; 130];
        assert_eq!(handle.read(&mut large_read), Ok(130));
        assert_eq!(large_read, large);
        handle
            .close(
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut scratch,
                seed,
                || Ok(2),
            )
            .unwrap();
    }

    #[test]
    fn stateful_handle_guards_limits_flags_and_failed_publication() {
        let cfg = DeviceConfig {
            block_size: 512,
            block_count: 64,
        };
        let mut device = MemoryBlockDevice::from_bytes(cfg, &empty_root_image(cfg)).unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut scratch = [0; 128];
        let mut contents = [0; 8];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut seed = 0;
        let mut directory =
            metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut seed).unwrap();
        let mut tracker = HandleTracker::new();
        let mut handle = FileHandle::open(
            &mut tracker,
            &mut io,
            &mut pcache,
            &mut rcache,
            &mut directory,
            GlobalState::default(),
            b"file",
            OpenFlags::WRONLY | OpenFlags::CREATE,
            &mut contents,
            &mut scratch,
            file_config(),
            seed,
            || Ok(2),
        )
        .unwrap();
        assert_eq!(handle.read(&mut [0; 1]), Err(Error::Unsupported));
        assert_eq!(handle.write(b"123456789"), Err(Error::NoSpace));
        assert_eq!(handle.tell(), 0);
        handle.write(b"abc").unwrap();
        drop(handle);
        assert!(tracker.is_poisoned());
        assert!(matches!(
            FileHandle::open(
                &mut tracker,
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut directory,
                GlobalState::default(),
                b"file",
                OpenFlags::RDONLY,
                &mut contents,
                &mut scratch,
                file_config(),
                seed,
                || Ok(2),
            ),
            Err(Error::Unsupported)
        ));

        let mut tracker = HandleTracker::new();
        assert!(matches!(
            FileHandle::open(
                &mut tracker,
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut directory,
                GlobalState::default(),
                b"file",
                OpenFlags::WRONLY | OpenFlags::CREATE | OpenFlags::EXCL,
                &mut contents,
                &mut scratch,
                file_config(),
                seed,
                || Ok(2),
            ),
            Err(Error::AlreadyExists)
        ));
        assert!(matches!(
            FileHandle::open(
                &mut tracker,
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut directory,
                GlobalState {
                    tag: 1,
                    pair: [0; 2]
                },
                b"file",
                OpenFlags::RDONLY,
                &mut contents,
                &mut scratch,
                file_config(),
                seed,
                || Ok(2),
            ),
            Err(Error::Unsupported)
        ));
        let mut handle = FileHandle::open(
            &mut tracker,
            &mut io,
            &mut pcache,
            &mut rcache,
            &mut directory,
            GlobalState::default(),
            b"file",
            OpenFlags::WRONLY | OpenFlags::TRUNC,
            &mut contents,
            &mut scratch,
            file_config(),
            seed,
            || Ok(2),
        )
        .unwrap();
        handle.write(b"abc").unwrap();
        assert!(
            handle
                .sync(&mut io, &mut pcache, &mut rcache, &mut [], seed, || Err(
                    Error::NoSpace
                ))
                .is_err()
        );
        drop(handle);
        assert!(tracker.is_poisoned());
    }
    #[test]
    fn sorted_creates_splice_ids_and_survive_compaction_and_removal() {
        let cfg = DeviceConfig {
            block_size: 512,
            block_count: 16,
        };
        let mut device = MemoryBlockDevice::from_bytes(cfg, &empty_root_image(cfg)).unwrap();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut scratch = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut seed = 0;
        let mut dir =
            metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut seed).unwrap();
        let config = file_config();
        for (name, data, expected_id) in [
            (&b"zebra"[..], &b"z"[..], 0),
            (&b"apple"[..], &b"a"[..], 0),
            (&b"middle"[..], &b"m"[..], 1),
            (&b"app"[..], &b"p"[..], 0),
        ] {
            if name == b"middle" {
                dir.erased = false;
            }
            let (updated, file) = File::create(
                &mut io,
                &mut pcache,
                &mut rcache,
                &dir,
                name,
                data,
                &mut scratch,
                config,
                seed,
                || Ok(2),
            )
            .unwrap();
            assert_eq!(file.id(), expected_id);
            dir = updated;
            if name == b"zebra" {
                let mut commit = Commit::append(&io, &pcache, &dir, None).unwrap();
                commit
                    .attr(
                        &mut io,
                        &mut pcache,
                        &mut rcache,
                        Tag::new(LFS_TYPE_USERATTR + 7, 0, 1).0,
                        Source::Memory(b"u"),
                    )
                    .unwrap();
                commit
                    .finish(&mut io, &mut pcache, &mut rcache, config.disk_version)
                    .unwrap();
                dir = refresh_directory(&mut io, &mut rcache, &dir, config.disk_version, seed)
                    .unwrap();
            }
        }
        let before = io.device.as_bytes().to_vec();
        assert!(matches!(
            File::create(
                &mut io,
                &mut pcache,
                &mut rcache,
                &dir,
                b"apple",
                b"x",
                &mut scratch,
                config,
                seed,
                || Ok(2)
            ),
            Err(Error::AlreadyExists)
        ));
        assert_eq!(io.device.as_bytes(), before);

        // Force a compacted write after several insertions.
        dir.erased = false;
        let middle = File::open(&mut io, &mut rcache, &dir, None, 2).unwrap();
        let (updated, middle) = middle
            .replace(
                &mut io,
                &mut pcache,
                &mut rcache,
                &dir,
                b"M",
                &mut scratch,
                config,
                seed,
                || Ok(2),
            )
            .unwrap();
        dir = middle
            .remove(
                &mut io,
                &mut pcache,
                &mut rcache,
                &updated,
                config,
                seed,
                || Ok(2),
            )
            .unwrap();

        for (id, name, expected) in [
            (0, &b"app"[..], b'p'),
            (1, &b"apple"[..], b'a'),
            (2, &b"zebra"[..], b'z'),
        ] {
            let found = metadata::lookup_name(&mut io, &mut rcache, &dir, None, name).unwrap();
            assert_eq!((found.id, found.entry_type), (id, Some(LFS_TYPE_REG)));
            let file = File::open(&mut io, &mut rcache, &dir, None, id).unwrap();
            let mut out = [0];
            assert_eq!(
                file.read_at(&mut io, &mut rcache, &dir, 0, &mut out)
                    .unwrap(),
                1
            );
            assert_eq!(out[0], expected);
        }
        let found = metadata::lookup_name(&mut io, &mut rcache, &dir, None, b"middle").unwrap();
        assert_eq!((found.id, found.entry_type), (2, None));
        let mut attr = [0];
        metadata::get_slice(
            &mut io,
            &mut rcache,
            &dir,
            None,
            Query {
                mask: (0x7ff << 20) | (0x3ff << 10),
                tag: Tag::new(LFS_TYPE_USERATTR + 7, 2, 0).0,
                offset: 0,
            },
            &mut attr,
        )
        .unwrap();
        assert_eq!(&attr, b"u");
    }

    #[test]
    fn lookup_skips_root_superblock_and_detects_directory_duplicates() {
        let cfg = DeviceConfig {
            block_size: 512,
            block_count: 8,
        };
        let mut device = MemoryBlockDevice::new_erased(cfg).unwrap();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut scratch = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut commit = Commit::new_block(&mut io, &mut pcache, &mut rcache, 0, 0, None).unwrap();
        for (tag, payload) in [
            (Tag::new(LFS_TYPE_SUPERBLOCK, 0, 8), &b"littlefs"[..]),
            (Tag::new(LFS_TYPE_INLINESTRUCT, 0, 0), &b""[..]),
            (Tag::new(LFS_TYPE_DIR, 1, 3), &b"dir"[..]),
            (
                Tag::new(LFS_TYPE_DIRSTRUCT, 1, 8),
                &[2, 0, 0, 0, 3, 0, 0, 0][..],
            ),
        ] {
            commit
                .attr(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    tag.0,
                    Source::Memory(payload),
                )
                .unwrap();
        }
        commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        let mut seed = 0;
        let dir = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut seed).unwrap();
        let result = metadata::lookup_name(&mut io, &mut rcache, &dir, None, b"aaa").unwrap();
        assert_eq!((result.id, result.entry_type), (1, None));
        let result = metadata::lookup_name(&mut io, &mut rcache, &dir, None, b"dir").unwrap();
        assert_eq!((result.id, result.entry_type), (1, Some(LFS_TYPE_DIR)));
        assert!(matches!(
            File::create(
                &mut io,
                &mut pcache,
                &mut rcache,
                &dir,
                b"dir",
                b"",
                &mut scratch,
                file_config(),
                seed,
                || Ok(4)
            ),
            Err(Error::AlreadyExists)
        ));
        let (dir, file) = File::create(
            &mut io,
            &mut pcache,
            &mut rcache,
            &dir,
            b"aaa",
            b"x",
            &mut scratch,
            file_config(),
            seed,
            || Ok(4),
        )
        .unwrap();
        assert_eq!(file.id(), 1);
        let result = metadata::lookup_name(&mut io, &mut rcache, &dir, None, b"dir").unwrap();
        assert_eq!((result.id, result.entry_type), (2, Some(LFS_TYPE_DIR)));
        let global = GlobalState {
            tag: Tag::new(LFS_TYPE_DELETE, 1, 0).0,
            pair: dir.pair,
        };
        assert_eq!(
            metadata::lookup_name(&mut io, &mut rcache, &dir, Some(global), b"dir"),
            Err(Error::Unsupported)
        );
    }

    #[test]
    fn name_lookup_follows_only_hard_tails_and_bounds_cycles() {
        let cfg = DeviceConfig {
            block_size: 512,
            block_count: 8,
        };
        let mut device = MemoryBlockDevice::from_bytes(cfg, &empty_root_image(cfg)).unwrap();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut scratch = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        Commit::new_block(&mut io, &mut pcache, &mut rcache, 2, 0, None)
            .unwrap()
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        let mut seed = 0;
        let mut first =
            metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut seed).unwrap();
        let second = metadata::fetch(&mut io, &mut rcache, [2, 3], 0x0002_0001, &mut seed).unwrap();
        first = File::create(
            &mut io,
            &mut pcache,
            &mut rcache,
            &first,
            b"alpha",
            b"a",
            &mut scratch,
            file_config(),
            seed,
            || Ok(4),
        )
        .unwrap()
        .0;
        let mut second = File::create(
            &mut io,
            &mut pcache,
            &mut rcache,
            &second,
            b"zeta",
            b"z",
            &mut scratch,
            file_config(),
            seed,
            || Ok(4),
        )
        .unwrap()
        .0;

        let mut tail = [0; 8];
        tail[..4].copy_from_slice(&second.pair[0].to_le_bytes());
        tail[4..].copy_from_slice(&second.pair[1].to_le_bytes());
        let mut commit = Commit::append(&io, &pcache, &first, None).unwrap();
        commit
            .attr(
                &mut io,
                &mut pcache,
                &mut rcache,
                Tag::new(LFS_TYPE_HARDTAIL, 0x3ff, 8).0,
                Source::Memory(&tail),
            )
            .unwrap();
        commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        first = refresh_directory(&mut io, &mut rcache, &first, 0x0002_0001, seed).unwrap();
        let found = metadata::lookup_name_chain(
            &mut io,
            &mut rcache,
            &first,
            None,
            b"zeta",
            0x0002_0001,
            &mut seed,
        )
        .unwrap();
        assert_eq!(
            (found.directory.pair, found.id, found.entry_type),
            (second.pair, 0, Some(LFS_TYPE_REG))
        );
        let found = metadata::lookup_name_chain(
            &mut io,
            &mut rcache,
            &first,
            None,
            b"before",
            0x0002_0001,
            &mut seed,
        )
        .unwrap();
        assert_eq!(
            (found.directory.pair, found.id, found.entry_type),
            (second.pair, 0, None)
        );
        let mut soft = first;
        soft.split = false;
        let found = metadata::lookup_name_chain(
            &mut io,
            &mut rcache,
            &soft,
            None,
            b"zeta",
            0x0002_0001,
            &mut seed,
        )
        .unwrap();
        assert_eq!(
            (found.directory.pair, found.id, found.entry_type),
            (first.pair, 1, None)
        );
        assert!(matches!(
            File::create(
                &mut io,
                &mut pcache,
                &mut rcache,
                &first,
                b"beta",
                b"",
                &mut scratch,
                file_config(),
                seed,
                || Ok(4)
            ),
            Err(Error::Unsupported)
        ));

        tail[..4].copy_from_slice(&first.pair[0].to_le_bytes());
        tail[4..].copy_from_slice(&first.pair[1].to_le_bytes());
        let mut commit = Commit::append(&io, &pcache, &second, None).unwrap();
        commit
            .attr(
                &mut io,
                &mut pcache,
                &mut rcache,
                Tag::new(LFS_TYPE_HARDTAIL, 0x3ff, 8).0,
                Source::Memory(&tail),
            )
            .unwrap();
        commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        second = refresh_directory(&mut io, &mut rcache, &second, 0x0002_0001, seed).unwrap();
        assert!(second.split);
        assert_eq!(
            metadata::lookup_name_chain(
                &mut io,
                &mut rcache,
                &first,
                None,
                b"zzzz",
                0x0002_0001,
                &mut seed
            ),
            Err(Error::Corrupt)
        );
    }

    #[test]
    fn resolved_limits_are_applied_to_file_mutations() {
        use crate::c_port::config::{DISABLED, Options};

        let cfg = DeviceConfig {
            block_size: 512,
            block_count: 8,
        };
        let image = empty_root_image(cfg);
        let mut device = MemoryBlockDevice::from_bytes(cfg, &image).unwrap();
        let options = Options {
            geometry: geometry(),
            lookahead_size: 1,
            block_cycles: -1,
            compact_thresh: 0,
            name_max: 3,
            file_max: 2,
            attr_max: 0,
            metadata_max: 0,
            inline_max: DISABLED,
            disk_version: 0,
        };
        let resolved = options.resolve(cfg).unwrap();
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut bitmap = [0; 1];
        let (mut rcache, mut pcache, _) = resolved
            .buffers(&mut read, &mut program, &mut bitmap, 0)
            .unwrap();
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut seed = 0;
        let directory =
            metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut seed).unwrap();
        let mut scratch = [0; 128];
        let mut allocate = || Ok(2);
        assert_eq!(
            File::create(
                &mut io,
                &mut pcache,
                &mut rcache,
                &directory,
                b"long",
                b"x",
                &mut scratch,
                resolved.file,
                seed,
                &mut allocate
            ),
            Err(Error::NameTooLong)
        );
        assert_eq!(
            File::create(
                &mut io,
                &mut pcache,
                &mut rcache,
                &directory,
                b"ok",
                b"big",
                &mut scratch,
                resolved.file,
                seed,
                &mut allocate
            ),
            Err(Error::FileTooLarge)
        );
        let (_, file) = File::create(
            &mut io,
            &mut pcache,
            &mut rcache,
            &directory,
            b"ok",
            b"hi",
            &mut scratch,
            resolved.file,
            seed,
            &mut allocate,
        )
        .unwrap();
        assert!(!file.is_inline());
    }

    #[test]
    fn metadata_wear_trigger_guards_compaction_and_split() {
        let mut device = MemoryBlockDevice::new_erased(DeviceConfig {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        for (block, revision) in [(0, 2), (2, 2)] {
            Commit::new_block(&mut io, &mut pc, &mut rc, block, revision, None)
                .unwrap()
                .finish(&mut io, &mut pc, &mut rc, 0x0002_0001)
                .unwrap();
        }
        let root = metadata::fetch(&mut io, &mut rc, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let dir = metadata::fetch(&mut io, &mut rc, [2, 3], 0x0002_0001, &mut 0).unwrap();
        let config = FileConfig {
            block_cycles: 1,
            ..file_config()
        };
        assert_eq!(config.metadata_relocation_due(&dir), Ok(true));
        assert_eq!(config.metadata_relocation_due(&root), Ok(false));
        let mut reversed_root = root;
        reversed_root.pair.reverse();
        assert_eq!(config.metadata_relocation_due(&reversed_root), Ok(false));
        let mut candidate = dir;
        candidate.revision = 1;
        assert_eq!(config.metadata_relocation_due(&candidate), Ok(false));
        candidate.revision = u32::MAX;
        assert_eq!(config.metadata_relocation_due(&candidate), Ok(true));
        assert_eq!(
            FileConfig {
                block_cycles: -1,
                ..config
            }
            .metadata_relocation_due(&dir),
            Ok(false)
        );
        assert_eq!(
            FileConfig {
                block_cycles: 0,
                ..config
            }
            .metadata_relocation_due(&dir),
            Err(Error::InvalidConfig)
        );
        let period_five = FileConfig {
            block_cycles: 4,
            ..config
        };
        candidate.revision = 4;
        assert_eq!(period_five.metadata_relocation_due(&candidate), Ok(true));
        candidate.revision = 3;
        assert_eq!(period_five.metadata_relocation_due(&candidate), Ok(false));
        let max_period = FileConfig {
            block_cycles: i32::MAX,
            ..config
        };
        candidate.revision = i32::MAX as u32 + 1;
        assert_eq!(max_period.metadata_relocation_due(&candidate), Ok(true));
        drop(io);
        let before = device.as_bytes().to_vec();
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        assert_eq!(
            compact_directory(&mut io, &mut pc, &mut rc, &dir, None, config, 0),
            Err(Error::Unsupported)
        );
        assert_eq!(
            split_directory(
                &mut io,
                &mut pc,
                &mut rc,
                &dir,
                GlobalState::default(),
                1,
                [4, 5],
                config,
                0
            ),
            Err(Error::Unsupported)
        );
        drop(io);
        assert_eq!(device.as_bytes(), before);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let compacted =
            compact_directory(&mut io, &mut pc, &mut rc, &root, None, config, 0).unwrap();
        assert_eq!(compacted.revision, root.revision + 1);
        let predecessor = commit_tail_and_state(
            &mut io,
            &mut pc,
            &mut rc,
            &compacted,
            Some((dir.pair, true)),
            None,
            GlobalState::default(),
            config,
            0,
        )
        .unwrap();
        let (predecessor, relocated) = relocate_hard_tail(
            &mut io,
            &mut pc,
            &mut rc,
            &predecessor,
            &dir,
            GlobalState::default(),
            4,
            config,
            0,
        )
        .unwrap();
        assert!(predecessor.tail.contains(&4));
        assert!(relocated.pair.contains(&4));
        assert_eq!(config.metadata_relocation_due(&relocated), Ok(false));
    }

    #[test]
    fn creates_reads_replaces_appends_patches_truncates_and_removes() {
        let cfg = DeviceConfig {
            block_size: 512,
            block_count: 64,
        };
        let image = empty_root_image(cfg);
        let mut device = MemoryBlockDevice::from_bytes(cfg, &image).unwrap();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut scratch = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut seed = 0;
        let mut directory =
            metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut seed).unwrap();
        // The builder's initial commit predates forward-CRC erased-tail
        // markers, so verify the tail directly before enabling append.
        let erased = [0xff; 16];
        let mut tail_off = directory.offset;
        while tail_off < cfg.block_size {
            let len = core::cmp::min(erased.len(), cfg.block_size - tail_off);
            assert_eq!(
                io.compare(
                    None,
                    &mut rcache,
                    len,
                    directory.pair[0],
                    tail_off,
                    &erased[..len]
                )
                .unwrap(),
                core::cmp::Ordering::Equal
            );
            tail_off += len;
        }
        directory.erased = true;
        let mut next_block = 2;
        let config = file_config();

        let (updated, mut file) = File::create(
            &mut io,
            &mut pcache,
            &mut rcache,
            &directory,
            b"record.bin",
            b"initial",
            &mut scratch,
            config,
            seed,
            || {
                let block = next_block;
                next_block += 1;
                Ok(block)
            },
        )
        .unwrap();
        directory = updated;
        assert!(file.is_inline());
        assert!(directory.erased, "{directory:?}");
        let mut stat_name = [0; 16];
        let stat = file
            .stat(&mut io, &mut rcache, &directory, &mut stat_name)
            .unwrap();
        assert_eq!(
            stat,
            FileStat {
                id: file.id(),
                kind: FileKind::Regular,
                size: 7,
                name_len: b"record.bin".len(),
            }
        );
        assert_eq!(&stat_name[..stat.name_len], b"record.bin");
        let mut short_name = [0x5a; 4];
        assert_eq!(
            file.stat(&mut io, &mut rcache, &directory, &mut short_name),
            Err(Error::OutOfBounds)
        );
        assert_eq!(short_name, [0x5a; 4]);
        let mut bytes = [0; 16];
        assert_eq!(
            file.read_at(&mut io, &mut rcache, &directory, 0, &mut bytes)
                .unwrap(),
            7
        );
        assert_eq!(&bytes[..7], b"initial");
        let mut inline_slice = [0; 4];
        assert_eq!(
            file.read_at(&mut io, &mut rcache, &directory, 3, &mut inline_slice)
                .unwrap(),
            4
        );
        assert_eq!(&inline_slice, b"tial");

        let data = [0x31; 1300];
        let (updated, updated_file) = file
            .replace(
                &mut io,
                &mut pcache,
                &mut rcache,
                &directory,
                &data,
                &mut scratch,
                config,
                seed,
                || {
                    let block = next_block;
                    next_block += 1;
                    Ok(block)
                },
            )
            .unwrap();
        directory = updated;
        file = updated_file;
        assert!(!file.is_inline());
        assert_eq!(file.size(), data.len() as u32);

        let suffix = [0x72; 31];
        let (updated, updated_file) = file
            .append(
                &mut io,
                &mut pcache,
                &mut rcache,
                &directory,
                &suffix,
                &mut scratch,
                config,
                seed,
                || {
                    let block = next_block;
                    next_block += 1;
                    Ok(block)
                },
            )
            .unwrap();
        directory = updated;
        file = updated_file;
        assert_eq!(file.size(), (data.len() + suffix.len()) as u32);

        let patch = [0x55; 4];
        let (updated, updated_file) = file
            .write_at(
                &mut io,
                &mut pcache,
                &mut rcache,
                &directory,
                510,
                &patch,
                &mut scratch,
                config,
                seed,
                || {
                    let block = next_block;
                    next_block += 1;
                    Ok(block)
                },
            )
            .unwrap();
        directory = updated;
        file = updated_file;
        let mut actual = [0; 4];
        file.read_at(&mut io, &mut rcache, &directory, 510, &mut actual)
            .unwrap();
        assert_eq!(actual, patch);

        let extension = [0x44];
        let (updated, updated_file) = file
            .write_at(
                &mut io,
                &mut pcache,
                &mut rcache,
                &directory,
                1340,
                &extension,
                &mut scratch,
                config,
                seed,
                || {
                    let block = next_block;
                    next_block += 1;
                    Ok(block)
                },
            )
            .unwrap();
        directory = updated;
        file = updated_file;
        let mut gap = [0; 10];
        file.read_at(&mut io, &mut rcache, &directory, 1331, &mut gap)
            .unwrap();
        assert_eq!(&gap[..9], &[0; 9]);
        assert_eq!(gap[9], extension[0]);

        let (updated, updated_file) = file
            .truncate(
                &mut io,
                &mut pcache,
                &mut rcache,
                &directory,
                40,
                &mut scratch,
                config,
                seed,
                || {
                    let block = next_block;
                    next_block += 1;
                    Ok(block)
                },
            )
            .unwrap();
        directory = updated;
        file = updated_file;
        assert!(file.is_inline());
        assert_eq!(file.size(), 40);
        let mut readback = [0; 40];
        assert_eq!(
            file.read_at(&mut io, &mut rcache, &directory, 0, &mut readback)
                .unwrap(),
            readback.len()
        );
        assert_eq!(readback, [0x31; 40]);

        let removed = file
            .remove(
                &mut io,
                &mut pcache,
                &mut rcache,
                &directory,
                config,
                seed,
                || Ok(0),
            )
            .unwrap();
        assert!(matches!(
            File::open(&mut io, &mut rcache, &removed, None, file.id()),
            Err(Error::NotFound)
        ));
        assert!(matches!(
            File::open(&mut io, &mut rcache, &removed, None, file.id()),
            Err(Error::NotFound)
        ));
    }

    #[test]
    fn sparse_writes_and_truncate_extensions_are_zero_filled_after_reopen() {
        for (initial_size, offset) in [(3, 20), (12, 700), (600, 1250)] {
            let cfg = DeviceConfig {
                block_size: 512,
                block_count: 64,
            };
            let image = empty_root_image(cfg);
            let mut device = MemoryBlockDevice::from_bytes(cfg, &image).unwrap();
            let mut read_buffer = [0; 128];
            let mut prog_buffer = [0; 128];
            let mut scratch = [0; 128];
            let mut rcache = Cache::new(&mut read_buffer);
            let mut pcache = Cache::new(&mut prog_buffer);
            let mut io = BlockIo::new(&mut device, geometry()).unwrap();
            let mut seed = 0;
            let mut directory =
                metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut seed).unwrap();
            directory.erased = true;
            let mut next_block = 2;
            let initial = alloc::vec![0xa5; initial_size];
            let config = file_config();
            let (updated, file) = File::create(
                &mut io,
                &mut pcache,
                &mut rcache,
                &directory,
                b"file",
                &initial,
                &mut scratch,
                config,
                seed,
                || {
                    let block = next_block;
                    next_block += 1;
                    Ok(block)
                },
            )
            .unwrap();
            directory = updated;
            let (updated, mut file) = file
                .write_at(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    &directory,
                    offset,
                    &[0x19, 0x28],
                    &mut scratch,
                    config,
                    seed,
                    || {
                        let block = next_block;
                        next_block += 1;
                        Ok(block)
                    },
                )
                .unwrap();
            directory = updated;
            let mut expected = initial;
            expected.resize(offset, 0);
            expected.extend_from_slice(&[0x19, 0x28]);

            // Re-fetch and reopen after each mutation, without relying on cached reads.
            for new_size in [None, Some(1800), Some(2), Some(45), Some(0), Some(1100)] {
                if let Some(new_size) = new_size {
                    let (updated, updated_file) = file
                        .truncate(
                            &mut io,
                            &mut pcache,
                            &mut rcache,
                            &directory,
                            new_size,
                            &mut scratch,
                            config,
                            seed,
                            || {
                                let block = next_block;
                                next_block += 1;
                                Ok(block)
                            },
                        )
                        .unwrap();
                    directory = updated;
                    file = updated_file;
                    expected.resize(new_size, 0);
                }
                rcache.drop_contents();
                directory = metadata::fetch(
                    &mut io,
                    &mut rcache,
                    directory.pair,
                    config.disk_version,
                    &mut seed,
                )
                .unwrap();
                file = File::open(&mut io, &mut rcache, &directory, None, file.id()).unwrap();
                assert_eq!(file.size() as usize, expected.len());
                let mut actual = alloc::vec![0xff; expected.len()];
                assert_eq!(
                    file.read_at(&mut io, &mut rcache, &directory, 0, &mut actual)
                        .unwrap(),
                    expected.len()
                );
                assert_eq!(actual, expected);
            }
            let limited = FileConfig {
                file_max: 1100,
                ..config
            };
            assert_eq!(
                file.write_at(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    &directory,
                    usize::MAX,
                    &[],
                    &mut scratch,
                    limited,
                    seed,
                    || panic!("empty writes must not allocate"),
                ),
                Ok((directory, file))
            );
            assert_eq!(
                file.write_at(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    &directory,
                    1100,
                    &[1],
                    &mut scratch,
                    limited,
                    seed,
                    || panic!("oversized writes must not allocate"),
                ),
                Err(Error::FileTooLarge)
            );
            assert_eq!(
                file.truncate(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    &directory,
                    1101,
                    &mut scratch,
                    limited,
                    seed,
                    || panic!("oversized truncates must not allocate"),
                ),
                Err(Error::FileTooLarge)
            );
            rcache.drop_contents();
            let reopened_directory = metadata::fetch(
                &mut io,
                &mut rcache,
                directory.pair,
                config.disk_version,
                &mut seed,
            )
            .unwrap();
            let reopened =
                File::open(&mut io, &mut rcache, &reopened_directory, None, file.id()).unwrap();
            let mut actual = alloc::vec![0xff; expected.len()];
            assert_eq!(
                reopened
                    .read_at(&mut io, &mut rcache, &reopened_directory, 0, &mut actual)
                    .unwrap(),
                expected.len()
            );
            assert_eq!(actual, expected);
            let pair = reopened_directory.pair;
            let id = reopened.id();
            drop(io);
            let image = device.as_bytes().to_vec();
            let mut reopened_device = MemoryBlockDevice::from_bytes(cfg, &image).unwrap();
            let mut fresh_read_buffer = [0; 128];
            let mut fresh_rcache = Cache::new(&mut fresh_read_buffer);
            let mut fresh_io = BlockIo::new(&mut reopened_device, geometry()).unwrap();
            let fresh_directory = metadata::fetch(
                &mut fresh_io,
                &mut fresh_rcache,
                pair,
                config.disk_version,
                &mut seed,
            )
            .unwrap();
            let fresh_file =
                File::open(&mut fresh_io, &mut fresh_rcache, &fresh_directory, None, id).unwrap();
            let mut actual = alloc::vec![0xff; expected.len()];
            assert_eq!(
                fresh_file
                    .read_at(
                        &mut fresh_io,
                        &mut fresh_rcache,
                        &fresh_directory,
                        0,
                        &mut actual
                    )
                    .unwrap(),
                expected.len()
            );
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn lookahead_allocator_reclaims_replaced_and_removed_file_blocks() {
        let cfg = DeviceConfig {
            block_size: 512,
            block_count: 6,
        };
        let image = empty_root_image(cfg);
        let mut device = MemoryBlockDevice::from_bytes(cfg, &image).unwrap();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut scratch = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut seed = 0;
        let mut directory =
            metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut seed).unwrap();
        directory.erased = true;

        let mut lookahead_bitmap = [0; 1];
        let mut lookahead =
            Lookahead::new(cfg.block_count as u32, seed, &mut lookahead_bitmap).unwrap();
        let config = FileConfig {
            inline_max: 16,
            ..file_config()
        };

        let (updated, mut file) = File::create(
            &mut io,
            &mut pcache,
            &mut rcache,
            &directory,
            b"record.bin",
            &[0x31; 1000],
            &mut scratch,
            config,
            seed,
            LookaheadAllocator::new(
                &mut lookahead,
                FilesystemTraversal::new(config.disk_version),
            ),
        )
        .unwrap();
        directory = updated;
        for byte in [0x42, 0x53, 0x64, 0x75] {
            let (updated, updated_file) = file
                .replace(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    &directory,
                    &[byte; 1000],
                    &mut scratch,
                    config,
                    seed,
                    LookaheadAllocator::new(
                        &mut lookahead,
                        FilesystemTraversal::new(config.disk_version),
                    ),
                )
                .unwrap();
            directory = updated;
            file = updated_file;
        }

        let mut readback = [0; 1000];
        assert_eq!(
            file.read_at(&mut io, &mut rcache, &directory, 0, &mut readback)
                .unwrap(),
            readback.len()
        );
        assert_eq!(readback, [0x75; 1000]);

        let directory = file
            .remove(
                &mut io,
                &mut pcache,
                &mut rcache,
                &directory,
                config,
                seed,
                LookaheadAllocator::new(
                    &mut lookahead,
                    FilesystemTraversal::new(config.disk_version),
                ),
            )
            .unwrap();
        let (_, recreated) = File::create(
            &mut io,
            &mut pcache,
            &mut rcache,
            &directory,
            b"record.bin",
            &[0x86; 1000],
            &mut scratch,
            config,
            seed,
            LookaheadAllocator::new(
                &mut lookahead,
                FilesystemTraversal::new(config.disk_version),
            ),
        )
        .unwrap();
        assert_eq!(recreated.size(), 1000);
    }

    struct BadData {
        inner: MemoryBlockDevice,
        bad_until: u32,
        erased: alloc::vec::Vec<u32>,
    }
    impl BlockDevice for BadData {
        fn config(&self) -> DeviceConfig {
            self.inner.config()
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
            self.inner.read(block, off, out)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()> {
            self.inner.prog(block, off, data)
        }
        fn erase(&mut self, block: u32) -> Result<()> {
            self.erased.push(block);
            if (2..self.bad_until).contains(&block) {
                Err(Error::Corrupt)
            } else {
                self.inner.erase(block)
            }
        }
    }

    #[test]
    fn corrupt_compaction_target_does_not_relocate_metadata() {
        struct BadMetadata {
            inner: MemoryBlockDevice,
            bad: Option<u32>,
        }
        impl BlockDevice for BadMetadata {
            fn config(&self) -> DeviceConfig {
                self.inner.config()
            }
            fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
                self.inner.read(block, off, out)
            }
            fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()> {
                self.inner.prog(block, off, data)
            }
            fn erase(&mut self, block: u32) -> Result<()> {
                if self.bad == Some(block) {
                    return Err(Error::Corrupt);
                }
                self.inner.erase(block)
            }
        }
        let cfg = DeviceConfig {
            block_size: 512,
            block_count: 8,
        };
        let mut device = BadMetadata {
            inner: MemoryBlockDevice::from_bytes(cfg, &empty_root_image(cfg)).unwrap(),
            bad: None,
        };
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut scratch = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let directory = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let (mut directory, file) = File::create(
            &mut io,
            &mut pcache,
            &mut rcache,
            &directory,
            b"record",
            b"old",
            &mut scratch,
            file_config(),
            0,
            || Err(Error::NoSpace),
        )
        .unwrap();
        io.device.bad = Some(directory.pair[1]);
        directory.erased = false;
        assert_eq!(
            file.replace(
                &mut io,
                &mut pcache,
                &mut rcache,
                &directory,
                b"new",
                &mut scratch,
                file_config(),
                0,
                || panic!("metadata must not relocate")
            ),
            Err(Error::NoSpace)
        );
        pcache.zero();
        rcache.drop_contents();
        let directory = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let file = File::open(&mut io, &mut rcache, &directory, None, 0).unwrap();
        let mut actual = [0; 3];
        file.read_at(&mut io, &mut rcache, &directory, 0, &mut actual)
            .unwrap();
        assert_eq!(&actual, b"old");
    }

    #[test]
    fn lookahead_retries_bad_data_blocks_without_publishing_partial_file() {
        for (bad_until, should_succeed) in [(4, true), (8, false)] {
            let cfg = DeviceConfig {
                block_size: 512,
                block_count: 8,
            };
            let mut device = BadData {
                inner: MemoryBlockDevice::from_bytes(cfg, &empty_root_image(cfg)).unwrap(),
                bad_until,
                erased: alloc::vec::Vec::new(),
            };
            let mut rb = [0; 128];
            let mut pb = [0; 128];
            let mut scratch = [0; 128];
            let mut rcache = Cache::new(&mut rb);
            let mut pcache = Cache::new(&mut pb);
            let mut io = BlockIo::new(&mut device, geometry()).unwrap();
            let directory =
                metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
            let (directory, file) = File::create(
                &mut io,
                &mut pcache,
                &mut rcache,
                &directory,
                b"record",
                b"old",
                &mut scratch,
                file_config(),
                0,
                || Err(Error::NoSpace),
            )
            .unwrap();
            let mut bitmap = [0; 1];
            let mut lookahead = Lookahead::new(cfg.block_count as u32, 0, &mut bitmap).unwrap();
            let data: alloc::vec::Vec<_> = (0..1000).map(|i| (i * 13 + 7) as u8).collect();
            let result = file.replace(
                &mut io,
                &mut pcache,
                &mut rcache,
                &directory,
                &data,
                &mut scratch,
                file_config(),
                0,
                LookaheadAllocator::new(&mut lookahead, FilesystemTraversal::new(0x0002_0001)),
            );
            if should_succeed {
                let (directory, file) = result.unwrap();
                let mut actual = alloc::vec![0; data.len()];
                assert_eq!(
                    file.read_at(&mut io, &mut rcache, &directory, 0, &mut actual)
                        .unwrap(),
                    data.len()
                );
                assert_eq!(actual, data);
            } else {
                assert_eq!(result, Err(Error::NoSpace));
                assert_eq!(lookahead.allocate(|_| Ok(())), Err(Error::Corrupt));
                pcache.zero();
                rcache.drop_contents();
                let directory =
                    metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
                let file = File::open(&mut io, &mut rcache, &directory, None, 0).unwrap();
                let mut actual = [0; 3];
                file.read_at(&mut io, &mut rcache, &directory, 0, &mut actual)
                    .unwrap();
                assert_eq!(&actual, b"old");
            }
            for block in 2..bad_until {
                assert_eq!(io.device.erased.iter().filter(|&&b| b == block).count(), 1);
            }
        }
    }

    #[test]
    fn failed_write_requires_abandoning_allocator_transaction() {
        let cfg = DeviceConfig {
            block_size: 512,
            block_count: 4,
        };
        let image = empty_root_image(cfg);
        let mut device = MemoryBlockDevice::from_bytes(cfg, &image).unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut scratch = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut directory =
            metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        directory.erased = true;
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(4, 0, &mut bitmap).unwrap();
        let config = FileConfig {
            inline_max: 0,
            ..file_config()
        };
        let result = File::create(
            &mut io,
            &mut pcache,
            &mut rcache,
            &directory,
            b"large",
            &[3; 1500],
            &mut scratch,
            config,
            0,
            LookaheadAllocator::new(
                &mut lookahead,
                FilesystemTraversal::new(config.disk_version),
            ),
        );
        assert_eq!(result, Err(Error::NoSpace));
        assert_eq!(lookahead.allocate(|_| Ok(())), Err(Error::Corrupt));
        pcache.zero();
        rcache.drop_contents();
        let inline = File::create(
            &mut io,
            &mut pcache,
            &mut rcache,
            &directory,
            b"small",
            b"a",
            &mut scratch,
            file_config(),
            0,
            LookaheadAllocator::new(
                &mut lookahead,
                FilesystemTraversal::new(config.disk_version),
            ),
        );
        assert_eq!(inline, Err(Error::Corrupt));
        assert_eq!(lookahead.allocate(|_| Ok(())), Err(Error::Corrupt));
        lookahead.drop_window();
        assert!(
            lookahead
                .allocate(|visit| {
                    FilesystemTraversal::new(config.disk_version).traverse(
                        &mut io,
                        &mut rcache,
                        &directory,
                        visit,
                    )
                })
                .is_ok()
        );
    }

    #[test]
    fn compacts_a_full_metadata_pair_and_preserves_the_file() {
        let cfg = DeviceConfig {
            block_size: 512,
            block_count: 16,
        };
        let image = empty_root_image(cfg);
        let mut device = MemoryBlockDevice::from_bytes(cfg, &image).unwrap();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut scratch = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut seed = 0;
        let mut directory =
            metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut seed).unwrap();
        directory.erased = true;
        let config = FileConfig {
            metadata_max: Some(256),
            ..file_config()
        };
        let (updated, mut file) = File::create(
            &mut io,
            &mut pcache,
            &mut rcache,
            &directory,
            b"record.bin",
            &[0x11; 32],
            &mut scratch,
            config,
            seed,
            || Ok(2),
        )
        .unwrap();
        directory = updated;

        let attr_payload = [0xa1, 0xb2, 0xc3];
        let mut attr_commit = Commit::append(&io, &pcache, &directory, None).unwrap();
        attr_commit
            .attr(
                &mut io,
                &mut pcache,
                &mut rcache,
                Tag::new(LFS_TYPE_USERATTR + 3, file.id(), attr_payload.len() as u16).0,
                Source::Memory(&attr_payload),
            )
            .unwrap();
        attr_commit
            .finish(&mut io, &mut pcache, &mut rcache, config.disk_version)
            .unwrap();
        directory =
            refresh_directory(&mut io, &mut rcache, &directory, config.disk_version, seed).unwrap();
        file = File::open(&mut io, &mut rcache, &directory, None, file.id()).unwrap();

        for byte in 0x20..0x40 {
            let (updated, updated_file) = file
                .replace(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    &directory,
                    &[byte; 32],
                    &mut scratch,
                    config,
                    seed,
                    || Ok(2),
                )
                .unwrap();
            directory = updated;
            file = updated_file;
        }

        let mut readback = [0; 32];
        assert_eq!(
            file.read_at(&mut io, &mut rcache, &directory, 0, &mut readback)
                .unwrap(),
            readback.len()
        );
        assert_eq!(readback, [0x3f; 32]);
        let mut attr_readback = [0; 3];
        metadata::get_slice(
            &mut io,
            &mut rcache,
            &directory,
            None,
            Query {
                mask: (0x7ff << 20) | (0x3ff << 10),
                tag: Tag::new(LFS_TYPE_USERATTR + 3, file.id(), 0).0,
                offset: 0,
            },
            &mut attr_readback,
        )
        .unwrap();
        assert_eq!(attr_readback, attr_payload);
        let id = file.id();
        let removed = file
            .remove(
                &mut io,
                &mut pcache,
                &mut rcache,
                &directory,
                config,
                seed,
                || Ok(2),
            )
            .unwrap();
        assert_eq!(
            File::open(&mut io, &mut rcache, &removed, None, id),
            Err(Error::NotFound)
        );
    }
}
