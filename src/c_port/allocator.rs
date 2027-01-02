// Derived from littlefs lfs.c's block allocator.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// See LICENSE-littlefs for the full license.

//! Bounded littlefs lookahead allocation using caller-owned bitmap storage.

use super::{
    BlockIo, Cache,
    file::{self, FileConfig},
    metadata::Directory,
};
use super::{
    ctz,
    metadata::{self, Query},
    open_files::{
        AutomaticChanges, FileId, MetadataChange, Registry, TrackedMutation, TrackedMutations,
    },
};
use crate::format::{
    LFS_NULL, LFS_TYPE_CTZSTRUCT, LFS_TYPE_DIRSTRUCT, LFS_TYPE_INLINESTRUCT, LFS_TYPE_SUPERBLOCK,
    Tag,
};
use crate::{
    block_device::BlockDevice,
    types::{Error, Result},
};
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
use alloc::vec::Vec;
use core::cmp::min;

/// Supplies fresh blocks to a file mutation.
///
/// Implementations must exclude every block still reachable from the mounted
/// filesystem. Failed mutations require abandoning the allocator transaction
/// and remounting before reuse.
pub trait BlockAllocator<D: BlockDevice> {
    /// Validates that a mutation may begin.
    fn begin(&mut self) -> Result<()> {
        Ok(())
    }

    fn allocate(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
    ) -> Result<u32>;

    /// Permit retry after corruption of an unpublished freshly allocated block.
    ///
    /// Returning true promises that this and all other allocations in the
    /// transaction cannot be returned again before publication or failure.
    /// The default preserves fail-closed behavior for custom allocators.
    fn retry_bad_block(&mut self, _block: u32) -> bool {
        false
    }

    /// Called only after the new metadata state has been fetched successfully.
    fn committed(&mut self) {}

    /// Called after a mutation fails, when publication may be uncertain.
    fn failed(&mut self) {}
}

impl<D, F> BlockAllocator<D> for F
where
    D: BlockDevice,
    F: FnMut() -> Result<u32>,
{
    fn allocate(
        &mut self,
        _io: &mut BlockIo<'_, D>,
        _rcache: &mut Cache<'_>,
        _directory: &Directory,
    ) -> Result<u32> {
        self()
    }
}

/// Visits every live block before lookahead allocation.
///
/// A filesystem-wide implementation must include metadata pairs, directory
/// tails, child directories, and every live CTZ chain. Omitting a reachable
/// block can cause allocation to erase live data. Visit each physical live
/// block exactly once; [`count_live_blocks`] relies on this contract.
pub trait BlockTraversal<D: BlockDevice> {
    fn traverse(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        visit: &mut dyn FnMut(u32) -> Result<()>,
    ) -> Result<()>;
}

/// Counts live physical blocks reported by a complete filesystem traversal.
///
/// The traversal must visit every live block exactly once, including metadata
/// pairs and all reachable file chains. This helper does not provide or infer
/// directory traversal.
pub fn count_live_blocks<D, T>(
    traversal: &mut T,
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
) -> Result<u32>
where
    D: BlockDevice,
    T: BlockTraversal<D>,
{
    let mut count = 0u32;
    let block_count = io.device.config().block_count;
    traversal.traverse(io, rcache, directory, &mut |block| {
        if block as usize >= block_count {
            return Err(Error::Corrupt);
        }
        count = count.checked_add(1).ok_or(Error::NoSpace)?;
        Ok(())
    })?;
    Ok(count)
}

impl<D, F> BlockTraversal<D> for F
where
    D: BlockDevice,
    F: FnMut(
        &mut BlockIo<'_, D>,
        &mut Cache<'_>,
        &Directory,
        &mut dyn FnMut(u32) -> Result<()>,
    ) -> Result<()>,
{
    fn traverse(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        visit: &mut dyn FnMut(u32) -> Result<()>,
    ) -> Result<()> {
        self(io, rcache, directory, visit)
    }
}

/// An unpublished CTZ chain. Supply its program cache when it contains
/// unflushed pointers. Separate newly allocated blocks not yet in a chain must
/// be supplied in `FilesystemTraversal::reserved`.
#[derive(Clone, Copy)]
pub struct InFlightChain<'a> {
    pub head: u32,
    pub size: u32,
    pub pcache: Option<&'a Cache<'a>>,
}

/// Conservative filesystem traversal starting at the littlefs superblock pair.
///
/// Both the global tail list (including split segments) and directory
/// references are followed, including orphaned pairs. Synthetic moves are not
/// applied, so old entries can remain reserved until recovery completes.
/// Callers must supply every externally held dirty/writing chain and reserved
/// block, and must not mutate the filesystem outside the allocator transaction.
/// The traversal uses fallible `alloc` storage for metadata pairs and a
/// block-count-sized bitmap to report each live physical block once.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub struct FilesystemTraversal<'a> {
    pub disk_version: u32,
    pub in_flight: &'a [InFlightChain<'a>],
    pub reserved: &'a [u32],
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl FilesystemTraversal<'_> {
    pub fn new(disk_version: u32) -> Self {
        Self {
            disk_version,
            in_flight: &[],
            reserved: &[],
        }
    }
}

/// Scratch entry for [`BufferedFilesystemTraversal`].
#[derive(Clone, Copy, Default)]
pub struct TraversalPair {
    pair: [u32; 2],
    tail: Option<usize>,
}

trait PairStorage {
    fn nodes(&self) -> &[TraversalPair];
    fn set_tail(&mut self, index: usize, tail: usize);
    fn push(&mut self, node: TraversalPair) -> Result<()>;
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl PairStorage for Vec<TraversalPair> {
    fn nodes(&self) -> &[TraversalPair] {
        self
    }
    fn set_tail(&mut self, index: usize, tail: usize) {
        self[index].tail = Some(tail);
    }
    fn push(&mut self, node: TraversalPair) -> Result<()> {
        self.try_reserve(1).map_err(|_| Error::NoMemory)?;
        Vec::push(self, node);
        Ok(())
    }
}

struct PairSlice<'a> {
    storage: &'a mut [TraversalPair],
    len: usize,
}

impl PairStorage for PairSlice<'_> {
    fn nodes(&self) -> &[TraversalPair] {
        &self.storage[..self.len]
    }
    fn set_tail(&mut self, index: usize, tail: usize) {
        self.storage[index].tail = Some(tail);
    }
    fn push(&mut self, node: TraversalPair) -> Result<()> {
        let slot = self.storage.get_mut(self.len).ok_or(Error::NoMemory)?;
        *slot = node;
        self.len += 1;
        Ok(())
    }
}

fn queue_pair(
    nodes: &mut impl PairStorage,
    pair: [u32; 2],
    count: usize,
    allow_overlap: bool,
) -> Result<usize> {
    if pair[0] == pair[1] || pair.iter().any(|&block| block as usize >= count) {
        return Err(Error::Corrupt);
    }
    for (index, node) in nodes.nodes().iter().enumerate() {
        let overlap = pair.iter().any(|block| node.pair.contains(block));
        if overlap {
            if node.pair.contains(&pair[0]) && node.pair.contains(&pair[1]) {
                return Ok(index);
            }
            if !allow_overlap {
                return Err(Error::Corrupt);
            }
        }
    }
    let index = nodes.nodes().len();
    nodes.push(TraversalPair { pair, tail: None })?;
    Ok(index)
}

/// Conservative filesystem traversal using caller-owned scratch.
///
/// The bitmap needs one bit per device block; `pairs` needs one entry per
/// reachable metadata pair. Insufficient scratch returns `NoMemory`. Like
/// `FilesystemTraversal`, all externally held in-flight chains and reserved
/// blocks must be supplied, and filesystem mutation must be excluded.
pub struct BufferedFilesystemTraversal<'a> {
    pub disk_version: u32,
    pub in_flight: &'a [InFlightChain<'a>],
    pub reserved: &'a [u32],
    pub bitmap: &'a mut [u8],
    pub pairs: &'a mut [TraversalPair],
}

/// Conservative recovery traversal that retains both halves of overlapping
/// metadata pairs, including half-orphans and pending-move references.
///
/// Both the old and new pairs are traversed independently and all visited
/// blocks are reserved once. The caller must serialize recovery and supply
/// every in-flight chain and reserved block. Unlike normal traversal, scratch
/// can require more than one pair per two device blocks; exhaustion fails closed.
pub struct RecoveryFilesystemTraversal<'a> {
    pub disk_version: u32,
    pub in_flight: &'a [InFlightChain<'a>],
    pub reserved: &'a [u32],
    pub bitmap: &'a mut [u8],
    pub pairs: &'a mut [TraversalPair],
}

/// Caller-owned scratch for allocating against a registry snapshot.
pub struct RegisteredTraversalScratch<'a> {
    pub reserved: &'a mut [u32],
    pub bitmap: &'a mut [u8],
    pub pairs: &'a mut [TraversalPair],
}

/// Allocate and register one block before returning it to the caller.
///
/// `N` is retained for API compatibility and does not limit tracked chains. The registry,
/// lookahead, device, and filesystem must belong to the same serialized mount,
/// and all open files and unlinked allocations must be registered. No caller
/// may reset the lookahead checkpoint or mutate the filesystem externally while
/// unpublished allocations exist. Registry snapshots do not establish recovery,
/// metadata fixup, or writable-mount safety.
///
/// Insufficient scratch or reservation capacity fails before allocation. A
/// traversal or reservation failure that poisons allocation also poisons the
/// registry; both must be discarded only after remount and recovery. A newly
/// allocated bad block remains reserved until verified publication or recovery.
pub fn allocate_registered<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    disk_version: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    file: FileId,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<u32> {
    registry.identity(file)?;
    if registry.available_reservations()? == 0 {
        return Err(Error::NoMemory);
    }
    let count = registry.block_count();
    if io.device.config().block_count != count as usize {
        lookahead.failed = true;
        registry.poison();
        return Err(Error::InvalidConfig);
    }
    if let Err(error) = lookahead.validate(count) {
        lookahead.failed = true;
        registry.poison();
        return Err(error);
    }
    let result = (|| {
        let traversal = registered_traversal(registry, scratch, disk_version)?;
        LookaheadAllocator::new(lookahead, traversal).allocate(io, rcache, directory)
    })();
    let block = match result {
        Ok(block) => block,
        Err(error) => {
            if lookahead.failed {
                registry.poison();
            }
            return Err(error);
        }
    };
    if let Err(error) = registry.reserve(file, block) {
        lookahead.failed = true;
        registry.poison();
        return Err(error);
    }
    Ok(block)
}

/// Block allocator backed by a registry snapshot and caller-owned scratch.
///
/// `N` is retained for API compatibility and does not limit tracked chains. Allocations
/// are reserved immediately; publication and registry chain updates remain the
/// caller's responsibility. A failed operation poisons both allocator and
/// registry until remount and recovery.
pub struct RegisteredBlockAllocator<
    'lookahead,
    'bitmap,
    'registry,
    'slots,
    'cache,
    'scratch,
    const N: usize,
> {
    lookahead: &'lookahead mut Lookahead<'bitmap>,
    registry: &'registry mut Registry<'slots, 'cache>,
    file: FileId,
    disk_version: u32,
    scratch: RegisteredTraversalScratch<'scratch>,
}

impl<'lookahead, 'bitmap, 'registry, 'slots, 'cache, 'scratch, const N: usize>
    RegisteredBlockAllocator<'lookahead, 'bitmap, 'registry, 'slots, 'cache, 'scratch, N>
{
    pub fn new(
        lookahead: &'lookahead mut Lookahead<'bitmap>,
        registry: &'registry mut Registry<'slots, 'cache>,
        file: FileId,
        disk_version: u32,
        scratch: RegisteredTraversalScratch<'scratch>,
    ) -> Result<Self> {
        registry.identity(file)?;
        lookahead.validate(registry.block_count())?;
        Ok(Self {
            lookahead,
            registry,
            file,
            disk_version,
            scratch,
        })
    }
}

impl<D: BlockDevice, const N: usize> BlockAllocator<D>
    for RegisteredBlockAllocator<'_, '_, '_, '_, '_, '_, N>
{
    fn begin(&mut self) -> Result<()> {
        self.registry.identity(self.file)?;
        if let Err(error) = self.lookahead.validate(self.registry.block_count()) {
            self.lookahead.failed = true;
            self.registry.poison();
            return Err(error);
        }
        Ok(())
    }

    fn allocate(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
    ) -> Result<u32> {
        allocate_registered::<N, D>(
            io,
            rcache,
            directory,
            self.disk_version,
            self.lookahead,
            self.registry,
            self.file,
            &mut self.scratch,
        )
    }

    fn retry_bad_block(&mut self, block: u32) -> bool {
        if self
            .lookahead
            .validate(self.registry.block_count())
            .is_err()
        {
            return false;
        }
        self.registry.has_reservation(block).unwrap_or(false)
    }

    fn committed(&mut self) {
        if !self.lookahead.failed && !self.registry.is_poisoned() {
            self.lookahead.start = ((self.lookahead.start as u64 + self.lookahead.next as u64)
                % self.lookahead.block_count as u64) as u32;
            self.lookahead.drop_window();
        }
    }

    fn failed(&mut self) {
        self.lookahead.failed = true;
        self.registry.poison();
    }
}

