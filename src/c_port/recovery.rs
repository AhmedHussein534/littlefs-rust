// Derived from littlefs lfs.c's global move recovery.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause

//! Bounded move and full-orphan recovery and superblock upgrades.

use super::{
    BlockIo, Cache,
    commit::{Commit, Source},
    file::{self, FileConfig, RecoveryCompaction},
    lifecycle::{self, Options},
    metadata::{self, Directory, GlobalState, Query},
};
use crate::{
    BlockDevice,
    format::{
        LFS_NULL, LFS_TYPE_DELETE, LFS_TYPE_DIR, LFS_TYPE_DIRSTRUCT, LFS_TYPE_MOVESTATE,
        LFS_TYPE_REG, LFS_TYPE_SUPERBLOCK, Tag,
    },
    types::{Error, Result},
};

fn same_pair(a: [u32; 2], b: [u32; 2]) -> bool {
    a == b || a == [b[1], b[0]]
}

fn overlaps(a: [u32; 2], b: [u32; 2]) -> bool {
    a.iter().any(|block| b.contains(block))
}

pub(super) fn is_supported_move(state: GlobalState) -> bool {
    let tag = Tag(state.tag);
    tag.type3() == LFS_TYPE_DELETE
        && tag.size() <= 0x1ff
        && tag.id() != 0x3ff
        && (state.tag & 0x8000_0000 != 0) == (state.orphan_count() != 0)
}

pub(super) fn is_orphan_only(state: GlobalState) -> bool {
    state.tag & !0x8000_01ff == 0
        && state.tag & 0x8000_0000 != 0
        && state.orphan_count() != 0
        && state.pair == [0, 0]
}

// Require every reference to identify exactly one whole directory head.
fn reference_head<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    reference: [u32; 2],
    version: u32,
) -> Result<()> {
    let mut pair = [0, 1];
    let mut is_head = false;
    let mut found = false;
    for _ in 0..io.device.config().block_count {
        if pair == [LFS_NULL; 2] {
            return if found {
                Ok(())
            } else {
                Err(Error::Unsupported)
            };
        }
        let dir = metadata::fetch(io, cache, pair, version, &mut 0)?;
        if overlaps(dir.pair, reference) {
            if !same_pair(dir.pair, reference) || !is_head || found {
                return Err(Error::Unsupported);
            }
            found = true;
        }
        is_head = !dir.split;
        pair = dir.tail;
    }
    Err(Error::Corrupt)
}

// Inspect the whole chain before each write. Deliberately refuse half-orphans,
// overlapping pairs, nonempty or split orphan heads, and ambiguous references.
fn empty_orphan<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    version: u32,
) -> Result<Option<(Directory, Directory)>> {
    let mut pair = [0, 1];
    let mut predecessor: Option<Directory> = None;
    let mut orphan = None;
    let blocks = io.device.config().block_count;
    for _ in 0..blocks {
        if pair == [LFS_NULL; 2] {
            return Ok(orphan);
        }
        let dir = metadata::fetch(io, cache, pair, version, &mut 0)?;
        metadata::validate_recovery_compaction(io, cache, &dir)?;

        let mut other = [0, 1];
        let mut matches = 0;
        for _ in 0..blocks {
            if other == [LFS_NULL; 2] {
                break;
            }
            let entry = metadata::fetch(io, cache, other, version, &mut 0)?;
            if overlaps(entry.pair, dir.pair) {
                if !same_pair(entry.pair, dir.pair) {
                    return Err(Error::Unsupported);
                }
                matches += 1;
            }
            other = entry.tail;
        }
        if other != [LFS_NULL; 2] || matches != 1 {
            return Err(Error::Corrupt);
        }

        let mut parent_count = 0;
        let mut scan = [0, 1];
        for _ in 0..blocks {
            if scan == [LFS_NULL; 2] {
                break;
            }
            let parent = metadata::fetch(io, cache, scan, version, &mut 0)?;
            for id in 0..parent.count {
                if id == 0 {
                    match metadata::find_tag(
                        io,
                        cache,
                        &parent,
                        None,
                        Query {
                            mask: (0x7ff << 20) | (0x3ff << 10),
                            tag: Tag::new(LFS_TYPE_SUPERBLOCK, id, 0).0,
                            offset: 0,
                        },
                    ) {
                        Ok(_) => continue,
                        Err(Error::NotFound) => {}
                        Err(error) => return Err(error),
                    }
                }
                let name = metadata::find_tag(
                    io,
                    cache,
                    &parent,
                    None,
                    Query {
                        mask: (0x780 << 20) | (0x3ff << 10),
                        tag: Tag::new(0, id, 0).0,
                        offset: 0,
                    },
                )?;
                match Tag(name.tag).type3() {
                    LFS_TYPE_REG => continue,
                    LFS_TYPE_DIR => {}
                    _ => return Err(Error::Unsupported),
                }
                let found = metadata::find_tag(
                    io,
                    cache,
                    &parent,
                    None,
                    Query {
                        mask: (0x7ff << 20) | (0x3ff << 10),
                        tag: Tag::new(LFS_TYPE_DIRSTRUCT, id, 0).0,
                        offset: 0,
                    },
                )?;
                if found.size != 8 {
                    return Err(Error::Corrupt);
                }
                let mut bytes = [0; 8];
                io.read(None, cache, 8, found.block, found.offset, &mut bytes)?;
                let reference = [
                    u32::from_le_bytes(bytes[..4].try_into().unwrap()),
                    u32::from_le_bytes(bytes[4..].try_into().unwrap()),
                ];
                reference_head(io, cache, reference, version)?;
                if overlaps(reference, dir.pair) {
                    if !same_pair(reference, dir.pair) {
                        return Err(Error::Unsupported);
                    }
                    parent_count += 1;
                }
            }
            scan = parent.tail;
        }
        if scan != [LFS_NULL; 2] {
            return Err(Error::Corrupt);
        }
        if let Some(pred) = predecessor {
            if !pred.split {
                if parent_count > 1 {
                    return Err(Error::Unsupported);
                }
                if parent_count == 0 {
                    if dir.count != 0 || dir.split {
                        return Err(Error::Unsupported);
                    }
                    if orphan.is_none() {
                        orphan = Some((pred, dir));
                    }
                }
            } else if parent_count != 0 {
                return Err(Error::Unsupported);
            }
        }
        predecessor = Some(dir);
        pair = dir.tail;
    }
    Err(Error::Corrupt)
}

