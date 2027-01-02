// Derived from littlefs lfs.c's filesystem administration operations.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// See LICENSE-littlefs for the full license.

//! Bounded filesystem administration. Except for registry-backed size
//! accounting, operations require no open handles or uncommitted allocations.
//! Callers must serialize device access.

use super::{
    BlockIo, Cache,
    allocator::{BlockTraversal, Lookahead},
    commit::{Commit, Source},
    ctz,
    file::{self, RecoveryCompaction},
    lifecycle::{self, Options},
    metadata::{self, GlobalState, Query},
    open_files::Registry,
    recovery,
};
use crate::{
    BlockDevice,
    format::{
        LFS_NULL, LFS_TYPE_CTZSTRUCT, LFS_TYPE_DIRSTRUCT, LFS_TYPE_INLINESTRUCT,
        LFS_TYPE_MOVESTATE, Tag,
    },
    types::{Error, Result},
};

fn compact_clean_directory<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    dir: &metadata::Directory,
    config: file::FileConfig,
    seed: u32,
) -> Result<metadata::Directory> {
    let tag = Tag::new(LFS_TYPE_MOVESTATE, 0x3ff, 0);
    match metadata::find_tag(
        io,
        rcache,
        dir,
        None,
        Query {
            mask: tag.lookup_mask().0,
            tag: tag.0,
            offset: 0,
        },
    ) {
        Err(Error::NotFound) => {
            file::compact_directory(io, pcache, rcache, dir, None, config, seed)
        }
        Err(error) => Err(error),
        Ok(_) if (0x0002_0000..=0x0002_0001).contains(&config.disk_version) => {
            let mut share = GlobalState::default();
            metadata::xor_global_state(io, rcache, dir, &mut share)?;
            file::compact_directory_inner(
                io,
                pcache,
                rcache,
                dir,
                None,
                config,
                seed,
                Some(RecoveryCompaction {
                    delete_id: None,
                    share,
                    superblock: None,
                }),
            )
        }
        Ok(_) => Err(Error::Unsupported),
    }
}

fn count<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    version: u32,
    block_count: u32,
    global: GlobalState,
) -> Result<u32> {
    let mut pair = [0, 1];
    let mut tortoise = [LFS_NULL; 2];
    let mut period = 1usize;
    let mut steps = 1usize;
    let mut size = 0u32;
    while pair != [LFS_NULL; 2] {
        if pair[0] == pair[1] || pair.iter().any(|&b| b >= block_count) {
            return Err(Error::Corrupt);
        }
        if pair == tortoise || pair == [tortoise[1], tortoise[0]] {
            return Err(Error::Corrupt);
        }
        if steps == period {
            tortoise = pair;
            steps = 0;
            period = period.saturating_mul(2);
        }
        steps += 1;
        size = size.checked_add(2).ok_or(Error::NoSpace)?;
        let dir = metadata::fetch(io, cache, pair, version, &mut 0)?;
        for id in 0..dir.count {
            let found = match metadata::find_tag(
                io,
                cache,
                &dir,
                Some(global),
                Query {
                    mask: (0x700 << 20) | (0x3ff << 10),
                    tag: Tag::new(LFS_TYPE_DIRSTRUCT, id, 0).0,
                    offset: 0,
                },
            ) {
                Ok(found) => found,
                Err(Error::NotFound) => continue,
                Err(error) => return Err(error),
            };
            if Tag(found.tag).type3() == LFS_TYPE_CTZSTRUCT {
                if found.size != 8 {
                    return Err(Error::Corrupt);
                }
                let mut payload = [0; 8];
                io.read(None, cache, 8, found.block, found.offset, &mut payload)?;
                let head = u32::from_le_bytes(payload[..4].try_into().unwrap());
                let length = u32::from_le_bytes(payload[4..].try_into().unwrap());
                ctz::traverse(io, None, cache, head, length, &mut |block| {
                    if block >= block_count {
                        return Err(Error::Corrupt);
                    }
                    size = size.checked_add(1).ok_or(Error::NoSpace)?;
                    Ok(())
                })?;
            }
        }
        pair = dir.tail;
    }
    Ok(size)
}