/// Allocate and perform a triggered hard-tail relocation transactionally.
///
/// This low-level helper only relocates a hard-tail successor with verified
/// references; it does not apply registered handle identity fixups. Use the
/// relocation-aware compaction/split wrappers when tracked identities must
/// be updated.
pub fn relocate_hard_tail_if_due<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    predecessor: &Directory,
    successor: &Directory,
    global: metadata::GlobalState,
    config: FileConfig,
    seed: u32,
    mut allocator: impl BlockAllocator<D>,
) -> Result<Option<(Directory, Directory)>> {
    if !config.metadata_relocation_due(successor)? {
        return Ok(None);
    }
    allocator.begin()?;
    let result = (|| {
        let replacement = allocator.allocate(io, rcache, successor)?;
        file::relocate_hard_tail(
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
    })();
    match result {
        Ok(relocated) => {
            BlockAllocator::<D>::committed(&mut allocator);
            Ok(Some(relocated))
        }
        Err(error) => {
            allocator.failed();
            Err(error)
        }
    }
}

/// The verified references required for one of the supported metadata
/// relocation transactions. Callers must establish there are no other refs.
#[derive(Clone, Copy)]
pub enum RelocationTopology<'a> {
    HardTail {
        predecessor: &'a Directory,
    },
    ChildInParentTail {
        parent: &'a Directory,
        child_id: u16,
    },
    ChildWithPredecessor {
        parent: &'a Directory,
        child_id: u16,
        predecessor: &'a Directory,
    },
}

/// Freshly discovered reference topology for a non-root metadata pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoveredRelocationTopology {
    HardTail {
        predecessor: Directory,
    },
    ChildInParentTail {
        parent: Directory,
        child_id: u16,
    },
    ChildWithPredecessor {
        parent: Directory,
        child_id: u16,
        predecessor: Directory,
    },
}

impl DiscoveredRelocationTopology {
    fn borrowed(&self) -> RelocationTopology<'_> {
        match self {
            Self::HardTail { predecessor } => RelocationTopology::HardTail { predecessor },
            Self::ChildInParentTail { parent, child_id } => RelocationTopology::ChildInParentTail {
                parent,
                child_id: *child_id,
            },
            Self::ChildWithPredecessor {
                parent,
                child_id,
                predecessor,
            } => RelocationTopology::ChildWithPredecessor {
                parent,
                child_id: *child_id,
                predecessor,
            },
        }
    }
}

fn same_metadata_pair(a: [u32; 2], b: [u32; 2]) -> bool {
    a == b || a == [b[1], b[0]]
}

/// Discover and validate every parent/tail reference before relocating a pair.
///
/// The caller must serialize access and provide complete clean global state.
/// Root relocation, orphaned or ambiguous topologies and disks other than
/// v2.0 or v2.1 are rejected. The returned snapshots must not be used after any mutation.
pub fn discover_relocation_topology<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    pair: [u32; 2],
    global: metadata::GlobalState,
    version: u32,
) -> Result<(Directory, DiscoveredRelocationTopology)> {
    global.require_no_pending_state()?;
    if pair
        .iter()
        .any(|b| *b < 2 || *b as usize >= io.device.config().block_count)
        || pair[0] == pair[1]
    {
        return Err(Error::Unsupported);
    }
    super::recovery::validate_relocation_topology(io, cache, version)?;
    let mut current = [0, 1];
    let mut previous: Option<Directory> = None;
    let mut target = None;
    let mut predecessor = None;
    let mut parent = None;
    for _ in 0..io.device.config().block_count {
        if current == [LFS_NULL; 2] {
            break;
        }
        let directory = metadata::fetch(io, cache, current, version, &mut 0)?;
        if directory.pair.iter().any(|b| pair.contains(b)) {
            if !same_metadata_pair(directory.pair, pair) || target.is_some() {
                return Err(Error::Unsupported);
            }
            target = Some(directory);
            predecessor = previous;
        }
        for id in 0..directory.count {
            let found = match metadata::find_tag(
                io,
                cache,
                &directory,
                None,
                Query {
                    mask: (0x7ff << 20) | (0x3ff << 10),
                    tag: Tag::new(LFS_TYPE_DIRSTRUCT, id, 0).0,
                    offset: 0,
                },
            ) {
                Ok(found) => found,
                Err(Error::NotFound) => continue,
                Err(error) => return Err(error),
            };
            if found.size != 8 {
                return Err(Error::Corrupt);
            }
            let mut data = [0; 8];
            io.read(None, cache, 8, found.block, found.offset, &mut data)?;
            let reference = [
                u32::from_le_bytes(data[..4].try_into().unwrap()),
                u32::from_le_bytes(data[4..].try_into().unwrap()),
            ];
            if reference.iter().any(|b| pair.contains(b)) {
                if !same_metadata_pair(reference, pair) || parent.is_some() {
                    return Err(Error::Unsupported);
                }
                parent = Some((directory, id));
            }
        }
        previous = Some(directory);
        current = directory.tail;
    }
    if current != [LFS_NULL; 2] {
        return Err(Error::Corrupt);
    }
    let directory = target.ok_or(Error::NotFound)?;
    let predecessor = predecessor.ok_or(Error::Unsupported)?;
    let topology = match (predecessor.split, parent) {
        (true, None) => DiscoveredRelocationTopology::HardTail { predecessor },
        (false, Some((parent, child_id))) if same_metadata_pair(parent.pair, predecessor.pair) => {
            DiscoveredRelocationTopology::ChildInParentTail { parent, child_id }
        }
        (false, Some((parent, child_id))) => DiscoveredRelocationTopology::ChildWithPredecessor {
            parent,
            child_id,
            predecessor,
        },
        _ => return Err(Error::Unsupported),
    };
    Ok((directory, topology))
}

