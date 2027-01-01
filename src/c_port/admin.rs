// Derived from littlefs lfs.c's filesystem administration operations.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// See LICENSE-littlefs for the full license.

//! Bounded filesystem administration for quiescent filesystems without open
//! handles or uncommitted allocations. Callers must serialize device access.

use super::{
    BlockIo, Cache,
    allocator::{BlockTraversal, Lookahead},
    commit::{Commit, Source},
    ctz, file,
    lifecycle::{self, Options},
    metadata::{self, GlobalState, Query},
    recovery,
};
use crate::{
    BlockDevice,
    format::{LFS_NULL, LFS_TYPE_CTZSTRUCT, LFS_TYPE_DIRSTRUCT, LFS_TYPE_INLINESTRUCT, Tag},
    types::{Error, Result},
};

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
/// There must be no externally held dirty or writing file chains.
pub fn size<D: BlockDevice>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
) -> Result<u32> {
    let mounted = lifecycle::mount(device, options, read, prog)?;
    let global = mounted.global_state;
    global.require_no_pending_state()?;
    let blocks = mounted.superblock.block_count;
    let version = mounted.superblock.version;
    let device = mounted.unmount();
    count(
        &mut BlockIo::new(device, options.geometry)?,
        &mut Cache::new(read),
        version,
        blocks,
        global,
    )
}

/// Repair a supported pending move or upgrade a clean old superblock.
/// Orphans, relocation, and simultaneous upgrade and pending state remain
/// unsupported. On any error, remount before retrying.
pub fn mkconsistent<D: BlockDevice>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
) -> Result<()> {
    let mounted = lifecycle::mount(device, options, read, prog)?;
    if mounted.needs_superblock_upgrade {
        mounted.global_state.require_no_pending_state()?;
        mounted.unmount();
        return recovery::upgrade_superblock(device, options, read, prog);
    }
    if mounted.global_state == GlobalState::default() {
        return Ok(());
    }
    mounted.unmount();
    recovery::recover_move(device, options, read, prog)
}

/// Populate the lookahead window as C GC does with compaction disabled.
/// Other thresholds require unsupported metadata compaction/relocation.
/// The traversal must reserve every live and externally held block, and the
/// lookahead must not contain allocations from an uncommitted transaction.
pub fn gc<D: BlockDevice, T: BlockTraversal<D>>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
    compact_thresh: u32,
    lookahead: &mut Lookahead<'_>,
    traversal: &mut T,
) -> Result<()> {
    let mounted = lifecycle::mount(device, options, read, prog)?;
    mounted.global_state.require_no_pending_state()?;
    if mounted.needs_superblock_upgrade || compact_thresh != super::config::DISABLED {
        return Err(Error::Unsupported);
    }
    let root = mounted.root;
    let block_count = mounted.superblock.block_count;
    let device = mounted.unmount();
    let mut io = BlockIo::new(device, options.geometry)?;
    let mut cache = Cache::new(read);
    lookahead.populate(block_count, |visit| {
        traversal.traverse(&mut io, &mut cache, &root, visit)
    })
}

/// Grow to the device's current physical block count. Only an erased root tail
/// with sufficient append space is supported; compaction and recovery are not.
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
    let root = mounted.root;
    let global = mounted.global_state;
    if block_count < superblock.block_count {
        return Err(Error::InvalidConfig);
    }
    let device = mounted.unmount();
    let mut io = BlockIo::new(device, options.geometry)?;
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
    if !root.erased
        || file::metadata_capacity(
            io.device.config().block_size,
            root.offset,
            superblock.version,
        ) < 28
    {
        return Err(Error::Unsupported);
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
    let mut pcache = Cache::new(prog);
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
    lifecycle::mount(device, options, read, prog)?;
    Ok(())
}