/// Repair unambiguous empty full-orphans using same-pair transactions.
///
/// The caller must exclude all writers and handles. The complete v2.1 tail
/// chain and every directory reference are revalidated before each commit.
/// Half-orphans, nonempty or split orphan heads, simultaneous moves, metadata
/// relocation and splitting are rejected. A failure may have committed; discard
/// caches, remount and rebuild allocation state before retrying.
pub fn recover_orphans<D: BlockDevice>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
) -> Result<()> {
    loop {
        let mounted = lifecycle::mount(device, options, read, prog)?;
        if mounted.needs_superblock_upgrade || mounted.superblock.version != 0x0002_0001 {
            return Err(Error::Unsupported);
        }
        let state = mounted.global_state;
        if state == GlobalState::default() {
            return Ok(());
        }
        if !is_orphan_only(state) {
            return Err(Error::Unsupported);
        }
        let root = mounted.root;
        let limits = mounted.limits;
        let seed = mounted.seed;
        let device = mounted.unmount();
        let mut io = BlockIo::new(device, options.geometry)?;
        let mut rcache = Cache::new(read);
        let mut pcache = Cache::new(prog);
        let orphan = empty_orphan(&mut io, &mut rcache, options.disk_version)?;
        let config = FileConfig {
            disk_version: options.disk_version,
            file_max: limits.file_max,
            name_max: limits.name_max,
            inline_max: 0,
            metadata_max: None,
            block_cycles: -1,
        };
        if let Some((pred, orphan)) = orphan {
            let mut share = GlobalState::default();
            metadata::xor_global_state(&mut io, &mut rcache, &orphan, &mut share)?;
            file::commit_tail_and_state(
                &mut io,
                &mut pcache,
                &mut rcache,
                &pred,
                Some((orphan.tail, orphan.split)),
                None,
                share,
                config,
                seed,
            )?;
        } else {
            let delta = GlobalState {
                tag: state.tag.wrapping_sub(1),
                pair: state.pair,
            };
            file::commit_tail_and_state(
                &mut io,
                &mut pcache,
                &mut rcache,
                &root,
                None,
                None,
                delta,
                config,
                seed,
            )?;
        }
    }
}