/// Updated reference-pair snapshots returned after metadata relocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdatedRelocationTopology {
    HardTail {
        predecessor: Directory,
    },
    ChildInParentTail {
        parent: Directory,
    },
    ChildWithPredecessor {
        parent: Directory,
        predecessor: Directory,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelocatedDirectory {
    pub directory: Directory,
    pub topology: UpdatedRelocationTopology,
}

fn allocate_from_registry_snapshot<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    disk_version: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<u32> {
    let count = registry.block_count();
    if io.device.config().block_count != count as usize {
        lookahead.failed = true;
        return Err(Error::InvalidConfig);
    }
    if let Err(error) = lookahead.validate(count) {
        lookahead.failed = true;
        return Err(error);
    }
    let traversal = registered_traversal(registry, scratch, disk_version)?;
    LookaheadAllocator::new(lookahead, traversal).allocate(io, rcache, directory)
}

pub(super) fn commit_lookahead(lookahead: &mut Lookahead<'_>) {
    if !lookahead.failed {
        lookahead.start = ((lookahead.start as u64 + lookahead.next as u64)
            % lookahead.block_count as u64) as u32;
        lookahead.drop_window();
    }
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
struct MetadataSnapshotAllocator<'a, 'window, 'slots, 'cache, 'scratch, const N: usize> {
    lookahead: &'a mut Lookahead<'window>,
    registry: &'a Registry<'slots, 'cache>,
    scratch: &'a mut RegisteredTraversalScratch<'scratch>,
    version: u32,
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl<D: BlockDevice, const N: usize> BlockAllocator<D>
    for MetadataSnapshotAllocator<'_, '_, '_, '_, '_, N>
{
    fn allocate(
        &mut self,
        io: &mut BlockIo<'_, D>,
        cache: &mut Cache<'_>,
        directory: &Directory,
    ) -> Result<u32> {
        allocate_from_registry_snapshot::<N, D>(
            io,
            cache,
            directory,
            self.version,
            self.lookahead,
            self.registry,
            self.scratch,
        )
    }

    fn retry_bad_block(&mut self, _block: u32) -> bool {
        !self.lookahead.failed
    }

    fn committed(&mut self) {
        commit_lookahead(self.lookahead);
    }

    fn failed(&mut self) {
        self.lookahead.failed = true;
    }
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub(super) fn create_file_with_split<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    head: &Directory,
    global: metadata::GlobalState,
    name: &[u8],
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<TrackedMutations<(Directory, file::File)>> {
    let result = registry.metadata_reported_transaction(|registry| {
        let allocator = MetadataSnapshotAllocator::<N> {
            lookahead,
            registry,
            scratch,
            version: config.disk_version,
        };
        file::File::create_in_chain_with_split_reported(
            io,
            pcache,
            rcache,
            head,
            global,
            name,
            &[],
            &mut [],
            config,
            seed,
            allocator,
        )
    });
    match result {
        Ok((value, changes)) => Ok(TrackedMutations { value, changes }),
        Err(error) => Err(error),
    }
}

/// Check C's fixed-superblock expansion trigger and free-space threshold.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub(super) fn root_expansion_due<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    root: &Directory,
    config: FileConfig,
    registry: &Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<bool> {
    if !(root.pair == [0, 1] || root.pair == [1, 0]) || config.block_cycles < 0 {
        return Ok(false);
    }
    if config.block_cycles == 0 {
        return Err(Error::InvalidConfig);
    }
    let period = ((config.block_cycles as u32) + 1) | 1;
    if root.revision.wrapping_add(1) % period != 0 {
        return Ok(false);
    }
    let count = registry.block_count();
    let mut traversal = registered_traversal(registry, scratch, config.disk_version)?;
    let live = count_live_blocks(&mut traversal, io, rcache, root)?;
    let free = count.checked_sub(live).ok_or(Error::Corrupt)?;
    Ok(free > count / 8 && free >= 2)
}

/// Expand the fixed root using registered allocation and identity fixups.
/// The caller must refresh its mounted root after this transaction.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub fn expand_root_registered<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    root: &Directory,
    global: metadata::GlobalState,
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<TrackedMutation<(Directory, Directory)>> {
    if !(root.pair == [0, 1] || root.pair == [1, 0]) {
        return Err(Error::Unsupported);
    }
    let result = registry.metadata_reported_transaction(|registry| {
        loop {
            let first = allocate_from_registry_snapshot::<N, D>(
                io,
                rcache,
                root,
                config.disk_version,
                lookahead,
                registry,
                scratch,
            )?;
            let second = allocate_from_registry_snapshot::<N, D>(
                io,
                rcache,
                root,
                config.disk_version,
                lookahead,
                registry,
                scratch,
            )?;
            let pair = [first, second];
            let mut attempt = MetadataAttempt::new(&mut *io.device, pair);
            let outcome = {
                let mut traced = BlockIo::new(&mut attempt, io.geometry)?;
                file::expand_root(
                    &mut traced,
                    pcache,
                    rcache,
                    root,
                    global,
                    pair,
                    config,
                    seed,
                )
            };
            match outcome {
                Err(Error::Corrupt) if attempt.can_retry() => {
                    pcache.zero();
                    rcache.drop_contents();
                }
                Err(error) => return Err(error),
                Ok(value) => {
                    let change = MetadataChange::Split {
                        pair: root.pair,
                        tail: value.1.pair,
                        at: 0,
                    };
                    return Ok((value, [change]));
                }
            }
        }
    });
    match result {
        Ok((value, [change])) => {
            commit_lookahead(lookahead);
            Ok(TrackedMutation { value, change })
        }
        Err(error) => {
            lookahead.failed = true;
            registry.poison();
            Err(error)
        }
    }
}

pub(super) fn split_segment_registered<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: metadata::GlobalState,
    at: u16,
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<()> {
    let result = registry.metadata_reported_transaction(|registry| {
        loop {
            let a = allocate_from_registry_snapshot::<N, D>(
                io,
                rcache,
                directory,
                config.disk_version,
                lookahead,
                registry,
                scratch,
            )?;
            let b = allocate_from_registry_snapshot::<N, D>(
                io,
                rcache,
                directory,
                config.disk_version,
                lookahead,
                registry,
                scratch,
            )?;
            let mut attempt = MetadataAttempt::new(&mut *io.device, [a, b]);
            let outcome = {
                let mut traced = BlockIo::new(&mut attempt, io.geometry)?;
                file::split_directory(
                    &mut traced,
                    pcache,
                    rcache,
                    directory,
                    global,
                    at,
                    [a, b],
                    config,
                    seed,
                )
            };
            match outcome {
                Err(Error::Corrupt) if attempt.can_retry() => {
                    pcache.zero();
                    rcache.drop_contents();
                }
                Err(error) => return Err(error),
                Ok((_, tail)) => {
                    return Ok((
                        (),
                        [MetadataChange::Split {
                            pair: directory.pair,
                            tail: tail.pair,
                            at,
                        }],
                    ));
                }
            }
        }
    });
    match result {
        Ok(_) => {
            commit_lookahead(lookahead);
            Ok(())
        }
        Err(error) => {
            lookahead.failed = true;
            registry.poison();
            Err(error)
        }
    }
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub(super) enum MkdirAttempt {
    Published(Directory),
    Relocate([u32; 2]),
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
struct OptionalChange(Option<MetadataChange>);

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl AsRef<[MetadataChange]> for OptionalChange {
    fn as_ref(&self) -> &[MetadataChange] {
        self.0.as_slice()
    }
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub(super) fn mkdir_path_registered<const N: usize, D: BlockDevice>(
    ns: &super::namespace::Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    path: &[u8],
    config: FileConfig,
    seed: &mut u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
    change: MetadataChange,
) -> Result<MkdirAttempt> {
    registry
        .metadata_reported_transaction(|registry| {
            let allocator = MetadataSnapshotAllocator::<N> {
                lookahead,
                registry,
                scratch,
                version: config.disk_version,
            };
            let mut needs_relocation = false;
            let mut created_pair = None;
            let result = super::mutation::mkdir_signalling(
                ns,
                io,
                pcache,
                rcache,
                path,
                config,
                seed,
                allocator,
                true,
                &mut needs_relocation,
                &mut created_pair,
            );
            match result {
                Ok(directory) => Ok((
                    MkdirAttempt::Published(directory),
                    OptionalChange(Some(change)),
                )),
                Err(Error::Unsupported) if needs_relocation => Ok((
                    MkdirAttempt::Relocate(created_pair.ok_or(Error::Corrupt)?),
                    OptionalChange(None),
                )),
                Err(error) => Err(error),
            }
        })
        .map(|(attempt, _)| attempt)
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub(super) fn rename_path_registered<const N: usize, D: BlockDevice>(
    ns: &super::namespace::Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    old: &[u8],
    new: &[u8],
    config: FileConfig,
    seed: &mut u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
    change: MetadataChange,
) -> Result<Option<Directory>> {
    registry
        .metadata_reported_transaction(|registry| {
            let allocator = MetadataSnapshotAllocator::<N> {
                lookahead,
                registry,
                scratch,
                version: config.disk_version,
            };
            let mut needs_relocation = false;
            let result = super::mutation::rename_signalling(
                ns,
                io,
                pcache,
                rcache,
                old,
                new,
                config,
                seed,
                allocator,
                true,
                &mut needs_relocation,
            );
            match result {
                Ok(directory) => Ok((Some(directory), OptionalChange(Some(change)))),
                Err(Error::Unsupported) if needs_relocation => Ok((None, OptionalChange(None))),
                Err(error) => Err(error),
            }
        })
        .map(|(directory, _)| directory)
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub(super) fn remove_path_registered<const N: usize, D: BlockDevice>(
    ns: &super::namespace::Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    path: &[u8],
    config: FileConfig,
    seed: &mut u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
    change: MetadataChange,
) -> Result<Directory> {
    registry.metadata_transaction(&[change], |registry| {
        let allocator = MetadataSnapshotAllocator::<N> {
            lookahead,
            registry,
            scratch,
            version: config.disk_version,
        };
        super::mutation::remove(ns, io, pcache, rcache, path, config, seed, allocator)
    })
}

fn relocate_directory<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    topology: RelocationTopology<'_>,
    global: metadata::GlobalState,
    replacement: u32,
    config: FileConfig,
    seed: u32,
) -> Result<RelocatedDirectory> {
    match topology {
        RelocationTopology::HardTail { predecessor } => {
            let (predecessor, directory) = file::relocate_hard_tail(
                io,
                pcache,
                rcache,
                predecessor,
                directory,
                global,
                replacement,
                config,
                seed,
            )?;
            Ok(RelocatedDirectory {
                directory,
                topology: UpdatedRelocationTopology::HardTail { predecessor },
            })
        }
        RelocationTopology::ChildInParentTail { parent, child_id } => {
            let (parent, directory) = file::relocate_child_in_parent_tail(
                io,
                pcache,
                rcache,
                parent,
                child_id,
                directory,
                global,
                replacement,
                config,
                seed,
            )?;
            Ok(RelocatedDirectory {
                directory,
                topology: UpdatedRelocationTopology::ChildInParentTail { parent },
            })
        }
        RelocationTopology::ChildWithPredecessor {
            parent,
            child_id,
            predecessor,
        } => {
            let (parent, predecessor, directory) = file::relocate_child_with_predecessor(
                io,
                pcache,
                rcache,
                parent,
                child_id,
                predecessor,
                directory,
                global,
                replacement,
                config,
                seed,
            )?;
            Ok(RelocatedDirectory {
                directory,
                topology: UpdatedRelocationTopology::ChildWithPredecessor {
                    parent,
                    predecessor,
                },
            })
        }
    }
}

// Track writes to the selected block separately from all other writes.
// A fault on another block or during sync has ambiguous provenance.
pub(super) struct MetadataAttempt<'a, D> {
    device: &'a mut D,
    fresh: [u32; 2],
    attempted_fresh: bool,
    touched_other: bool,
    other_fault: core::cell::Cell<bool>,
    fresh_read_fault: core::cell::Cell<bool>,
}

impl<'a, D> MetadataAttempt<'a, D> {
    pub(super) fn new(device: &'a mut D, fresh: [u32; 2]) -> Self {
        Self {
            device,
            fresh,
            attempted_fresh: false,
            touched_other: false,
            other_fault: core::cell::Cell::new(false),
            fresh_read_fault: core::cell::Cell::new(false),
        }
    }

    pub(super) fn can_retry(&self) -> bool {
        self.attempted_fresh && !self.touched_other && !self.other_fault.get()
    }

    pub(super) fn can_retry_active(&self) -> bool {
        self.can_retry() && !self.fresh_read_fault.get()
    }
}

impl<D: BlockDevice> BlockDevice for MetadataAttempt<'_, D> {
    fn config(&self) -> crate::types::Config {
        self.device.config()
    }

    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
        let result = self.device.read(block, off, out);
        if result.is_err() {
            if self.fresh.contains(&block) {
                self.fresh_read_fault.set(true);
            } else {
                self.other_fault.set(true);
            }
        }
        result
    }

    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()> {
        if self.fresh.contains(&block) {
            self.attempted_fresh = true;
        } else {
            self.touched_other = true;
        }
        self.device.prog(block, off, data)
    }

    fn erase(&mut self, block: u32) -> Result<()> {
        if self.fresh.contains(&block) {
            self.attempted_fresh = true;
        } else {
            self.touched_other = true;
        }
        self.device.erase(block)
    }

    fn sync(&mut self) -> Result<()> {
        let result = self.device.sync();
        if result.is_err() {
            self.other_fault.set(true);
        }
        result
    }
}

/// Relocate a due directory pair and apply its registry identity fixup.
///
/// Allocation uses the registry snapshot plus the persistent lookahead
/// checkpoint. The allocated block is not entered as a file reservation: the
/// same serialized lookahead must be used throughout this transaction, and a
/// failure poisons both the lookahead and registry. The supplied topology must
/// describe every reference to the pair; unsupported topologies fail closed.
pub fn relocate_directory_if_due<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    topology: RelocationTopology<'_>,
    global: metadata::GlobalState,
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<Option<TrackedMutation<RelocatedDirectory>>> {
    if !config.metadata_relocation_due(directory)? {
        return Ok(None);
    }
    let replacement = match allocate_from_registry_snapshot::<N, D>(
        io,
        rcache,
        directory,
        config.disk_version,
        lookahead,
        registry,
        scratch,
    ) {
        Ok(block) => block,
        Err(error) => {
            if lookahead.failed {
                registry.poison();
            }
            return Err(error);
        }
    };
    let target = [replacement, directory.pair[0]];
    let change = MetadataChange::Relocate {
        from: directory.pair,
        to: target,
    };
    let result = registry.metadata_transaction(&[change], |_| {
        relocate_directory(
            io,
            pcache,
            rcache,
            directory,
            topology,
            global,
            replacement,
            config,
            seed,
        )
    });
    match result {
        Ok(relocated) => {
            commit_lookahead(lookahead);
            Ok(Some(TrackedMutation {
                value: relocated,
                change,
            }))
        }
        Err(error) => {
            lookahead.failed = true;
            registry.poison();
            Err(error)
        }
    }
}

/// A failed registered relocation or split, with completed identity changes.
/// If `uncertain_topology` is true the registry remains poisoned and callers
/// must not reuse handles without resolving the final on-disk topology.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
#[derive(Debug)]
pub struct RelocationFailure {
    pub error: Error,
    pub committed_changes: Vec<MetadataChange>,
    pub uncertain_topology: bool,
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
fn reporting_relocation<T>(
    registry: &mut Registry<'_, '_>,
    operation: impl FnOnce(&mut Registry<'_, '_>) -> Result<T>,
) -> core::result::Result<T, RelocationFailure> {
    if let Err(error) = registry.begin_metadata_journal() {
        return Err(RelocationFailure {
            error,
            committed_changes: Vec::new(),
            uncertain_topology: registry.is_poisoned(),
        });
    }
    let outcome = operation(registry);
    let committed_changes = registry.finish_metadata_journal();
    outcome.map_err(|error| RelocationFailure {
        error,
        committed_changes,
        uncertain_topology: registry.is_poisoned(),
    })
}

/// A uniquely verified single-pair relocation after remount.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedRelocation {
    pub root: Directory,
    pub change: Option<MetadataChange>,
}

/// Remount and verify which side of one candidate relocation is reachable.
/// The caller must first complete recovery. This intentionally handles only one
/// relocation, not uncertain splits or a chain of ambiguous changes.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub fn resolve_relocation_after_remount<D: BlockDevice>(
    device: &mut D,
    options: super::lifecycle::Options,
    read: &mut [u8],
    prog: &mut [u8],
    candidate: MetadataChange,
) -> Result<ResolvedRelocation> {
    let MetadataChange::Relocate { from, to } = candidate else {
        return Err(Error::Invalid);
    };
    if from[0] == from[1]
        || to[0] == to[1]
        || same_metadata_pair(from, to)
        || from.iter().filter(|block| to.contains(block)).count() != 1
    {
        return Err(Error::Invalid);
    }
    let mounted = super::lifecycle::mount(device, options, read, prog)?;
    if mounted.needs_superblock_upgrade {
        return Err(Error::Unsupported);
    }
    let global = mounted.global_state;
    global.require_no_pending_state()?;
    let version = mounted.superblock.version;
    let root = mounted.root;
    let device = mounted.unmount();
    let mut io = BlockIo::new(device, options.geometry)?;
    let mut cache = Cache::new(read);
    let old = discover_relocation_topology(&mut io, &mut cache, from, global, version);
    let new = discover_relocation_topology(&mut io, &mut cache, to, global, version);
    let absent = |result: &Result<(Directory, DiscoveredRelocationTopology)>| {
        matches!(result, Err(Error::NotFound | Error::Unsupported))
    };
    let change = if old.is_ok() && absent(&new) {
        None
    } else if new.is_ok() && absent(&old) {
        Some(candidate)
    } else {
        return Err(Error::Unsupported);
    };
    Ok(ResolvedRelocation { root, change })
}

/// Reporting variant of `relocate_directory_if_due`.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub fn relocate_directory_if_due_reported<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    topology: RelocationTopology<'_>,
    global: metadata::GlobalState,
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> core::result::Result<Option<TrackedMutation<RelocatedDirectory>>, RelocationFailure> {
    reporting_relocation(registry, |registry| {
        relocate_directory_if_due::<N, D>(
            io, pcache, rcache, directory, topology, global, config, seed, lookahead, registry,
            scratch,
        )
    })
}

/// Reporting variant of `compact_directory_discovering_with_root`.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub fn compact_directory_discovering_with_root_reported<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: metadata::GlobalState,
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> core::result::Result<
    (
        Directory,
        Option<TrackedMutation<UpdatedRelocationTopology>>,
        Directory,
    ),
    RelocationFailure,
> {
    reporting_relocation(registry, |registry| {
        compact_directory_discovering_with_root::<N, D>(
            io, pcache, rcache, directory, global, config, seed, lookahead, registry, scratch,
        )
    })
}

/// Reporting variant of `compact_directory_with_relocation`.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub fn compact_directory_with_relocation_reported<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    topology: RelocationTopology<'_>,
    global: metadata::GlobalState,
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> core::result::Result<
    (
        Directory,
        Option<TrackedMutation<UpdatedRelocationTopology>>,
    ),
    RelocationFailure,
> {
    reporting_relocation(registry, |registry| {
        compact_directory_with_relocation::<N, D>(
            io, pcache, rcache, directory, topology, global, config, seed, lookahead, registry,
            scratch,
        )
    })
}

/// Reporting variant of `split_directory_with_relocation`.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub fn split_directory_with_relocation_reported<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    topology: RelocationTopology<'_>,
    global: metadata::GlobalState,
    split_id: u16,
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> core::result::Result<
    TrackedMutations<(Directory, Directory, Option<UpdatedRelocationTopology>)>,
    RelocationFailure,
> {
    reporting_relocation(registry, |registry| {
        split_directory_with_relocation::<N, D>(
            io, pcache, rcache, directory, topology, global, split_id, config, seed, lookahead,
            registry, scratch,
        )
    })
}

/// Compact a freshly fetched directory, discovering its topology when wear
/// relocation is due. Identity fixups are applied to the supplied registry.
/// A failed discovery performs no writes; a failed commit poisons the registry
/// and lookahead and requires remount/recovery. A corrupt inactive compaction
/// target may be replaced after topology discovery. Full referring parents and
/// predecessors are prepared first, including non-root hard-tail-only pairs.
/// Preparation is iteratively bounded by filesystem size and can split non-root
/// referring segments. This entry point rejects mounted-root preparation; use
/// [`compact_directory_discovering_with_root`] to obtain its updated identity.
/// Ambiguous source or sync errors and fixed-root replacement remain unsupported.
pub fn compact_directory_discovering<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: metadata::GlobalState,
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<(
    Directory,
    Option<TrackedMutation<UpdatedRelocationTopology>>,
)> {
    compact_directory_discovering_impl::<N, D>(
        io, pcache, rcache, directory, global, config, seed, lookahead, registry, scratch, false,
    )
}

/// Like `compact_directory_discovering`, but permits expanded-root preparation
/// and returns the resulting mounted root. Callers must replace any cached root
/// before resolving another path.
pub fn compact_directory_discovering_with_root<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: metadata::GlobalState,
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<(
    Directory,
    Option<TrackedMutation<UpdatedRelocationTopology>>,
    Directory,
)> {
    let (directory, change) = compact_directory_discovering_impl::<N, D>(
        io, pcache, rcache, directory, global, config, seed, lookahead, registry, scratch, true,
    )?;
    let root =
        registry.after_metadata_commit(|_| find_mounted_root(io, rcache, config.disk_version))?;
    Ok((directory, change, root))
}

fn find_mounted_root<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    version: u32,
) -> Result<Directory> {
    let mut pair = [0, 1];
    let mut root = None;
    for _ in 0..io.device.config().block_count {
        if pair == [LFS_NULL; 2] {
            return root.ok_or(Error::Corrupt);
        }
        let dir = metadata::fetch(io, cache, pair, version, &mut 0)?;
        match metadata::find_tag(
            io,
            cache,
            &dir,
            None,
            Query {
                mask: 0x7fff_fc00,
                tag: Tag::new(LFS_TYPE_SUPERBLOCK, 0, 0).0,
                offset: 0,
            },
        ) {
            Ok(tag) if tag.size == 8 => {
                let mut magic = [0; 8];
                io.read(None, cache, 8, tag.block, tag.offset, &mut magic)?;
                if &magic == b"littlefs" {
                    root = Some(dir);
                }
            }
            Ok(_) | Err(Error::NotFound) => {}
            Err(error) => return Err(error),
        }
        pair = dir.tail;
    }
    Err(Error::Corrupt)
}

fn compact_directory_discovering_impl<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: metadata::GlobalState,
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
    allow_root: bool,
) -> Result<(
    Directory,
    Option<TrackedMutation<UpdatedRelocationTopology>>,
)> {
    let selected =
        select_relocation_preparation(io, pcache, rcache, directory, global, config, allow_root)?;
    if matches!(selected, RelocationPreparation::Compact(selected) if selected == *directory) {
        return compact_directory_discovering_single::<N, D>(
            io, pcache, rcache, directory, global, config, seed, lookahead, registry, scratch,
        );
    }
    prepare_relocation_reference::<N, D>(
        io, pcache, rcache, selected, global, config, seed, lookahead, registry, scratch,
    )?;
    registry.after_metadata_commit(|registry| {
        let count = io.device.config().block_count;
        let max_preparations = count.saturating_mul(count).max(1);
        for _ in 0..max_preparations {
            let selected = select_relocation_preparation(io, pcache, rcache, directory, global, config, allow_root)?;
            if matches!(selected, RelocationPreparation::Compact(selected) if selected == *directory) {
                return compact_directory_discovering_single::<N, D>(
                    io, pcache, rcache, directory, global, config, seed, lookahead, registry, scratch,
                );
            }
            prepare_relocation_reference::<N, D>(
                io, pcache, rcache, selected, global, config, seed, lookahead, registry, scratch,
            )?;
        }
        Err(Error::Unsupported)
    })
}

#[derive(Clone, Copy)]
enum RelocationPreparation {
    Compact(Directory),
    Split(Directory, u16),
}

fn prepare_relocation_reference<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    preparation: RelocationPreparation,
    global: metadata::GlobalState,
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<()> {
    match preparation {
        RelocationPreparation::Compact(directory) => {
            compact_directory_discovering_single::<N, D>(
                io, pcache, rcache, &directory, global, config, seed, lookahead, registry, scratch,
            )?;
            Ok(())
        }
        RelocationPreparation::Split(directory, at) => split_segment_registered::<N, D>(
            io, pcache, rcache, &directory, global, at, config, seed, lookahead, registry, scratch,
        ),
    }
}

// Rediscover the original target after each intermediate commit: a split can
// move both the parent record and the predecessor to different segments.
fn select_relocation_preparation<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: metadata::GlobalState,
    config: FileConfig,
    allow_root: bool,
) -> Result<RelocationPreparation> {
    let mut current = *directory;
    for _ in 0..io.device.config().block_count {
        if !config.metadata_relocation_due(&current)? {
            return Ok(RelocationPreparation::Compact(current));
        }
        let (fresh, topology) =
            discover_relocation_topology(io, rcache, current.pair, global, config.disk_version)?;
        if fresh != current {
            return Err(Error::Unsupported);
        }
        let references = match topology {
            DiscoveredRelocationTopology::ChildInParentTail { parent, child_id } => {
                [Some((parent, 24, child_id)), None]
            }
            DiscoveredRelocationTopology::ChildWithPredecessor {
                parent,
                child_id,
                predecessor,
            } => [
                Some((parent, 28, child_id)),
                Some((predecessor, 28, predecessor.count.saturating_sub(1))),
            ],
            DiscoveredRelocationTopology::HardTail { predecessor } => [
                Some((predecessor, 12, predecessor.count.saturating_sub(1))),
                None,
            ],
        };
        let mut next = None;
        for (reference, needed, id) in references.into_iter().flatten() {
            let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
            let full = !reference.erased
                || file::metadata_capacity(limit, reference.offset, config.disk_version) < needed;
            if !full {
                continue;
            }
            if config.metadata_relocation_due(&reference)? {
                let (_, reference_topology) = discover_relocation_topology(
                    io,
                    rcache,
                    reference.pair,
                    global,
                    config.disk_version,
                )?;
                if !allow_root
                    && matches!(
                        reference_topology,
                        DiscoveredRelocationTopology::HardTail { .. }
                    )
                {
                    match metadata::find_tag(
                        io,
                        rcache,
                        &reference,
                        None,
                        Query {
                            mask: (0x7ff << 20) | (0x3ff << 10),
                            tag: Tag::new(LFS_TYPE_SUPERBLOCK, 0, 0).0,
                            offset: 0,
                        },
                    ) {
                        Ok(_) => return Err(Error::Unsupported),
                        Err(Error::NotFound) => {}
                        Err(error) => return Err(error),
                    }
                }
                next = Some(reference);
                break;
            }
            if file::split_point_for_insert(io, pcache, rcache, &reference, id, needed, config)?
                .is_some()
            {
                let at = file::split_point_for_insert(
                    io,
                    pcache,
                    rcache,
                    &reference,
                    id,
                    if needed == 24 { 28 } else { needed },
                    config,
                )?
                .ok_or(Error::Corrupt)?;
                match metadata::find_tag(
                    io,
                    rcache,
                    &reference,
                    None,
                    Query {
                        mask: (0x7ff << 20) | (0x3ff << 10),
                        tag: Tag::new(LFS_TYPE_SUPERBLOCK, 0, 0).0,
                        offset: 0,
                    },
                ) {
                    Ok(_) if !allow_root => return Err(Error::Unsupported),
                    Ok(_) | Err(Error::NotFound) => {}
                    Err(error) => return Err(error),
                }
                return Ok(RelocationPreparation::Split(reference, at));
            }
        }
        match next {
            Some(reference) => current = reference,
            None => return Ok(RelocationPreparation::Compact(current)),
        }
    }
    Err(Error::Unsupported)
}

