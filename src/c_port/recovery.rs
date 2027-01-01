// Derived from littlefs lfs.c's global move recovery.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause

//! Conservative, append-only recovery of a pending cross-directory move.

use super::{
    BlockIo, Cache,
    commit::{Commit, Source},
    lifecycle::{self, Options},
    metadata::{self, GlobalState, Query},
};
use crate::{
    BlockDevice,
    format::{LFS_NULL, LFS_TYPE_DELETE, LFS_TYPE_DIR, LFS_TYPE_MOVESTATE, LFS_TYPE_REG, Tag},
    types::{Error, Result},
};

/// Complete a pending move when its source pair has an appendable tail.
///
/// The filesystem is remounted and its entire tail chain aggregated before any
/// writes. Only disk v2.1 is supported: v2.0 has no forward CRC to establish
/// that an interrupted append left an erased tail. Orphans, superblock
/// upgrades, relocation and metadata compaction are not supported. Success
/// does not establish general filesystem consistency
/// or authorize mounted writes. On any error, discard caches and remount; a
/// failed sync may still have committed the transaction. An interrupted append
/// can require C's compaction-based recovery before this function can retry.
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
    if tag.type3() != LFS_TYPE_DELETE
        || tag.size() != 0
        || id == 0x3ff
        || global.tag & 0x8000_0000 != 0
    {
        return Err(Error::Unsupported);
    }
    let disk_version = mounted.superblock.version;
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
    if !dir.erased {
        return Err(Error::Unsupported);
    }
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
    share.xor(global);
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