/// Complete a pending move, compacting its source pair when needed.
///
/// The filesystem is remounted and its entire tail chain aggregated before any
/// writes. Only disk v2.1 is supported: v2.0 has no forward CRC to establish
/// that an interrupted append left an erased tail. Superblock upgrades and
/// relocation are not supported by this operation. An orphan count may coexist
/// and is preserved for subsequent orphan recovery. Success does not establish
/// general filesystem consistency
/// or authorize mounted writes. On any error, discard caches and remount; a
/// failed sync may still have committed the transaction.
pub fn recover_move<D: BlockDevice>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
) -> Result<()> {
    let mounted = lifecycle::mount(device, options, read, prog)?;
    let global = mounted.global_state;
    if mounted.needs_superblock_upgrade || mounted.superblock.version < 0x0002_0001 {
        return Err(Error::Unsupported);
    }
    if global == GlobalState::default() {
        return Ok(());
    }
    let tag = Tag(global.tag);
    let id = tag.id();
    if !is_supported_move(global) {
        return Err(Error::Unsupported);
    }
    let disk_version = mounted.superblock.version;
    let mounted_limits = mounted.limits;
    let device = mounted.unmount();
    let mut rcache = Cache::new(read);
    let mut pcache = Cache::new(prog);
    let mut io = BlockIo::new(device, options.geometry)?;
    let mut pair = [0, 1];
    let mut source = None;
    // Mount has already validated this chain. Require an exact pair match:
    // overlapping relocated pairs need the unsupported half-orphan repair.
    for _ in 0..io.device.config().block_count {
        if pair == [LFS_NULL; 2] {
            break;
        }
        let dir = metadata::fetch(&mut io, &mut rcache, pair, disk_version, &mut 0)?;
        if dir.pair == global.pair || dir.pair == [global.pair[1], global.pair[0]] {
            if source.replace(dir).is_some() {
                return Err(Error::Corrupt);
            }
        } else if dir.pair.iter().any(|block| global.pair.contains(block)) {
            return Err(Error::Unsupported);
        }
        pair = dir.tail;
    }
    if pair != [LFS_NULL; 2] {
        return Err(Error::Corrupt);
    }
    let dir = source.ok_or(Error::Unsupported)?;
    if id >= dir.count {
        return Err(Error::Corrupt);
    }
    let name = metadata::find_tag(
        &mut io,
        &mut rcache,
        &dir,
        None,
        Query {
            mask: (0x780 << 20) | (0x3ff << 10),
            tag: Tag::new(0, id, 0).0,
            offset: 0,
        },
    )?;
    if !matches!(Tag(name.tag).type3(), LFS_TYPE_REG | LFS_TYPE_DIR) {
        return Err(Error::Corrupt);
    }
    let mut share = GlobalState::default();
    metadata::xor_global_state(&mut io, &mut rcache, &dir, &mut share)?;
    share.xor(GlobalState {
        tag: global.tag & 0x7fff_fc00,
        pair: global.pair,
    });
    if !dir.erased
        || file::metadata_capacity(io.device.config().block_size, dir.offset, disk_version) < 20
    {
        file::compact_directory_inner(
            &mut io,
            &mut pcache,
            &mut rcache,
            &dir,
            None,
            FileConfig {
                disk_version,
                file_max: mounted_limits.file_max,
                name_max: mounted_limits.name_max,
                inline_max: 0,
                metadata_max: None,
                block_cycles: -1,
            },
            0,
            Some(RecoveryCompaction {
                delete_id: Some(id),
                share,
                superblock: None,
            }),
        )?;
        return Ok(());
    }
    let mut commit = Commit::append(&io, &pcache, &dir, None)?;
    commit.attr(
        &mut io,
        &mut pcache,
        &mut rcache,
        Tag::new(LFS_TYPE_DELETE, id, 0).0,
        Source::Memory(&[]),
    )?;
    commit.attr(
        &mut io,
        &mut pcache,
        &mut rcache,
        Tag::new(LFS_TYPE_MOVESTATE, 0x3ff, 12).0,
        Source::Memory(&share.to_le_bytes()),
    )?;
    commit.finish(&mut io, &mut pcache, &mut rcache, disk_version)?;
    Ok(())
}

/// Upgrade a v2.0 filesystem by rewriting its superblock in the other half of
/// the root pair, preserving any pending global state without repairing it.
/// Relocation remains unsupported. On error, discard caches and remount before
/// retrying. This operation does not authorize writes to an inconsistent disk.
pub fn upgrade_superblock<D: BlockDevice>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
) -> Result<()> {
    let mounted = lifecycle::mount(device, options, read, prog)?;
    if !mounted.needs_superblock_upgrade {
        return Ok(());
    }
    let global = mounted.global_state;
    let mut superblock = mounted.superblock;
    superblock.version = options.disk_version;
    superblock.limits = mounted.limits;
    let root = mounted.root;
    let limits = mounted.limits;
    let device = mounted.unmount();
    let mut io = BlockIo::new(device, options.geometry)?;
    let mut rcache = Cache::new(read);
    let mut pcache = Cache::new(prog);
    let mut pair = [0, 1];
    let mut root_seen = false;
    for _ in 0..io.device.config().block_count {
        if pair == [LFS_NULL; 2] {
            break;
        }
        let dir = metadata::fetch(&mut io, &mut rcache, pair, options.disk_version, &mut 0)?;
        if dir.pair == root.pair || dir.pair == [root.pair[1], root.pair[0]] {
            if root_seen {
                return Err(Error::Corrupt);
            }
            root_seen = true;
        } else if dir.pair.iter().any(|b| root.pair.contains(b)) {
            return Err(Error::Unsupported);
        }
        pair = dir.tail;
    }
    if pair != [LFS_NULL; 2] || !root_seen {
        return Err(Error::Corrupt);
    }
    let mut share = GlobalState::default();
    metadata::xor_global_state(&mut io, &mut rcache, &root, &mut share)?;
    file::compact_directory_inner(
        &mut io,
        &mut pcache,
        &mut rcache,
        &root,
        None,
        FileConfig {
            disk_version: options.disk_version,
            file_max: limits.file_max,
            name_max: limits.name_max,
            inline_max: 0,
            metadata_max: None,
            block_cycles: -1,
        },
        0,
        Some(RecoveryCompaction {
            delete_id: None,
            share,
            superblock: Some(superblock.encode()),
        }),
    )?;
    drop(io);
    let verified = lifecycle::mount(device, options, read, prog)?;
    if verified.needs_superblock_upgrade || verified.global_state != global {
        return Err(Error::Corrupt);
    }
    Ok(())
}
