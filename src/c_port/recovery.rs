// Derived from littlefs lfs.c's global move recovery.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause

//! Bounded move and orphan recovery and superblock upgrades.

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

#[derive(Clone, Copy)]
struct PairReplacement {
    old: [u32; 2],
    new: [u32; 2],
}

fn fetch_chain<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    mut pair: [u32; 2],
    version: u32,
    replacement: Option<PairReplacement>,
) -> Result<Directory> {
    if let Some(replacement) = replacement {
        if same_pair(pair, replacement.old) {
            pair = replacement.new;
        }
    }
    metadata::fetch(io, cache, pair, version, &mut 0)
}

// Require each reference to overlap exactly one directory head.
fn reference_head<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    reference: [u32; 2],
    version: u32,
    replacement: Option<PairReplacement>,
) -> Result<()> {
    if reference[0] == reference[1]
        || reference
            .iter()
            .any(|&block| block as usize >= io.device.config().block_count)
    {
        return Err(Error::Corrupt);
    }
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
        let dir = fetch_chain(io, cache, pair, version, replacement)?;
        if overlaps(dir.pair, reference) {
            if !is_head || found {
                return Err(Error::Unsupported);
            }
            found = true;
        }
        is_head = !dir.split;
        pair = dir.tail;
    }
    Err(Error::Corrupt)
}

enum OrphanRepair {
    Half(Directory, PairReplacement),
    Full(Directory, Directory),
}

fn chain_state<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    version: u32,
    replacement: Option<PairReplacement>,
) -> Result<GlobalState> {
    let mut state = GlobalState::default();
    let mut pair = [0, 1];
    for _ in 0..io.device.config().block_count {
        if pair == [LFS_NULL; 2] {
            return Ok(state);
        }
        let dir = fetch_chain(io, cache, pair, version, replacement)?;
        metadata::xor_global_state(io, cache, &dir, &mut state)?;
        pair = dir.tail;
    }
    if pair == [LFS_NULL; 2] {
        Ok(state)
    } else {
        Err(Error::Corrupt)
    }
}

// Inspect the whole chain before each write, prioritizing half-orphans as C does.
fn find_orphan<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    version: u32,
    replacement: Option<PairReplacement>,
    allow_identical_parents: bool,
) -> Result<Option<OrphanRepair>> {
    let mut pair = [0, 1];
    let mut predecessor: Option<Directory> = None;
    let mut orphan = None;
    let mut half = None;
    let blocks = io.device.config().block_count;
    for _ in 0..blocks {
        if pair == [LFS_NULL; 2] {
            return Ok(half.or(orphan));
        }
        let dir = fetch_chain(io, cache, pair, version, replacement)?;
        metadata::validate_recovery_compaction(io, cache, &dir)?;

        let mut other = [0, 1];
        let mut matches = 0;
        for _ in 0..blocks {
            if other == [LFS_NULL; 2] {
                break;
            }
            let entry = fetch_chain(io, cache, other, version, replacement)?;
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

        let mut parent_pair = None;
        let mut scan = [0, 1];
        for _ in 0..blocks {
            if scan == [LFS_NULL; 2] {
                break;
            }
            let parent = fetch_chain(io, cache, scan, version, replacement)?;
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
                reference_head(io, cache, reference, version, replacement)?;
                if overlaps(reference, dir.pair) {
                    if let Some(previous) = parent_pair {
                        if !allow_identical_parents || !same_pair(previous, reference) {
                            return Err(Error::Unsupported);
                        }
                    }
                    parent_pair = Some(reference);
                }
            }
            scan = parent.tail;
        }
        if scan != [LFS_NULL; 2] {
            return Err(Error::Corrupt);
        }
        if let Some(pred) = predecessor {
            if !pred.split {
                if let Some(reference) = parent_pair {
                    if !same_pair(reference, dir.pair) && half.is_none() {
                        half = Some(OrphanRepair::Half(
                            pred,
                            PairReplacement {
                                old: dir.pair,
                                new: reference,
                            },
                        ));
                    }
                } else if orphan.is_none() {
                    orphan = Some(OrphanRepair::Full(pred, dir));
                }
            } else if parent_pair.is_some() {
                return Err(Error::Unsupported);
            }
        }
        predecessor = Some(dir);
        pair = dir.tail;
    }
    Err(Error::Corrupt)
}

// Reuse recovery's exhaustive reference validation before relocating a pair.
pub(super) fn validate_relocation_topology<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    version: u32,
) -> Result<()> {
    if !(0x0002_0000..=0x0002_0001).contains(&version) {
        return Err(Error::Unsupported);
    }
    match find_orphan(io, cache, version, None, false)? {
        None => Ok(()),
        Some(_) => Err(Error::Unsupported),
    }
}

/// Repair unambiguous half- and full-orphans using same-pair transactions.
///
/// The caller must exclude all writers and handles. The complete v2.0 or v2.1 tail
/// chain and every directory reference are revalidated before each commit.
/// Half-orphan replacement must preserve the complete chain's raw global state.
/// Simultaneous moves, metadata relocation and new metadata splitting are
/// rejected. A failure may have committed; discard caches, remount and rebuild
/// allocation state before retrying.
pub fn recover_orphans<D: BlockDevice>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
) -> Result<()> {
    let options = options.normalized();
    loop {
        let mounted = lifecycle::mount(device, options, read, prog)?;
        if mounted.needs_superblock_upgrade
            || !(0x0002_0000..=0x0002_0001).contains(&mounted.superblock.version)
        {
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
        let orphan = find_orphan(&mut io, &mut rcache, options.disk_version, None, true)?;
        let config = FileConfig {
            disk_version: options.disk_version,
            file_max: limits.file_max,
            name_max: limits.name_max,
            inline_max: 0,
            metadata_max: None,
            block_cycles: -1,
        };
        if let Some(OrphanRepair::Half(pred, replacement)) = orphan {
            // Validate the entire chain that would become visible before publishing it.
            find_orphan(
                &mut io,
                &mut rcache,
                options.disk_version,
                Some(replacement),
                true,
            )?;
            let before = chain_state(&mut io, &mut rcache, options.disk_version, None)?;
            let after = chain_state(
                &mut io,
                &mut rcache,
                options.disk_version,
                Some(replacement),
            )?;
            if before != after {
                return Err(Error::Unsupported);
            }
            file::commit_tail_and_state(
                &mut io,
                &mut pcache,
                &mut rcache,
                &pred,
                Some((replacement.new, false)),
                None,
                GlobalState::default(),
                config,
                seed,
            )?;
        } else if let Some(OrphanRepair::Full(pred, orphan)) = orphan {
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
/// writes. V2.0 tails are checked for erased bytes before appending.
/// Superblock upgrades and relocation are not supported by this operation. An orphan count may coexist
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
    let options = options.normalized();
    let mounted = lifecycle::mount(device, options, read, prog)?;
    let global = mounted.global_state;
    if mounted.needs_superblock_upgrade
        || !(0x0002_0000..=0x0002_0001).contains(&mounted.superblock.version)
    {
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
    // overlapping relocated move sources are not supported here.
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
    let options = options.normalized();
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