/// Count metadata and CTZ blocks as `lfs_fs_size` does, including repeated
/// references, but excluding directory references not on the tail list.
/// Pending moves are reflected in the same way as C's directory lookup.
/// There must be no externally held dirty or writing file chains.
pub fn size<D: BlockDevice>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
) -> Result<u32> {
    let mounted = lifecycle::mount(device, options, read, prog)?;
    let global = mounted.global_state;
    let blocks = mounted.superblock.block_count;
    let version = mounted.superblock.version;
    let mut device = mounted.unmount_bounded();
    count(
        &mut BlockIo::new(&mut device, options.geometry)?,
        &mut Cache::new(read),
        version,
        blocks,
        global,
    )
}

/// Count committed blocks and the registry's dirty and writing CTZ chains.
/// Like C, repeated references are counted repeatedly and reservations alone
/// are not counted. The registry must describe all open files on this mount;
/// serialize access and do not mutate the device outside it. `N` is retained
/// for API compatibility; `reserved` must hold all registry reservations.
pub fn size_with_open_files<D: BlockDevice, const N: usize>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
    registry: &Registry<'_, '_>,
    reserved: &mut [u32],
) -> Result<u32> {
    let mounted = lifecycle::mount(device, options, read, prog)?;
    let global = mounted.global_state;
    let blocks = mounted.superblock.block_count;
    let version = mounted.superblock.version;
    if registry.block_count() != blocks {
        return Err(Error::InvalidConfig);
    }
    let mut device = mounted.unmount_bounded();
    registry.copy_reservations(reserved)?;
    let mut io = BlockIo::new(&mut device, options.geometry)?;
    let mut cache = Cache::new(read);
    let mut total = count(&mut io, &mut cache, version, blocks, global)?;
    for chain in registry.traversal_chains()? {
        ctz::traverse(
            &mut io,
            chain.pcache,
            &mut cache,
            chain.head,
            chain.size,
            |_| {
                total = total.checked_add(1).ok_or(Error::NoSpace)?;
                Ok(())
            },
        )?;
    }
    Ok(total)
}

/// Repair a supported pending move or orphan, upgrading the superblock first
/// if needed. Moves are repaired before orphans. Relocation remains unsupported.
/// On any error, remount before retrying; earlier steps may have committed.
pub fn mkconsistent<D: BlockDevice>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
) -> Result<()> {
    let mounted = lifecycle::mount(device, options, read, prog)?;
    if mounted.needs_superblock_upgrade {
        let global = mounted.global_state;
        if global != GlobalState::default()
            && !recovery::is_supported_move(global)
            && !recovery::is_orphan_only(global)
        {
            return Err(Error::Unsupported);
        }
        mounted.unmount();
        recovery::upgrade_superblock(device, options, read, prog)?;
        return mkconsistent(device, options, read, prog);
    }
    let global = mounted.global_state;
    mounted.unmount();
    if global != GlobalState::default() {
        if global.has_move() {
            recovery::recover_move(device, options, read, prog)?;
            let after = lifecycle::mount(device, options, read, prog)?.global_state;
            if after.has_move() {
                return Err(Error::Corrupt);
            }
            if after != GlobalState::default() {
                recovery::recover_orphans(device, options, read, prog)?;
            }
        } else {
            recovery::recover_orphans(device, options, read, prog)?;
        }
        lifecycle::mount(device, options, read, prog)?
            .global_state
            .require_no_pending_state()?;
    }
    Ok(())
}