fn compact_directory_discovering_single<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: metadata::GlobalState,
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<(
    Directory,
    Option<TrackedMutation<UpdatedRelocationTopology>>,
)> {
    struct Changes(Option<MetadataChange>);
    impl AsRef<[MetadataChange]> for Changes {
        fn as_ref(&self) -> &[MetadataChange] {
            self.0.as_slice()
        }
    }
    let due = config.metadata_relocation_due(directory)?;
    let result = registry.metadata_reported_transaction(|registry| {
        if !due {
            let mut attempt = MetadataAttempt::new(&mut *io.device, [directory.pair[1]; 2]);
            let compacted = {
                let mut traced = BlockIo::new(&mut attempt, io.geometry)?;
                file::compact_directory(
                    &mut traced,
                    pcache,
                    rcache,
                    directory,
                    Some(global),
                    config,
                    seed,
                )
            };
            match compacted {
                Ok(compacted) => return Ok(((compacted, None), Changes(None))),
                Err(Error::Corrupt) if attempt.can_retry() => {
                    pcache.zero();
                    rcache.drop_contents();
                }
                Err(error) => return Err(error),
            }
        }
        let (fresh, mut topology) =
            discover_relocation_topology(io, rcache, directory.pair, global, config.disk_version)?;
        if fresh != *directory {
            return Err(Error::Unsupported);
        }
        let parent = match &mut topology {
            DiscoveredRelocationTopology::ChildInParentTail { parent, .. } => Some((parent, 24)),
            DiscoveredRelocationTopology::ChildWithPredecessor { parent, .. } => Some((parent, 28)),
            DiscoveredRelocationTopology::HardTail { .. } => None,
        };
        if let Some((parent, needed)) = parent {
            let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
            if !parent.erased
                || file::metadata_capacity(limit, parent.offset, config.disk_version) < needed
            {
                *parent = file::compact_directory(
                    io,
                    pcache,
                    rcache,
                    parent,
                    Some(global),
                    config,
                    seed,
                )?;
                if file::metadata_capacity(limit, parent.offset, config.disk_version) < needed {
                    return Err(Error::Unsupported);
                }
            }
        }
        loop {
            let replacement = allocate_from_registry_snapshot::<N, D>(
                io,
                rcache,
                &fresh,
                config.disk_version,
                lookahead,
                registry,
                scratch,
            )?;
            let mut attempt = MetadataAttempt::new(&mut *io.device, [replacement, replacement]);
            let outcome = {
                let mut traced = BlockIo::new(&mut attempt, io.geometry)?;
                relocate_directory(
                    &mut traced,
                    pcache,
                    rcache,
                    &fresh,
                    topology.borrowed(),
                    global,
                    replacement,
                    config,
                    seed,
                )
            };
            match outcome {
                Err(Error::Corrupt) if attempt.can_retry() => {
                    pcache.zero();
                    rcache.drop_contents();
                }
                Err(error) => return Err(error),
                Ok(relocated) => {
                    let change = MetadataChange::Relocate {
                        from: fresh.pair,
                        to: [replacement, fresh.pair[0]],
                    };
                    return Ok((
                        (
                            relocated.directory,
                            Some(TrackedMutation {
                                value: relocated.topology,
                                change,
                            }),
                        ),
                        Changes(Some(change)),
                    ));
                }
            }
        }
    });
    match result {
        Ok((result, changes)) => {
            if changes.0.is_some() {
                commit_lookahead(lookahead);
            }
            Ok(result)
        }
        Err(error) => {
            lookahead.failed = true;
            registry.poison();
            Err(error)
        }
    }
}

/// Compact a directory, relocating it first when its configured revision
/// trigger is due. Identity fixups and the metadata commits share one registry
/// transaction; unsupported reference topologies remain fail-closed. When due,
/// relocation itself publishes the compact metadata copy.
pub fn compact_directory_with_relocation<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    topology: RelocationTopology<'_>,
    global: metadata::GlobalState,
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<(
    Directory,
    Option<TrackedMutation<UpdatedRelocationTopology>>,
)> {
    let due = config.metadata_relocation_due(directory)?;
    if !due {
        return registry.metadata_transaction(&[], |_| {
            file::compact_directory(io, pcache, rcache, directory, Some(global), config, seed)
                .map(|compacted| (compacted, None))
        });
    }

    let replacement = match allocate_from_registry_snapshot::<N, D>(
        io,
        rcache,
        directory,
        config.disk_version,
        lookahead,
        registry,
        scratch,
    ) {
        Ok(block) => block,
        Err(error) => {
            if lookahead.failed {
                registry.poison();
            }
            return Err(error);
        }
    };
    let change = MetadataChange::Relocate {
        from: directory.pair,
        to: [replacement, directory.pair[0]],
    };
    let result = registry.metadata_transaction(&[change], |_| {
        let relocated = relocate_directory(
            io,
            pcache,
            rcache,
            directory,
            topology,
            global,
            replacement,
            config,
            seed,
        )?;
        Ok((
            relocated.directory,
            Some(TrackedMutation {
                value: relocated.topology,
                change,
            }),
        ))
    });
    match result {
        Ok(result) => {
            commit_lookahead(lookahead);
            Ok(result)
        }
        Err(error) => {
            lookahead.failed = true;
            registry.poison();
            Err(error)
        }
    }
}

/// Split a directory using lookahead-allocated pairs and registry fixups. If
/// the source pair is due for wear relocation, relocation and splitting are
/// performed in one identity transaction and the required parent/predecessor
/// metadata is updated first.
pub fn split_directory_with_relocation<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    topology: RelocationTopology<'_>,
    global: metadata::GlobalState,
    split_id: u16,
    config: FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<TrackedMutations<(Directory, Directory, Option<UpdatedRelocationTopology>)>> {
    let due = config.metadata_relocation_due(directory)?;
    let replacement = if due {
        match allocate_from_registry_snapshot::<N, D>(
            io,
            rcache,
            directory,
            config.disk_version,
            lookahead,
            registry,
            scratch,
        ) {
            Ok(block) => Some(block),
            Err(error) => {
                if lookahead.failed {
                    registry.poison();
                }
                return Err(error);
            }
        }
    } else {
        None
    };
    let first = match allocate_from_registry_snapshot::<N, D>(
        io,
        rcache,
        directory,
        config.disk_version,
        lookahead,
        registry,
        scratch,
    ) {
        Ok(block) => block,
        Err(error) => {
            if replacement.is_some() || lookahead.failed {
                lookahead.failed = true;
                registry.poison();
            }
            return Err(error);
        }
    };
    let second = match allocate_from_registry_snapshot::<N, D>(
        io,
        rcache,
        directory,
        config.disk_version,
        lookahead,
        registry,
        scratch,
    ) {
        Ok(block) => block,
        Err(error) => {
            lookahead.failed = true;
            registry.poison();
            return Err(error);
        }
    };
    let new_pair = [first, second];
    let split_pair = replacement
        .map(|block| [block, directory.pair[0]])
        .unwrap_or(directory.pair);
    let split_change = MetadataChange::Split {
        pair: split_pair,
        tail: new_pair,
        at: split_id,
    };
    let result = if let Some(block) = replacement {
        let change = MetadataChange::Relocate {
            from: directory.pair,
            to: [block, directory.pair[0]],
        };
        match registry.metadata_transaction(&[change], |_| {
            relocate_directory(
                io, pcache, rcache, directory, topology, global, block, config, seed,
            )
        }) {
            Ok(relocated) => registry.after_metadata_commit(|registry| {
                registry.metadata_transaction(&[split_change], |_| {
                    let (head, tail) = file::split_directory(
                        io,
                        pcache,
                        rcache,
                        &relocated.directory,
                        global,
                        split_id,
                        new_pair,
                        config,
                        seed,
                    )?;
                    Ok((head, tail, Some(relocated.topology)))
                })
            }),
            Err(error) => Err(error),
        }
    } else {
        registry.metadata_transaction(&[split_change], |_| {
            let (head, tail) = file::split_directory(
                io, pcache, rcache, directory, global, split_id, new_pair, config, seed,
            )?;
            Ok((head, tail, None))
        })
    };
    match result {
        Ok((head, tail, updated_topology)) => {
            commit_lookahead(lookahead);
            let changes = if let Some(block) = replacement {
                AutomaticChanges::Two([
                    MetadataChange::Relocate {
                        from: directory.pair,
                        to: [block, directory.pair[0]],
                    },
                    split_change,
                ])
            } else {
                AutomaticChanges::One([split_change])
            };
            Ok(TrackedMutations {
                value: (head, tail, updated_topology),
                changes,
            })
        }
        Err(error) => {
            lookahead.failed = true;
            registry.poison();
            Err(error)
        }
    }
}
pub(crate) struct RegisteredFilesystemTraversal<'a, 'slots, 'cache> {
    registry: &'a Registry<'slots, 'cache>,
    disk_version: u32,
    reserved: &'a [u32],
    bitmap: &'a mut [u8],
    pairs: &'a mut [TraversalPair],
}