/// Repair supported pending moves and orphans, compact eligible metadata in the same pair,
/// and populate the lookahead window. Compaction requires supported v2.9
/// metadata without extension tags and a consistent, non-overlapping tail list.
/// On v2.0 and v2.1, compaction preserves local MOVESTATE shares on a clean filesystem.
/// Relocation and bad-block retries are unsupported.
///
/// `block_cycles` is the mounted wear-leveling interval; negative disables it
/// and zero is invalid. Pairs whose next compaction would relocate them (or
/// expand the root) are left for a mounted write, which can do so.
/// The traversal must reserve every live and externally held block, and the
/// lookahead must not contain allocations from an uncommitted transaction.
/// On error after a write, discard caches and remount before further operations.
pub fn gc<D: BlockDevice, T: BlockTraversal<D>>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
    compact_thresh: u32,
    block_cycles: i32,
    lookahead: &mut Lookahead<'_>,
    traversal: &mut T,
) -> Result<()> {
    let block_size = device.config().block_size;
    if block_cycles == 0 {
        return Err(Error::InvalidConfig);
    }
    if compact_thresh != 0
        && compact_thresh != super::config::DISABLED
        && ((compact_thresh as usize) < block_size / 2 || compact_thresh as usize > block_size)
    {
        return Err(Error::InvalidConfig);
    }
    let mounted = lifecycle::mount(device, options, read, prog)?;
    lookahead.validate(mounted.superblock.block_count)?;
    mounted.unmount();
    mkconsistent(device, options, read, prog)?;
    let mounted = lifecycle::mount(device, options, read, prog)?;
    mounted.global_state.require_no_pending_state()?;
    let root = mounted.root;
    let block_count = mounted.superblock.block_count;
    let version = mounted.superblock.version;
    let limits = mounted.limits;
    let seed = mounted.seed;
    let device = mounted.unmount();
    let mut io = BlockIo::new(device, options.geometry)?;
    let mut cache = Cache::new(read);
    let mut pcache = Cache::new(prog);
    if (compact_thresh as usize) < block_size - options.geometry.prog_size {
        let threshold = if compact_thresh == 0 {
            block_size - block_size / 8
        } else {
            compact_thresh as usize
        };
        let config = file::FileConfig {
            disk_version: version,
            file_max: limits.file_max,
            name_max: limits.name_max,
            inline_max: 0,
            metadata_max: None,
            block_cycles,
        };
        let mut pair = [0, 1];
        while pair != [LFS_NULL; 2] {
            let dir = metadata::fetch(&mut io, &mut cache, pair, version, &mut 0)?;
            if (!dir.erased || dir.offset > threshold) && !config.wear_revision_due(&dir)? {
                compact_clean_directory(&mut io, &mut pcache, &mut cache, &dir, config, seed)?;
            }
            pair = dir.tail;
        }
    }
    let root = metadata::fetch(&mut io, &mut cache, root.pair, version, &mut 0)?;
    lookahead.populate(block_count, |visit| {
        traversal.traverse(&mut io, &mut cache, &root, visit)
    })
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
fn split_growth_root<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    root: &metadata::Directory,
    global: GlobalState,
    config: file::FileConfig,
    seed: u32,
    at: u16,
) -> Result<metadata::Directory> {
    use super::allocator::{self, RegisteredTraversalScratch, TraversalPair};
    use alloc::vec::Vec;
    fn scratch<T: Clone>(len: usize, value: T) -> Result<Vec<T>> {
        let mut result = Vec::new();
        result.try_reserve_exact(len).map_err(|_| Error::NoMemory)?;
        result.resize(len, value);
        Ok(result)
    }
    let count = u32::try_from(io.device.config().block_count).map_err(|_| Error::InvalidConfig)?;
    let mut reserved = scratch(count as usize, 0)?;
    let mut bitmap = scratch((count as usize).div_ceil(8), 0)?;
    let mut pairs = scratch(count as usize, TraversalPair::default())?;
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    let mut files = [];
    let mut reservations = [];
    let mut registry = Registry::new(&mut files, &mut reservations, count, 1)?;
    let mut window = [0; 16];
    let mut lookahead = Lookahead::new(count, seed, &mut window)?;
    allocator::split_segment_registered::<0, D>(
        io,
        pcache,
        rcache,
        root,
        global,
        at,
        config,
        seed,
        &mut lookahead,
        &mut registry,
        &mut scratch,
    )?;
    metadata::fetch(io, rcache, root.pair, config.disk_version, &mut 0)
}

/// Grow to the device's current physical block count, compacting the root in
/// its existing pair if needed. Allocation-enabled builds can split a full root
/// using blocks from the old geometry before publishing the larger block count.
/// Supported metadata and a consistent, non-overlapping tail list are required.
/// Relocation and recovery are unsupported. On v2.0 and v2.1, compaction preserves local MOVESTATE
/// shares on a clean filesystem.
/// Discard old allocation windows after growth. On any write or verification
/// error, discard caches and remount before further operations; either geometry
/// may be durable.
pub fn grow<D: BlockDevice>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
    block_count: u32,
) -> Result<()> {
    if device.config().block_count != block_count as usize {
        return Err(Error::InvalidConfig);
    }
    let mounted = lifecycle::mount_inner(device, options, read, prog, true)?;
    mounted.global_state.require_no_pending_state()?;
    if mounted.needs_superblock_upgrade {
        return Err(Error::Unsupported);
    }
    let mut superblock = mounted.superblock;
    let mut root = mounted.root;
    let global = mounted.global_state;
    let limits = mounted.limits;
    let seed = mounted.seed;
    if block_count < superblock.block_count {
        return Err(Error::InvalidConfig);
    }
    let mut bounded = mounted.unmount_bounded();
    let mut io = BlockIo::new(&mut bounded, options.geometry)?;
    let mut rcache = Cache::new(read);
    count(
        &mut io,
        &mut rcache,
        superblock.version,
        superblock.block_count,
        global,
    )?;
    if block_count == superblock.block_count {
        return Ok(());
    }
    let mut pcache = Cache::new(prog);
    let config = file::FileConfig {
        disk_version: superblock.version,
        file_max: limits.file_max,
        name_max: limits.name_max,
        inline_max: 0,
        metadata_max: None,
        block_cycles: -1,
    };
    if !root.erased
        || file::metadata_capacity(
            io.device.config().block_size,
            root.offset,
            superblock.version,
        ) < 28
    {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if let Some(at) =
            file::split_point_for_insert(&mut io, &mut pcache, &mut rcache, &root, 0, 28, config)?
        {
            root = split_growth_root(
                &mut io,
                &mut pcache,
                &mut rcache,
                &root,
                global,
                config,
                seed,
                at,
            )?;
        }
        if !root.erased
            || file::metadata_capacity(
                io.device.config().block_size,
                root.offset,
                superblock.version,
            ) < 28
        {
            root = compact_clean_directory(&mut io, &mut pcache, &mut rcache, &root, config, seed)?;
        }
        if !root.erased
            || file::metadata_capacity(
                io.device.config().block_size,
                root.offset,
                superblock.version,
            ) < 28
        {
            return Err(Error::Unsupported);
        }
    }
    let found = metadata::find_tag(
        &mut io,
        &mut rcache,
        &root,
        None,
        Query {
            mask: 0x7fff_fc00,
            tag: Tag::new(LFS_TYPE_INLINESTRUCT, 0, 0).0,
            offset: 0,
        },
    )?;
    if found.size != 24 {
        return Err(Error::Corrupt);
    }
    superblock.block_count = block_count;
    let mut commit = Commit::append(&io, &pcache, &root, None)?;
    commit.attr(
        &mut io,
        &mut pcache,
        &mut rcache,
        Tag::new(LFS_TYPE_INLINESTRUCT, 0, 24).0,
        Source::Memory(&superblock.encode()),
    )?;
    commit.finish(&mut io, &mut pcache, &mut rcache, superblock.version)?;
    drop(io);
    drop(bounded);
    lifecycle::mount(device, options, read, prog)?;
    Ok(())
}