pub(crate) fn registered_traversal<'a, 'slots, 'cache>(
    registry: &'a Registry<'slots, 'cache>,
    scratch: &'a mut RegisteredTraversalScratch<'_>,
    disk_version: u32,
) -> Result<RegisteredFilesystemTraversal<'a, 'slots, 'cache>> {
    let reserved = registry.copy_reservations(scratch.reserved)?;
    Ok(RegisteredFilesystemTraversal {
        registry,
        disk_version,
        reserved,
        bitmap: scratch.bitmap,
        pairs: scratch.pairs,
    })
}

impl<D: BlockDevice> BlockTraversal<D> for RecoveryFilesystemTraversal<'_> {
    fn traverse(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        visit: &mut dyn FnMut(u32) -> Result<()>,
    ) -> Result<()> {
        let mut nodes = PairSlice {
            storage: self.pairs,
            len: 0,
        };
        traverse_filesystem(
            io,
            rcache,
            directory,
            visit,
            self.disk_version,
            self.in_flight.iter().copied(),
            core::iter::empty(),
            self.reserved,
            self.bitmap,
            &mut nodes,
            true,
        )
    }
}

impl<D: BlockDevice> BlockTraversal<D> for RegisteredFilesystemTraversal<'_, '_, '_> {
    fn traverse(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        visit: &mut dyn FnMut(u32) -> Result<()>,
    ) -> Result<()> {
        let mut nodes = PairSlice {
            storage: self.pairs,
            len: 0,
        };
        traverse_filesystem(
            io,
            rcache,
            directory,
            visit,
            self.disk_version,
            self.registry.traversal_chains()?,
            self.registry.directory_pairs(),
            self.reserved,
            self.bitmap,
            &mut nodes,
            false,
        )
    }
}

impl<D: BlockDevice> BlockTraversal<D> for BufferedFilesystemTraversal<'_> {
    fn traverse(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        visit: &mut dyn FnMut(u32) -> Result<()>,
    ) -> Result<()> {
        let mut nodes = PairSlice {
            storage: self.pairs,
            len: 0,
        };
        traverse_filesystem(
            io,
            rcache,
            directory,
            visit,
            self.disk_version,
            self.in_flight.iter().copied(),
            core::iter::empty(),
            self.reserved,
            self.bitmap,
            &mut nodes,
            false,
        )
    }
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl<D: BlockDevice> BlockTraversal<D> for FilesystemTraversal<'_> {
    fn traverse(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        visit: &mut dyn FnMut(u32) -> Result<()>,
    ) -> Result<()> {
        let count = io.device.config().block_count;
        let bitmap_len = count / 8 + usize::from(count % 8 != 0);
        let mut visited = Vec::new();
        visited
            .try_reserve_exact(bitmap_len)
            .map_err(|_| Error::NoMemory)?;
        visited.resize(bitmap_len, 0u8);
        let mut nodes = Vec::new();
        traverse_filesystem(
            io,
            rcache,
            directory,
            visit,
            self.disk_version,
            self.in_flight.iter().copied(),
            core::iter::empty(),
            self.reserved,
            &mut visited,
            &mut nodes,
            false,
        )
    }
}

fn traverse_filesystem<'a, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    visit: &mut dyn FnMut(u32) -> Result<()>,
    disk_version: u32,
    in_flight: impl IntoIterator<Item = InFlightChain<'a>>,
    directory_pairs: impl IntoIterator<Item = [u32; 2]>,
    reserved: &[u32],
    visited: &mut [u8],
    nodes: &mut impl PairStorage,
    allow_overlap: bool,
) -> Result<()> {
    let count = io.device.config().block_count;
    let bitmap_len = count / 8 + usize::from(count % 8 != 0);
    if visited.len() < bitmap_len {
        return Err(Error::NoMemory);
    }
    visited[..bitmap_len].fill(0);
    let mut visit_once = |block: u32| -> Result<()> {
        let block_index = block as usize;
        if block_index >= count {
            return Err(Error::Corrupt);
        }
        let mask = 1u8 << (block_index % 8);
        let byte = &mut visited[block_index / 8];
        if *byte & mask == 0 {
            *byte |= mask;
            visit(block)?;
        }
        Ok(())
    };
    queue_pair(nodes, [0, 1], count, allow_overlap)?;
    queue_pair(nodes, directory.pair, count, allow_overlap)?;
    for pair in directory_pairs {
        queue_pair(nodes, pair, count, allow_overlap)?;
    }
    let mut index = 0;
    while index < nodes.nodes().len() {
        let pair = nodes.nodes()[index].pair;
        visit_once(pair[0])?;
        visit_once(pair[1])?;
        let dir = metadata::fetch(io, rcache, pair, disk_version, &mut 0)?;
        if dir.count > 0x3ff {
            return Err(Error::Corrupt);
        }
        if dir.tail != [LFS_NULL; 2] {
            let tail = queue_pair(nodes, dir.tail, count, allow_overlap)?;
            nodes.set_tail(index, tail);
        } else if dir.split {
            return Err(Error::Corrupt);
        }
        for id in 0..dir.count {
            let query = Query {
                mask: (0x700 << 20) | (0x3ff << 10),
                tag: Tag::new(LFS_TYPE_DIRSTRUCT, id, 0).0,
                offset: 0,
            };
            let found = match metadata::find_tag(io, rcache, &dir, None, query) {
                Ok(found) => found,
                Err(Error::NotFound) => continue,
                Err(error) => return Err(error),
            };
            match Tag(found.tag).type3() {
                LFS_TYPE_INLINESTRUCT => {}
                LFS_TYPE_CTZSTRUCT | LFS_TYPE_DIRSTRUCT => {
                    if found.size != 8 {
                        return Err(Error::Corrupt);
                    }
                    let mut payload = [0; 8];
                    io.read(None, rcache, 8, found.block, found.offset, &mut payload)?;
                    let first = u32::from_le_bytes(payload[..4].try_into().unwrap());
                    let second = u32::from_le_bytes(payload[4..].try_into().unwrap());
                    if Tag(found.tag).type3() == LFS_TYPE_CTZSTRUCT {
                        ctz::traverse(io, None, rcache, first, second, &mut visit_once)?;
                    } else {
                        queue_pair(nodes, [first, second], count, allow_overlap)?;
                    }
                }
                _ => return Err(Error::Unsupported),
            }
        }
        index += 1;
    }
    // A tail loop is corruption, even when directory references legitimately
    // converge on a pair already visited through the global list.
    for start in 0..nodes.nodes().len() {
        let mut cursor = Some(start);
        for _ in 0..nodes.nodes().len() {
            cursor = cursor.and_then(|i| nodes.nodes()[i].tail);
            if cursor.is_none() {
                break;
            }
        }
        if cursor.is_some() {
            return Err(Error::Corrupt);
        }
    }
    for chain in in_flight {
        ctz::traverse(
            io,
            chain.pcache,
            rcache,
            chain.head,
            chain.size,
            &mut visit_once,
        )?;
    }
    for &block in reserved {
        if block as usize >= count {
            return Err(Error::Corrupt);
        }
        visit_once(block)?;
    }
    Ok(())
}

/// Lookahead allocator connected to a caller's live-block traversal.
pub struct LookaheadAllocator<'a, 'bitmap, T> {
    lookahead: &'a mut Lookahead<'bitmap>,
    traversal: T,
}

impl<'a, 'bitmap, T> LookaheadAllocator<'a, 'bitmap, T> {
    /// Connects a traversal to a lookahead, rescanning any unconsumed window.
    ///
    /// A previous traversal may have omitted blocks protected by this one.
    /// Allocations made since the last checkpoint remain excluded even if the
    /// allocator is reconstructed before publication.
    pub fn new(lookahead: &'a mut Lookahead<'bitmap>, traversal: T) -> Self {
        lookahead.invalidate_window();
        Self {
            lookahead,
            traversal,
        }
    }
}

impl<D, T> BlockAllocator<D> for LookaheadAllocator<'_, '_, T>
where
    D: BlockDevice,
    T: BlockTraversal<D>,
{
    fn begin(&mut self) -> Result<()> {
        if self.lookahead.failed {
            Err(Error::Corrupt)
        } else {
            Ok(())
        }
    }

    fn allocate(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
    ) -> Result<u32> {
        if io.device.config().block_count != self.lookahead.block_count as usize {
            self.lookahead.failed = true;
            return Err(Error::InvalidConfig);
        }
        self.lookahead
            .allocate(|visit| self.traversal.traverse(io, rcache, directory, visit))
    }

    fn committed(&mut self) {
        if !self.lookahead.failed {
            self.lookahead.start = ((self.lookahead.start as u64 + self.lookahead.next as u64)
                % self.lookahead.block_count as u64) as u32;
            self.lookahead.drop_window();
        }
    }

    fn retry_bad_block(&mut self, _block: u32) -> bool {
        !self.lookahead.failed
    }

    fn failed(&mut self) {
        self.lookahead.failed = true;
    }
}

pub struct Lookahead<'a> {
    bitmap: &'a mut [u8],
    block_count: u32,
    start: u32,
    size: u32,
    next: u32,
    checkpoint: u32,
    failed: bool,
}

impl<'a> Lookahead<'a> {
    pub fn new(block_count: u32, seed: u32, bitmap: &'a mut [u8]) -> Result<Self> {
        if block_count == 0 || bitmap.is_empty() || bitmap.len() > u32::MAX as usize / 8 {
            return Err(Error::InvalidConfig);
        }
        Ok(Self {
            bitmap,
            block_count,
            start: seed % block_count,
            size: 0,
            next: 0,
            checkpoint: block_count,
            failed: false,
        })
    }

    /// Marks all allocations since the previous checkpoint as committed.
    /// All in-flight blocks must already be discoverable by traversal.
    pub fn checkpoint(&mut self) {
        self.checkpoint = self.block_count;
    }

    /// Discards the window; callers must first abandon in-flight allocations.
    pub fn drop_window(&mut self) {
        self.size = 0;
        self.next = 0;
        self.checkpoint();
        self.failed = false;
    }

    fn invalidate_window(&mut self) {
        self.start = ((self.start as u64 + self.next as u64) % self.block_count as u64) as u32;
        self.size = 0;
        self.next = 0;
    }

    pub(super) fn populate<F>(&mut self, block_count: u32, mut traverse: F) -> Result<()>
    where
        F: FnMut(&mut dyn FnMut(u32) -> Result<()>) -> Result<()>,
    {
        self.validate(block_count)?;
        if self.size < (self.bitmap.len() * 8) as u32 {
            self.scan(&mut traverse)?;
        }
        Ok(())
    }

    pub(super) fn validate(&self, block_count: u32) -> Result<()> {
        if self.block_count != block_count {
            return Err(Error::InvalidConfig);
        }
        if self.failed {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Allocates a block using a traversal of all currently reachable blocks.
    ///
    /// `traverse` must call its visitor for every block that is in use, including
    /// pending orphans where applicable. A traversal error poisons the allocator;
    /// abandon the transaction and explicitly drop the window before reuse.
    pub fn allocate<F>(&mut self, mut traverse: F) -> Result<u32>
    where
        F: FnMut(&mut dyn FnMut(u32) -> Result<()>) -> Result<()>,
    {
        if self.failed {
            return Err(Error::Corrupt);
        }
        loop {
            while self.next < self.size {
                let bit = self.next;
                let free = self.bitmap[(bit / 8) as usize] & (1 << (bit % 8)) == 0;
                if free {
                    let block = ((self.start as u64 + bit as u64) % self.block_count as u64) as u32;
                    loop {
                        self.next += 1;
                        self.checkpoint -= 1;
                        if self.next >= self.size
                            || self.bitmap[(self.next / 8) as usize] & (1 << (self.next % 8)) == 0
                        {
                            return Ok(block);
                        }
                    }
                }
                self.next += 1;
                self.checkpoint -= 1;
            }

            if self.checkpoint == 0 {
                return Err(Error::NoSpace);
            }
            self.scan(&mut traverse)?;
        }
    }

    fn scan<F>(&mut self, traverse: &mut F) -> Result<()>
    where
        F: FnMut(&mut dyn FnMut(u32) -> Result<()>) -> Result<()>,
    {
        self.start = ((self.start as u64 + self.next as u64) % self.block_count as u64) as u32;
        self.next = 0;
        self.size = min((self.bitmap.len() * 8) as u32, self.checkpoint);
        self.bitmap.fill(0);
        let start = self.start;
        let count = self.block_count;
        let size = self.size;
        let bitmap = &mut self.bitmap;
        let result = traverse(&mut |block| {
            if block >= count {
                return Err(Error::Corrupt);
            }
            let off = if block >= start {
                block - start
            } else {
                count - start + block
            };
            if off < size {
                bitmap[(off / 8) as usize] |= 1 << (off % 8);
            }
            Ok(())
        });
        if let Err(error) = result {
            self.drop_window();
            self.failed = true;
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        block_device::MemoryBlockDevice,
        c_port::{
            Geometry,
            commit::{Commit, Source},
            open_files::{Chain, FileSlot, Identity, ReservationSlot},
        },
        format::{
            LFS_TYPE_CREATE, LFS_TYPE_DIR, LFS_TYPE_HARDTAIL, LFS_TYPE_INLINESTRUCT, LFS_TYPE_REG,
            LFS_TYPE_SOFTTAIL,
        },
        types::Config,
    };

    #[test]
    fn relocation_failure_reports_prior_commits_and_uncertainty() {
        let mut slots = [const { FileSlot::empty() }; 0];
        let mut reservations = [const { ReservationSlot::empty() }; 0];
        let mut registry = Registry::new(&mut slots, &mut reservations, 24, 1).unwrap();
        let first = MetadataChange::Relocate {
            from: [2, 3],
            to: [4, 2],
        };
        let second = MetadataChange::Split {
            pair: [4, 2],
            tail: [5, 6],
            at: 1,
        };
        let failure = reporting_relocation(&mut registry, |registry| {
            registry.metadata_transaction(&[first], |_| Ok(()))?;
            registry.metadata_transaction(&[second], |_| Err::<(), _>(Error::Io))
        })
        .unwrap_err();
        assert_eq!(failure.error, Error::Io);
        assert_eq!(failure.committed_changes, [first]);
        assert!(failure.uncertain_topology);
        assert!(registry.is_poisoned());

        let mut slots = [const { FileSlot::empty() }; 0];
        let mut reservations = [const { ReservationSlot::empty() }; 0];
        let mut registry = Registry::new(&mut slots, &mut reservations, 24, 2).unwrap();
        let failure = reporting_relocation(&mut registry, |_| Err::<(), _>(Error::InvalidConfig))
            .unwrap_err();
        assert_eq!(failure.error, Error::InvalidConfig);
        assert!(failure.committed_changes.is_empty());
        assert!(!failure.uncertain_topology);
        assert!(!registry.is_poisoned());
    }

    fn geometry() -> Geometry {
        Geometry {
            read_size: 16,
            prog_size: 16,
            cache_size: 128,
        }
    }

    fn pair_bytes(pair: [u32; 2]) -> [u8; 8] {
        let mut bytes = [0; 8];
        bytes[..4].copy_from_slice(&pair[0].to_le_bytes());
        bytes[4..].copy_from_slice(&pair[1].to_le_bytes());
        bytes
    }

    fn write_metadata(
        io: &mut BlockIo<'_, MemoryBlockDevice>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        block: u32,
        attrs: &[(u16, u16, &[u8])],
    ) {
        let mut commit = Commit::new_block(io, pcache, rcache, block, 0, None).unwrap();
        for &(kind, id, data) in attrs {
            commit
                .attr(
                    io,
                    pcache,
                    rcache,
                    Tag::new(kind, id, data.len() as u16).0,
                    Source::Memory(data),
                )
                .unwrap();
        }
        commit.finish(io, pcache, rcache, 0x0002_0001).unwrap();
    }

    fn traverse(used: &[u32], visit: &mut dyn FnMut(u32) -> Result<()>) -> Result<()> {
        for &block in used {
            visit(block)?;
        }
        Ok(())
    }

    #[test]
    fn rotates_windows_and_stops_before_reusing_allocations() {
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(11, 9, &mut bitmap).unwrap();
        let used = [0, 2, 9];
        for expected in [10, 1, 3, 4, 5, 6, 7, 8] {
            assert_eq!(
                lookahead.allocate(|visit| traverse(&used, visit)),
                Ok(expected)
            );
        }
        assert_eq!(
            lookahead.allocate(|visit| traverse(&used, visit)),
            Err(Error::NoSpace)
        );
        lookahead.checkpoint();
        let now_used = [0, 1, 2, 3, 4, 5, 6, 7, 9, 10];
        assert_eq!(
            lookahead.allocate(|visit| traverse(&now_used, visit)),
            Ok(8)
        );
    }

    #[test]
    fn traversal_failure_discards_partial_bitmap() {
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(8, 0, &mut bitmap).unwrap();
        assert_eq!(
            lookahead.allocate(|visit| {
                visit(0)?;
                Err(Error::Io)
            }),
            Err(Error::Io)
        );
        assert_eq!(
            lookahead.allocate(|visit| traverse(&[1], visit)),
            Err(Error::Corrupt)
        );
        lookahead.drop_window();
        assert_eq!(lookahead.allocate(|visit| traverse(&[1], visit)), Ok(0));
    }

    #[test]
    fn rejects_invalid_traversal_blocks() {
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(8, 0, &mut bitmap).unwrap();
        assert_eq!(lookahead.allocate(|visit| visit(8)), Err(Error::Corrupt));
        lookahead.drop_window();
        assert_eq!(lookahead.allocate(|visit| traverse(&[0], visit)), Ok(1));
    }

    #[test]
    fn committed_allocations_advance_the_next_scan() {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        write_metadata(&mut io, &mut pcache, &mut rcache, 0, &[]);
        let dir = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut bitmap).unwrap();
        let mut allocator =
            LookaheadAllocator::new(&mut lookahead, FilesystemTraversal::new(0x0002_0001));
        assert_eq!(allocator.allocate(&mut io, &mut rcache, &dir), Ok(2));
        <LookaheadAllocator<'_, '_, _> as BlockAllocator<MemoryBlockDevice>>::committed(
            &mut allocator,
        );
        assert_eq!(allocator.allocate(&mut io, &mut rcache, &dir), Ok(3));
    }

    #[test]
    fn replacing_traversal_rescans_without_reusing_pending_allocations() {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        write_metadata(&mut io, &mut pcache, &mut rcache, 0, &[]);
        let dir = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut bitmap).unwrap();
        {
            let mut allocator =
                LookaheadAllocator::new(&mut lookahead, FilesystemTraversal::new(0x0002_0001));
            assert_eq!(allocator.allocate(&mut io, &mut rcache, &dir), Ok(2));
        }
        let traversal = FilesystemTraversal {
            disk_version: 0x0002_0001,
            in_flight: &[],
            reserved: &[3],
        };
        let mut allocator = LookaheadAllocator::new(&mut lookahead, traversal);
        for expected in 4..16 {
            assert_eq!(allocator.allocate(&mut io, &mut rcache, &dir), Ok(expected));
        }
        assert_eq!(
            allocator.allocate(&mut io, &mut rcache, &dir),
            Err(Error::NoSpace)
        );
    }

    #[test]
    fn replacement_traversal_error_poisoning_is_not_masked_by_cached_window() {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        write_metadata(&mut io, &mut pcache, &mut rcache, 0, &[]);
        let dir = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut bitmap).unwrap();
        {
            let mut allocator =
                LookaheadAllocator::new(&mut lookahead, FilesystemTraversal::new(0x0002_0001));
            assert_eq!(allocator.allocate(&mut io, &mut rcache, &dir), Ok(2));
        }
        let failing = |_: &mut BlockIo<'_, MemoryBlockDevice>,
                       _: &mut Cache<'_>,
                       _: &Directory,
                       _: &mut dyn FnMut(u32) -> Result<()>| Err(Error::Io);
        let mut allocator = LookaheadAllocator::new(&mut lookahead, failing);
        assert_eq!(
            allocator.allocate(&mut io, &mut rcache, &dir),
            Err(Error::Io)
        );
        assert_eq!(
            allocator.allocate(&mut io, &mut rcache, &dir),
            Err(Error::Corrupt)
        );
    }

    #[test]
    fn registered_traversal_streams_more_than_64_chains_with_overlays() {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        write_metadata(&mut io, &mut pcache, &mut rcache, 0, &[]);
        let dir = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let mut slots = [const { FileSlot::empty() }; 70];
        let mut reservations = [const { ReservationSlot::empty() }; 16];
        let mut caches = [[0; 128]; 70];
        let mut registry = Registry::new(&mut slots, &mut reservations, 16, 1).unwrap();
        let mut first = None;
        for cache in &mut caches {
            let file = registry
                .register(
                    Identity {
                        pair: [0, 1],
                        id: 0,
                    },
                    Cache::new(cache),
                )
                .unwrap();
            io.prog(
                registry.cache_mut(file).unwrap(),
                &mut rcache,
                false,
                11,
                0,
                &12u32.to_le_bytes(),
            )
            .unwrap();
            registry
                .set_chains(
                    file,
                    Some(Chain { head: 7, size: 1 }),
                    Some(Chain {
                        head: 11,
                        size: 600,
                    }),
                )
                .unwrap();
            if first.is_none() {
                first = Some(file);
            }
        }
        let first = first.unwrap();
        registry.reserve(first, 13).unwrap();
        let mut reserved = [0; 16];
        let mut bitmap = [0; 2];
        let mut pairs = [TraversalPair::default(); 2];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        let mut traversal = registered_traversal(&registry, &mut scratch, 0x0002_0001).unwrap();
        assert_eq!(
            count_live_blocks(&mut traversal, &mut io, &mut rcache, &dir),
            Ok(6)
        );
        let mut window = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut window).unwrap();
        for expected in [2, 3, 4, 5, 6, 8, 9, 10, 14, 15] {
            assert_eq!(
                allocate_registered::<0, _>(
                    &mut io,
                    &mut rcache,
                    &dir,
                    0x0002_0001,
                    &mut lookahead,
                    &mut registry,
                    first,
                    &mut scratch
                ),
                Ok(expected)
            );
        }
    }

    #[test]
    fn registered_allocations_track_both_chains_and_new_reservations() {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut fb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        write_metadata(&mut io, &mut pcache, &mut rcache, 0, &[]);
        let dir = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let mut slots = [FileSlot::empty()];
        let mut reservations = [const { ReservationSlot::empty() }; 16];
        let mut registry = Registry::new(&mut slots, &mut reservations, 16, 1).unwrap();
        let file = registry
            .register(
                Identity {
                    pair: [0, 1],
                    id: 0,
                },
                Cache::new(&mut fb),
            )
            .unwrap();
        io.prog(
            registry.cache_mut(file).unwrap(),
            &mut rcache,
            false,
            11,
            0,
            &12u32.to_le_bytes(),
        )
        .unwrap();
        registry
            .set_chains(
                file,
                Some(Chain { head: 7, size: 1 }),
                Some(Chain {
                    head: 11,
                    size: 600,
                }),
            )
            .unwrap();
        registry.reserve(file, 13).unwrap();
        let mut window = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut window).unwrap();
        let mut reserved = [0; 16];
        let mut bitmap = [0; 2];
        let mut pairs = [TraversalPair::default(); 2];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        for expected in [2, 3] {
            assert_eq!(
                allocate_registered::<2, _>(
                    &mut io,
                    &mut rcache,
                    &dir,
                    0x0002_0001,
                    &mut lookahead,
                    &mut registry,
                    file,
                    &mut scratch,
                ),
                Ok(expected)
            );
        }
        registry.reserve(file, 4).unwrap();
        for expected in [5, 6, 8, 9, 10, 14, 15] {
            assert_eq!(
                allocate_registered::<2, _>(
                    &mut io,
                    &mut rcache,
                    &dir,
                    0x0002_0001,
                    &mut lookahead,
                    &mut registry,
                    file,
                    &mut scratch,
                ),
                Ok(expected)
            );
        }
        assert_eq!(
            allocate_registered::<2, _>(
                &mut io,
                &mut rcache,
                &dir,
                0x0002_0001,
                &mut lookahead,
                &mut registry,
                file,
                &mut scratch,
            ),
            Err(Error::NoSpace)
        );
        assert!(!registry.is_poisoned());
    }

    #[test]
    fn registered_allocation_fails_closed_on_traversal_error() {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut fb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        write_metadata(&mut io, &mut pcache, &mut rcache, 0, &[]);
        let dir = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let mut slots = [FileSlot::empty()];
        let mut reservations = [const { ReservationSlot::empty() }; 2];
        let mut registry = Registry::new(&mut slots, &mut reservations, 16, 1).unwrap();
        let file = registry
            .register(
                Identity {
                    pair: [0, 1],
                    id: 0,
                },
                Cache::new(&mut fb),
            )
            .unwrap();
        io.prog(
            registry.cache_mut(file).unwrap(),
            &mut rcache,
            false,
            11,
            0,
            &99u32.to_le_bytes(),
        )
        .unwrap();
        registry
            .set_chains(
                file,
                None,
                Some(Chain {
                    head: 11,
                    size: 600,
                }),
            )
            .unwrap();
        let mut window = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut window).unwrap();
        let mut reserved = [0; 2];
        let mut bitmap = [0; 2];
        let mut pairs = [TraversalPair::default(); 2];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        assert_eq!(
            allocate_registered::<0, _>(
                &mut io,
                &mut rcache,
                &dir,
                0x0002_0001,
                &mut lookahead,
                &mut registry,
                file,
                &mut scratch,
            ),
            Err(Error::Corrupt)
        );
        assert!(registry.is_poisoned());
        assert_eq!(lookahead.allocate(|_| Ok(())), Err(Error::Corrupt));
    }

    #[test]
    fn registered_allocation_checks_capacity_and_geometry_before_scan() {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut fb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        write_metadata(&mut io, &mut pcache, &mut rcache, 0, &[]);
        let dir = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let mut slots = [FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty()];
        let mut registry = Registry::new(&mut slots, &mut reservations, 16, 1).unwrap();
        let file = registry
            .register(
                Identity {
                    pair: [0, 1],
                    id: 0,
                },
                Cache::new(&mut fb),
            )
            .unwrap();
        let mut window = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut window).unwrap();
        let mut reserved = [0; 1];
        let mut bitmap = [0; 2];
        let mut pairs = [TraversalPair::default(); 2];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        registry.reserve(file, 8).unwrap();
        assert_eq!(
            allocate_registered::<0, _>(
                &mut io,
                &mut rcache,
                &dir,
                0x0002_0001,
                &mut lookahead,
                &mut registry,
                file,
                &mut scratch,
            ),
            Err(Error::NoMemory)
        );
        assert_eq!(lookahead.size, 0);
        assert!(!registry.is_poisoned());
        let mut other_fb = [0; 128];
        let mut other_slots = [FileSlot::empty()];
        let mut other_reservations = [ReservationSlot::empty()];
        let mut other = Registry::new(&mut other_slots, &mut other_reservations, 16, 2).unwrap();
        let other_file = other
            .register(
                Identity {
                    pair: [0, 1],
                    id: 0,
                },
                Cache::new(&mut other_fb),
            )
            .unwrap();
        let mut wrong_window = [0; 1];
        let mut wrong = Lookahead::new(15, 0, &mut wrong_window).unwrap();
        assert_eq!(
            allocate_registered::<0, _>(
                &mut io,
                &mut rcache,
                &dir,
                0x0002_0001,
                &mut wrong,
                &mut other,
                other_file,
                &mut scratch,
            ),
            Err(Error::InvalidConfig)
        );
        assert!(other.is_poisoned());
        assert_eq!(wrong.allocate(|_| Ok(())), Err(Error::Corrupt));
    }

    #[test]
    fn triggered_hard_tail_relocation_allocates_a_live_safe_replacement() {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let tail_pair = pair_bytes([2, 3]);
        write_metadata(
            &mut io,
            &mut pcache,
            &mut rcache,
            0,
            &[(LFS_TYPE_HARDTAIL, 0x3ff, &tail_pair)],
        );
        let tail_commit = Commit::new_block(&mut io, &mut pcache, &mut rcache, 2, 2, None).unwrap();
        tail_commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        let root = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let tail = metadata::fetch(&mut io, &mut rcache, [2, 3], 0x0002_0001, &mut 0).unwrap();
        let config = FileConfig {
            disk_version: 0x0002_0001,
            file_max: i32::MAX as u32,
            name_max: 255,
            inline_max: 64,
            metadata_max: None,
            block_cycles: 1,
        };
        assert_eq!(config.metadata_relocation_due(&tail), Ok(true));
        let disabled = FileConfig {
            block_cycles: -1,
            ..config
        };
        let mut allocation_calls = 0;
        assert_eq!(
            relocate_hard_tail_if_due(
                &mut io,
                &mut pcache,
                &mut rcache,
                &root,
                &tail,
                metadata::GlobalState::default(),
                disabled,
                0,
                || {
                    allocation_calls += 1;
                    Ok(5)
                },
            ),
            Ok(None)
        );
        assert_eq!(allocation_calls, 0);
        let mut file_cache = [0; 128];
        let mut slots = [FileSlot::empty()];
        let mut reservations = [const { ReservationSlot::empty() }; 4];
        let mut registry = Registry::new(&mut slots, &mut reservations, 16, 1).unwrap();
        let file = registry
            .register(
                Identity {
                    pair: tail.pair,
                    id: 0,
                },
                Cache::new(&mut file_cache),
            )
            .unwrap();
        let mut window = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut window).unwrap();
        let mut reserved = [0; 4];
        let mut bitmap = [0; 2];
        let mut pairs = [TraversalPair::default(); 2];
        let allocator = RegisteredBlockAllocator::<2>::new(
            &mut lookahead,
            &mut registry,
            file,
            config.disk_version,
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )
        .unwrap();
        let (new_root, new_tail) = relocate_hard_tail_if_due(
            &mut io,
            &mut pcache,
            &mut rcache,
            &root,
            &tail,
            metadata::GlobalState::default(),
            config,
            0,
            allocator,
        )
        .unwrap()
        .unwrap();
        assert_eq!(new_root.tail, new_tail.pair);
        assert!(new_tail.pair.contains(&2));
        assert!(new_tail.pair.contains(&4));
        assert_eq!(new_tail.revision, 3);
        assert_eq!(registry.available_reservations(), Ok(3));
    }
    #[test]
    fn triggered_compaction_relocates_and_fixes_registered_identity() {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let tail_pair = pair_bytes([2, 3]);
        write_metadata(
            &mut io,
            &mut pcache,
            &mut rcache,
            0,
            &[(LFS_TYPE_HARDTAIL, 0x3ff, &tail_pair)],
        );
        Commit::new_block(&mut io, &mut pcache, &mut rcache, 2, 2, None)
            .unwrap()
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        let root = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let tail = metadata::fetch(&mut io, &mut rcache, [2, 3], 0x0002_0001, &mut 0).unwrap();
        let config = FileConfig {
            disk_version: 0x0002_0001,
            file_max: i32::MAX as u32,
            name_max: 255,
            inline_max: 64,
            metadata_max: None,
            block_cycles: 1,
        };
        let mut file_cache = [0; 128];
        let mut slots = [FileSlot::empty()];
        let mut reservations = [const { ReservationSlot::empty() }; 4];
        let mut registry = Registry::new(&mut slots, &mut reservations, 16, 2).unwrap();
        let file = registry
            .register(
                Identity {
                    pair: tail.pair,
                    id: 0,
                },
                Cache::new(&mut file_cache),
            )
            .unwrap();
        let mut window = [0; 2];
        let mut lookahead = Lookahead::new(16, 0, &mut window).unwrap();
        let mut reserved = [0; 4];
        let mut bitmap = [0; 2];
        let mut pairs = [TraversalPair::default(); 2];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        let (compacted, topology) = compact_directory_with_relocation::<2, _>(
            &mut io,
            &mut pcache,
            &mut rcache,
            &tail,
            RelocationTopology::HardTail { predecessor: &root },
            metadata::GlobalState::default(),
            config,
            0,
            &mut lookahead,
            &mut registry,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(config.metadata_relocation_due(&compacted), Ok(false));
        assert!(compacted.pair.contains(&4));
        let UpdatedRelocationTopology::HardTail { predecessor } = topology.unwrap().value else {
            panic!("expected hard-tail fixup");
        };
        let mut predecessor_pair = predecessor.tail;
        predecessor_pair.sort_unstable();
        let mut compacted_pair = compacted.pair;
        compacted_pair.sort_unstable();
        assert_eq!(predecessor_pair, compacted_pair);
        let mut registered_pair = registry.identity(file).unwrap().unwrap().pair;
        registered_pair.sort_unstable();
        assert_eq!(registered_pair, compacted_pair);
        assert_eq!(registry.available_reservations(), Ok(4));
    }
    #[test]
    fn triggered_split_relocates_before_splitting_and_fixes_file_ids() {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 24,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let tail_pair = pair_bytes([2, 3]);
        write_metadata(
            &mut io,
            &mut pcache,
            &mut rcache,
            0,
            &[(LFS_TYPE_HARDTAIL, 0x3ff, &tail_pair)],
        );
        let mut commit = Commit::new_block(&mut io, &mut pcache, &mut rcache, 2, 2, None).unwrap();
        for (id, name) in [(0, b"a".as_slice()), (1, b"b".as_slice())] {
            commit
                .attr(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    Tag::new(LFS_TYPE_CREATE, id, 0).0,
                    Source::Memory(&[]),
                )
                .unwrap();
            commit
                .attr(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    Tag::new(LFS_TYPE_REG, id, name.len() as u16).0,
                    Source::Memory(name),
                )
                .unwrap();
            commit
                .attr(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    Tag::new(LFS_TYPE_INLINESTRUCT, id, 1).0,
                    Source::Memory(b"x"),
                )
                .unwrap();
        }
        commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        let root = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let directory = metadata::fetch(&mut io, &mut rcache, [2, 3], 0x0002_0001, &mut 0).unwrap();
        assert_eq!(directory.count, 2);
        let config = FileConfig {
            disk_version: 0x0002_0001,
            file_max: i32::MAX as u32,
            name_max: 255,
            inline_max: 64,
            metadata_max: None,
            block_cycles: 1,
        };
        let mut file_cache_0 = [0; 128];
        let mut file_cache_1 = [0; 128];
        let mut slots = [const { FileSlot::empty() }; 2];
        let mut reservations = [const { ReservationSlot::empty() }; 4];
        let mut registry = Registry::new(&mut slots, &mut reservations, 24, 3).unwrap();
        let file_0 = registry
            .register(
                Identity {
                    pair: directory.pair,
                    id: 0,
                },
                Cache::new(&mut file_cache_0),
            )
            .unwrap();
        let file_1 = registry
            .register(
                Identity {
                    pair: directory.pair,
                    id: 1,
                },
                Cache::new(&mut file_cache_1),
            )
            .unwrap();
        let mut window = [0; 3];
        let mut lookahead = Lookahead::new(24, 0, &mut window).unwrap();
        let mut reserved = [0; 4];
        let mut bitmap = [0; 3];
        let mut pairs = [TraversalPair::default(); 4];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        let tracked = split_directory_with_relocation::<4, _>(
            &mut io,
            &mut pcache,
            &mut rcache,
            &directory,
            RelocationTopology::HardTail { predecessor: &root },
            metadata::GlobalState::default(),
            1,
            config,
            0,
            &mut lookahead,
            &mut registry,
            &mut scratch,
        )
        .unwrap();
        let (head, tail, topology) = tracked.value;
        match tracked.changes {
            AutomaticChanges::Two(
                [
                    MetadataChange::Relocate { from, to },
                    MetadataChange::Split {
                        pair,
                        tail: split_tail,
                        at,
                    },
                ],
            ) => {
                assert_eq!(from, directory.pair);
                assert_eq!(pair, to);
                assert_eq!(split_tail, head.tail);
                assert_eq!(at, 1);
            }
            _ => panic!("expected ordered relocation and split fixups"),
        }
        assert_eq!(head.count, 1);
        assert_eq!(tail.count, 1);
        assert_eq!(head.tail, tail.pair);
        let UpdatedRelocationTopology::HardTail { predecessor } = topology.unwrap() else {
            panic!("expected hard-tail fixup");
        };
        let same_pair =
            |left: [u32; 2], right: [u32; 2]| left == right || left == [right[1], right[0]];
        assert!(same_pair(predecessor.tail, head.pair));
        let identity_0 = registry.identity(file_0).unwrap().unwrap();
        let identity_1 = registry.identity(file_1).unwrap().unwrap();
        assert_eq!(identity_0.id, 0);
        assert!(same_pair(identity_0.pair, head.pair));
        assert_eq!(identity_1.id, 0);
        assert!(same_pair(identity_1.pair, tail.pair));
        assert_eq!(registry.available_reservations(), Ok(4));
    }
    #[test]
    fn failed_split_reports_completed_relocation() {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 24,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let tail_pair = pair_bytes([2, 3]);
        write_metadata(
            &mut io,
            &mut pcache,
            &mut rcache,
            0,
            &[(LFS_TYPE_HARDTAIL, 0x3ff, &tail_pair)],
        );
        let mut commit = Commit::new_block(&mut io, &mut pcache, &mut rcache, 2, 2, None).unwrap();
        for (id, name) in [(0, b"a".as_slice()), (1, b"b".as_slice())] {
            commit
                .attr(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    Tag::new(LFS_TYPE_CREATE, id, 0).0,
                    Source::Memory(&[]),
                )
                .unwrap();
            commit
                .attr(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    Tag::new(LFS_TYPE_REG, id, name.len() as u16).0,
                    Source::Memory(name),
                )
                .unwrap();
            commit
                .attr(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    Tag::new(LFS_TYPE_INLINESTRUCT, id, 1).0,
                    Source::Memory(b"x"),
                )
                .unwrap();
        }
        commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        let root = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let directory = metadata::fetch(&mut io, &mut rcache, [2, 3], 0x0002_0001, &mut 0).unwrap();
        assert_eq!(directory.count, 2);
        drop(io);
        struct FailAfterReference {
            device: MemoryBlockDevice,
            armed: bool,
        }
        impl BlockDevice for FailAfterReference {
            fn config(&self) -> Config {
                self.device.config()
            }
            fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
                self.device.read(block, off, out)
            }
            fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()> {
                self.device.prog(block, off, data)?;
                if block < 2 {
                    self.armed = true;
                }
                Ok(())
            }
            fn erase(&mut self, block: u32) -> Result<()> {
                if self.armed {
                    return Err(Error::Io);
                }
                self.device.erase(block)
            }
            fn sync(&mut self) -> Result<()> {
                self.device.sync()
            }
        }
        let mut device = FailAfterReference {
            device,
            armed: false,
        };
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let config = FileConfig {
            disk_version: 0x0002_0001,
            file_max: i32::MAX as u32,
            name_max: 255,
            inline_max: 64,
            metadata_max: None,
            block_cycles: 1,
        };
        let mut file_cache_0 = [0; 128];
        let mut file_cache_1 = [0; 128];
        let mut slots = [const { FileSlot::empty() }; 2];
        let mut reservations = [const { ReservationSlot::empty() }; 4];
        let mut registry = Registry::new(&mut slots, &mut reservations, 24, 3).unwrap();
        let file_0 = registry
            .register(
                Identity {
                    pair: directory.pair,
                    id: 0,
                },
                Cache::new(&mut file_cache_0),
            )
            .unwrap();
        let file_1 = registry
            .register(
                Identity {
                    pair: directory.pair,
                    id: 1,
                },
                Cache::new(&mut file_cache_1),
            )
            .unwrap();
        let mut window = [0; 3];
        let mut lookahead = Lookahead::new(24, 0, &mut window).unwrap();
        let mut reserved = [0; 4];
        let mut bitmap = [0; 3];
        let mut pairs = [TraversalPair::default(); 4];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        let failure = match split_directory_with_relocation_reported::<4, _>(
            &mut io,
            &mut pcache,
            &mut rcache,
            &directory,
            RelocationTopology::HardTail { predecessor: &root },
            metadata::GlobalState::default(),
            1,
            config,
            0,
            &mut lookahead,
            &mut registry,
            &mut scratch,
        ) {
            Ok(_) => panic!("split unexpectedly succeeded"),
            Err(failure) => failure,
        };
        assert_eq!(failure.error, Error::Io);
        assert!(failure.uncertain_topology);
        assert_eq!(failure.committed_changes.len(), 1);
        let MetadataChange::Relocate { from, to } = failure.committed_changes[0] else {
            panic!("missing completed relocation");
        };
        assert_eq!(from, directory.pair);
        let root =
            metadata::fetch(&mut io, &mut rcache, [0, 1], config.disk_version, &mut 0).unwrap();
        assert!(root.tail == to || root.tail == [to[1], to[0]]);
        assert!(registry.is_poisoned());
        let identities: Vec<_> = registry.recovery_identities().collect();
        assert!(identities.iter().all(|identity| identity.pair == to));
        assert_eq!(identities.len(), 2);
        let _ = (file_0, file_1);
    }

    #[test]
    fn registered_allocator_adapter_confirms_only_reserved_retry_blocks() {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut fb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        write_metadata(&mut io, &mut pcache, &mut rcache, 0, &[]);
        let dir = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let mut slots = [FileSlot::empty()];
        let mut reservations = [const { ReservationSlot::empty() }; 4];
        let mut registry = Registry::new(&mut slots, &mut reservations, 16, 1).unwrap();
        let file = registry
            .register(
                Identity {
                    pair: [0, 1],
                    id: 0,
                },
                Cache::new(&mut fb),
            )
            .unwrap();
        let mut window = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut window).unwrap();
        let mut reserved = [0; 4];
        let mut bitmap = [0; 2];
        let mut pairs = [TraversalPair::default(); 2];
        let mut allocator = RegisteredBlockAllocator::<2>::new(
            &mut lookahead,
            &mut registry,
            file,
            0x0002_0001,
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )
        .unwrap();
        BlockAllocator::<MemoryBlockDevice>::begin(&mut allocator).unwrap();
        let first = allocator.allocate(&mut io, &mut rcache, &dir).unwrap();
        let second = allocator.allocate(&mut io, &mut rcache, &dir).unwrap();
        assert_eq!((first, second), (2, 3));
        assert!(BlockAllocator::<MemoryBlockDevice>::retry_bad_block(
            &mut allocator,
            first
        ));
        assert!(BlockAllocator::<MemoryBlockDevice>::retry_bad_block(
            &mut allocator,
            second
        ));
        assert!(!BlockAllocator::<MemoryBlockDevice>::retry_bad_block(
            &mut allocator,
            4
        ));
        BlockAllocator::<MemoryBlockDevice>::committed(&mut allocator);
        drop(allocator);
        assert_eq!(registry.available_reservations(), Ok(2));
    }
    #[test]
    fn registered_bad_block_stays_reserved_during_retry() {
        struct BadErase(MemoryBlockDevice);
        impl BlockDevice for BadErase {
            fn config(&self) -> Config {
                self.0.config()
            }
            fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
                self.0.read(block, off, out)
            }
            fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()> {
                self.0.prog(block, off, data)
            }
            fn erase(&mut self, block: u32) -> Result<()> {
                if block == 2 {
                    Err(Error::Corrupt)
                } else {
                    self.0.erase(block)
                }
            }
        }
        let mut device = BadErase(
            MemoryBlockDevice::new_erased(Config {
                block_size: 512,
                block_count: 16,
            })
            .unwrap(),
        );
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut fb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let commit = Commit::new_block(&mut io, &mut pcache, &mut rcache, 0, 0, None).unwrap();
        commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        let dir = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let mut slots = [FileSlot::empty()];
        let mut reservations = [const { ReservationSlot::empty() }; 14];
        let mut registry = Registry::new(&mut slots, &mut reservations, 16, 1).unwrap();
        let file = registry
            .register(
                Identity {
                    pair: [0, 1],
                    id: 0,
                },
                Cache::new(&mut fb),
            )
            .unwrap();
        let mut window = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut window).unwrap();
        let mut reserved = [0; 14];
        let mut bitmap = [0; 2];
        let mut pairs = [TraversalPair::default(); 2];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        let bad = allocate_registered::<0, _>(
            &mut io,
            &mut rcache,
            &dir,
            0x0002_0001,
            &mut lookahead,
            &mut registry,
            file,
            &mut scratch,
        )
        .unwrap();
        assert_eq!(bad, 2);
        assert_eq!(io.erase(bad), Err(Error::Corrupt));
        for expected in 3..16 {
            let block = allocate_registered::<0, _>(
                &mut io,
                &mut rcache,
                &dir,
                0x0002_0001,
                &mut lookahead,
                &mut registry,
                file,
                &mut scratch,
            )
            .unwrap();
            assert_eq!(block, expected);
        }
        assert_eq!(registry.available_reservations(), Ok(0));
        assert!(!registry.is_poisoned());
    }

    #[test]
    fn mismatched_geometry_poisons_allocator() {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        write_metadata(&mut io, &mut pcache, &mut rcache, 0, &[]);
        let dir = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(15, 0, &mut bitmap).unwrap();
        let mut allocator =
            LookaheadAllocator::new(&mut lookahead, FilesystemTraversal::new(0x0002_0001));
        assert_eq!(
            allocator.allocate(&mut io, &mut rcache, &dir),
            Err(Error::InvalidConfig)
        );
        assert_eq!(
            <LookaheadAllocator<'_, '_, _> as BlockAllocator<MemoryBlockDevice>>::begin(
                &mut allocator,
            ),
            Err(Error::Corrupt)
        );
    }

    #[test]
    fn walks_split_tail_orphan_children_and_inflight_chains() {
        let cfg = Config {
            block_size: 512,
            block_count: 16,
        };
        let mut device = MemoryBlockDevice::new_erased(cfg).unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();

        write_metadata(
            &mut io,
            &mut pcache,
            &mut rcache,
            0,
            &[
                (LFS_TYPE_DIR, 0, b"child"),
                (LFS_TYPE_DIRSTRUCT, 0, &pair_bytes([4, 5])),
                (LFS_TYPE_HARDTAIL, 0x3ff, &pair_bytes([2, 3])),
            ],
        );
        write_metadata(
            &mut io,
            &mut pcache,
            &mut rcache,
            2,
            &[
                (LFS_TYPE_REG, 0, b"split-file"),
                (LFS_TYPE_CTZSTRUCT, 0, &pair_bytes([10, 4])),
            ],
        );
        write_metadata(
            &mut io,
            &mut pcache,
            &mut rcache,
            4,
            &[
                (LFS_TYPE_DIR, 0, b"orphan-child"),
                (LFS_TYPE_DIRSTRUCT, 0, &pair_bytes([6, 7])),
                (LFS_TYPE_REG, 1, b"file"),
                (LFS_TYPE_CTZSTRUCT, 1, &pair_bytes([9, 600])),
            ],
        );
        write_metadata(&mut io, &mut pcache, &mut rcache, 6, &[]);
        io.prog(&mut pcache, &mut rcache, false, 9, 0, &8u32.to_le_bytes())
            .unwrap();
        io.sync(&mut pcache, &mut rcache, false).unwrap();
        // The pointer exists only in the dirty program cache.
        io.prog(&mut pcache, &mut rcache, false, 11, 0, &12u32.to_le_bytes())
            .unwrap();
        let dir = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let chains = [
            InFlightChain {
                head: 11,
                size: 600,
                pcache: Some(&pcache),
            },
            InFlightChain {
                head: 9,
                size: 600,
                pcache: None,
            },
        ];
        let mut traversal = FilesystemTraversal {
            disk_version: 0x0002_0001,
            in_flight: &chains,
            reserved: &[13, 9, 13],
        };
        let mut blocks = Vec::new();
        traversal
            .traverse(&mut io, &mut rcache, &dir, &mut |block| {
                blocks.push(block);
                Ok(())
            })
            .unwrap();
        blocks.sort_unstable();
        assert_eq!(blocks, (0..14).collect::<Vec<_>>());
        assert_eq!(
            count_live_blocks(&mut traversal, &mut io, &mut rcache, &dir),
            Ok(14)
        );

        let mut scratch_bitmap = [0xff; 2];
        let mut pairs = [TraversalPair::default(); 4];
        let mut buffered = BufferedFilesystemTraversal {
            disk_version: 0x0002_0001,
            in_flight: &chains,
            reserved: &[13, 9, 13],
            bitmap: &mut scratch_bitmap,
            pairs: &mut pairs,
        };
        let mut buffered_blocks = Vec::new();
        buffered
            .traverse(&mut io, &mut rcache, &dir, &mut |block| {
                buffered_blocks.push(block);
                Ok(())
            })
            .unwrap();
        buffered_blocks.sort_unstable();
        assert_eq!(buffered_blocks, blocks);
        assert_eq!(
            count_live_blocks(&mut buffered, &mut io, &mut rcache, &dir),
            Ok(14)
        );

        let mut short_bitmap = [0; 1];
        let mut short_pairs = [TraversalPair::default(); 1];
        let mut short = BufferedFilesystemTraversal {
            disk_version: 0x0002_0001,
            in_flight: &[],
            reserved: &[],
            bitmap: &mut short_bitmap,
            pairs: &mut short_pairs,
        };
        assert_eq!(
            short.traverse(&mut io, &mut rcache, &dir, &mut |_| Ok(())),
            Err(Error::NoMemory)
        );
        short.bitmap = &mut scratch_bitmap;
        assert_eq!(
            short.traverse(&mut io, &mut rcache, &dir, &mut |_| Ok(())),
            Err(Error::NoMemory)
        );

        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut bitmap).unwrap();
        let mut allocator = LookaheadAllocator::new(&mut lookahead, traversal);
        assert_eq!(allocator.allocate(&mut io, &mut rcache, &dir), Ok(14));
        assert_eq!(allocator.allocate(&mut io, &mut rcache, &dir), Ok(15));
        assert_eq!(
            allocator.allocate(&mut io, &mut rcache, &dir),
            Err(Error::NoSpace)
        );
    }

    #[test]
    fn rejects_tail_cycles_and_overlapping_pairs() {
        for target in [[0, 1], [1, 4]] {
            let mut device = MemoryBlockDevice::new_erased(Config {
                block_size: 512,
                block_count: 8,
            })
            .unwrap();
            let mut rb = [0; 128];
            let mut pb = [0; 128];
            let mut rcache = Cache::new(&mut rb);
            let mut pcache = Cache::new(&mut pb);
            let mut io = BlockIo::new(&mut device, geometry()).unwrap();
            write_metadata(
                &mut io,
                &mut pcache,
                &mut rcache,
                0,
                &[(LFS_TYPE_SOFTTAIL, 0x3ff, &pair_bytes([2, 3]))],
            );
            write_metadata(
                &mut io,
                &mut pcache,
                &mut rcache,
                2,
                &[(LFS_TYPE_SOFTTAIL, 0x3ff, &pair_bytes(target))],
            );
            let dir = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
            assert_eq!(
                FilesystemTraversal::new(0x0002_0001).traverse(
                    &mut io,
                    &mut rcache,
                    &dir,
                    &mut |_| Ok(())
                ),
                Err(Error::Corrupt)
            );
            let mut bitmap = [0; 1];
            let mut pairs = [TraversalPair::default(); 4];
            let mut buffered = BufferedFilesystemTraversal {
                disk_version: 0x0002_0001,
                in_flight: &[],
                reserved: &[],
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            };
            assert_eq!(
                buffered.traverse(&mut io, &mut rcache, &dir, &mut |_| Ok(())),
                Err(Error::Corrupt)
            );
        }
    }

    #[test]
    fn protects_supplied_directory_even_when_not_in_global_list() {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 8,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        write_metadata(&mut io, &mut pcache, &mut rcache, 0, &[]);
        write_metadata(
            &mut io,
            &mut pcache,
            &mut rcache,
            2,
            &[
                (LFS_TYPE_REG, 0, b"open"),
                (LFS_TYPE_CTZSTRUCT, 0, &pair_bytes([4, 1])),
            ],
        );
        let dir = metadata::fetch(&mut io, &mut rcache, [2, 3], 0x0002_0001, &mut 0).unwrap();
        let mut blocks = Vec::new();
        FilesystemTraversal::new(0x0002_0001)
            .traverse(&mut io, &mut rcache, &dir, &mut |block| {
                blocks.push(block);
                Ok(())
            })
            .unwrap();
        blocks.sort_unstable();
        assert_eq!(blocks, [0, 1, 2, 3, 4]);
    }

    #[test]
    fn counts_exactly_the_live_blocks_reported_by_traversal() {
        let config = Config {
            block_size: 512,
            block_count: 8,
        };
        let mut device = MemoryBlockDevice::new_erased(config).unwrap();
        let mut cache_bytes = [0; 16];
        let mut cache = Cache::new(&mut cache_bytes);
        let mut io = BlockIo::new(
            &mut device,
            Geometry {
                read_size: 16,
                prog_size: 16,
                cache_size: 16,
            },
        )
        .unwrap();
        let directory = Directory {
            pair: [0, 1],
            revision: 0,
            offset: 0,
            etag: 0,
            count: 0,
            erased: false,
            split: false,
            tail: [u32::MAX; 2],
        };
        let used = [0, 1, 4, 7];
        let mut traversal = |_: &mut BlockIo<'_, MemoryBlockDevice>,
                             _: &mut Cache<'_>,
                             _: &Directory,
                             visit: &mut dyn FnMut(u32) -> Result<()>| {
            for &block in &used {
                visit(block)?;
            }
            Ok(())
        };
        assert_eq!(
            count_live_blocks(&mut traversal, &mut io, &mut cache, &directory),
            Ok(4)
        );
        let mut invalid =
            |_: &mut BlockIo<'_, MemoryBlockDevice>,
             _: &mut Cache<'_>,
             _: &Directory,
             visit: &mut dyn FnMut(u32) -> Result<()>| visit(8);
        assert_eq!(
            count_live_blocks(&mut invalid, &mut io, &mut cache, &directory),
            Err(Error::Corrupt)
        );
    }
}
