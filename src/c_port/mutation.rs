// Derived from littlefs lfs.c namespace mutations.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause

//! Restricted, caller-coordinated path mutations. This is not a writable mount.

use super::{
    BlockIo, Cache,
    allocator::BlockAllocator,
    commit::{Commit, Source},
    file::{self, File, FileConfig},
    metadata::{self, Directory, LocatedTag, Query},
    namespace::Namespace,
};
use crate::{
    BlockDevice,
    format::{
        LFS_TYPE_CREATE, LFS_TYPE_DELETE, LFS_TYPE_DIR, LFS_TYPE_DIRSTRUCT, LFS_TYPE_SOFTTAIL,
        LFS_TYPE_USERATTR, Tag,
    },
    types::{Error, Result},
};
use alloc::vec::Vec;

fn check(ns: &Namespace, config: FileConfig) -> Result<()> {
    if ns.disk_version != 0x0002_0001 || config.disk_version != ns.disk_version {
        return Err(Error::Unsupported);
    }
    ns.global
        .ok_or(Error::Unsupported)?
        .require_no_pending_state()
}

fn parent<'a, D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    path: &'a [u8],
    seed: &mut u32,
) -> Result<(Directory, &'a [u8])> {
    if path.contains(&0) {
        return Err(Error::InvalidPath);
    }
    let start = path.iter().rposition(|b| *b == b'/').map_or(0, |p| p + 1);
    let name = &path[start..];
    if name.is_empty() || name == b"." || name == b".." {
        return Err(Error::Unsupported);
    }
    let entry = ns.resolve(io, cache, &path[..start], seed)?;
    let pair = ns.entry_pair(io, cache, &entry)?;
    let dir = ns.fetch(io, cache, pair, seed)?;
    // Fetching the head, rather than a resolved entry's segment, also rejects
    // the otherwise indistinguishable final segment of a split directory.
    if dir.split {
        return Err(Error::Unsupported);
    }
    Ok((dir, name))
}

fn validate_name(name: &[u8], config: FileConfig) -> Result<()> {
    if name.len() > config.name_max as usize || name.len() > 0x3fe {
        return Err(Error::NameTooLong);
    }
    Ok(())
}

/// Create a new regular file, failing if the name already exists.
///
/// The caller must serialize all access, supply a complete normalized mount
/// state, a current v2.1 superblock, and an allocator excluding every live
/// and in-flight block. A failure requires discarding caches and remounting.
/// Open descriptors and cursors must be discarded after mutations.
pub fn create<D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    path: &[u8],
    data: &[u8],
    scratch: &mut [u8],
    config: FileConfig,
    seed: &mut u32,
    allocator: impl BlockAllocator<D>,
) -> Result<(Directory, File)> {
    check(ns, config)?;
    let (dir, name) = parent(ns, io, rcache, path, seed)?;
    File::create(
        io, pcache, rcache, &dir, name, data, scratch, config, *seed, allocator,
    )
}

/// Remove a regular file. Directory removal needs orphan recovery and is rejected.
pub fn remove<D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    path: &[u8],
    config: FileConfig,
    seed: &mut u32,
    allocator: impl BlockAllocator<D>,
) -> Result<Directory> {
    check(ns, config)?;
    let (dir, name) = parent(ns, io, rcache, path, seed)?;
    let found = metadata::lookup_name(io, rcache, &dir, ns.global, name)?;
    match found.entry_type {
        None => Err(Error::NotFound),
        Some(LFS_TYPE_DIR) => Err(Error::Unsupported),
        Some(_) => File::open(io, rcache, &dir, ns.global, found.id)?
            .remove(io, pcache, rcache, &dir, config, *seed, allocator),
    }
}

/// Create a directory in an unsplit parent using a single parent commit.
/// Split parents, relocation, and recovery are not implemented. Corrupt
/// freshly allocated child blocks are retried only when the allocator
/// explicitly guarantees they remain reserved for the transaction.
pub fn mkdir<D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    path: &[u8],
    config: FileConfig,
    seed: &mut u32,
    mut allocator: impl BlockAllocator<D>,
) -> Result<Directory> {
    check(ns, config)?;
    let (mut dir, name) = parent(ns, io, rcache, path, seed)?;
    validate_name(name, config)?;
    let found = metadata::lookup_name(io, rcache, &dir, ns.global, name)?;
    if found.entry_type.is_some() {
        return Err(Error::AlreadyExists);
    }
    if dir.count >= 0x3ff {
        return Err(Error::NoSpace);
    }
    allocator.begin()?;
    let result = (|| {
        let required = 4 + 4 + name.len() + 12 + 12;
        let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
        if !dir.erased || file::metadata_capacity(limit, dir.offset, config.disk_version) < required
        {
            dir = file::compact_directory(io, pcache, rcache, &dir, ns.global, config, *seed)?;
        }
        if file::metadata_capacity(limit, dir.offset, config.disk_version) < required {
            return Err(Error::NoSpace);
        }
        let mut a = allocator.allocate(io, rcache, &dir)?;
        let mut b = allocator.allocate(io, rcache, &dir)?;
        if a == b
            || dir.pair.contains(&a)
            || dir.pair.contains(&b)
            || a as usize >= io.device.config().block_count
            || b as usize >= io.device.config().block_count
        {
            return Err(Error::InvalidConfig);
        }
        let mut old_tail = [0; 8];
        old_tail[..4].copy_from_slice(&dir.tail[0].to_le_bytes());
        old_tail[4..].copy_from_slice(&dir.tail[1].to_le_bytes());
        let mut retries = 0usize;
        loop {
            match io.erase_validate(rcache, b) {
                Ok(()) => break,
                Err(Error::Corrupt)
                    if retries < io.device.config().block_count && allocator.retry_bad_block(b) =>
                {
                    retries += 1;
                    rcache.drop_contents();
                    b = allocator.allocate(io, rcache, &dir)?;
                    if a == b
                        || dir.pair.contains(&b)
                        || b as usize >= io.device.config().block_count
                    {
                        return Err(Error::InvalidConfig);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        let mut child = loop {
            match Commit::new_block(io, pcache, rcache, a, 1, config.metadata_max) {
                Ok(child) => break child,
                Err(Error::Corrupt)
                    if retries < io.device.config().block_count && allocator.retry_bad_block(a) =>
                {
                    retries += 1;
                    pcache.zero();
                    rcache.drop_contents();
                    a = allocator.allocate(io, rcache, &dir)?;
                    if a == b
                        || dir.pair.contains(&a)
                        || a as usize >= io.device.config().block_count
                    {
                        return Err(Error::InvalidConfig);
                    }
                }
                Err(error) => return Err(error),
            }
        };
        child.attr(
            io,
            pcache,
            rcache,
            Tag::new(LFS_TYPE_SOFTTAIL, 0x3ff, 8).0,
            Source::Memory(&old_tail),
        )?;
        child.finish(io, pcache, rcache, config.disk_version)?;

        let mut pair = [0; 8];
        pair[..4].copy_from_slice(&a.to_le_bytes());
        pair[4..].copy_from_slice(&b.to_le_bytes());
        let mut commit = Commit::append(io, pcache, &dir, config.metadata_max)?;
        for (tag, data) in [
            (Tag::new(LFS_TYPE_CREATE, found.id, 0), &[][..]),
            (Tag::new(LFS_TYPE_DIR, found.id, name.len() as u16), name),
            (Tag::new(LFS_TYPE_DIRSTRUCT, found.id, 8), &pair[..]),
            (Tag::new(LFS_TYPE_SOFTTAIL, 0x3ff, 8), &pair[..]),
        ] {
            commit.attr(io, pcache, rcache, tag.0, Source::Memory(data))?;
        }
        commit.finish(io, pcache, rcache, config.disk_version)?;
        let updated = file::refresh_directory(io, rcache, &dir, config.disk_version, *seed)?;
        allocator.committed();
        Ok(updated)
    })();
    if result.is_err() {
        allocator.failed();
    }
    result
}

fn attributes<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    dir: &Directory,
    id: u16,
) -> Result<Vec<LocatedTag>> {
    let structure = metadata::find_tag(
        io,
        cache,
        dir,
        None,
        Query {
            mask: (0x700 << 20) | (0x3ff << 10),
            tag: Tag::new(LFS_TYPE_DIRSTRUCT, id, 0).0,
            offset: 0,
        },
    )?;
    let mut result = Vec::new();
    result.push(structure);
    if metadata::has_user_attributes(io, cache, dir)? {
        for typ in 0..=u8::MAX {
            match metadata::find_tag(
                io,
                cache,
                dir,
                None,
                Query {
                    mask: (0x7ff << 20) | (0x3ff << 10),
                    tag: Tag::new(LFS_TYPE_USERATTR + u16::from(typ), id, 0).0,
                    offset: 0,
                },
            ) {
                Ok(attr) => result.push(attr),
                Err(Error::NotFound) => {}
                Err(err) => return Err(err),
            }
        }
    }
    Ok(result)
}

/// Rename within one unsplit pair to a previously absent name.
/// Cross-pair moves and replacement need move/orphan recovery and are rejected.
pub fn rename<D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    cache: &mut Cache<'_>,
    old: &[u8],
    new: &[u8],
    config: FileConfig,
    seed: &mut u32,
    mut allocator: impl BlockAllocator<D>,
) -> Result<Directory> {
    check(ns, config)?;
    let (mut dir, name) = parent(ns, io, cache, old, seed)?;
    let found = metadata::lookup_name(io, cache, &dir, ns.global, name)?;
    let kind = found.entry_type.ok_or(Error::NotFound)?;
    let (target, new_name) = parent(ns, io, cache, new, seed)?;
    let destination = metadata::lookup_name(io, cache, &target, ns.global, new_name)?;
    if dir.pair != target.pair && dir.pair != [target.pair[1], target.pair[0]] {
        return Err(Error::Unsupported);
    }
    if let Some(dest_kind) = destination.entry_type {
        if destination.id == found.id {
            return Ok(dir);
        }
        if dest_kind != kind {
            return Err(if dest_kind == LFS_TYPE_DIR {
                Error::IsDir
            } else {
                Error::NotDir
            });
        }
        return Err(Error::Unsupported);
    }
    validate_name(new_name, config)?;
    if dir.count >= 0x3ff {
        return Err(Error::NoSpace);
    }
    allocator.begin()?;
    let result = (|| {
        let mut attrs = attributes(io, cache, &dir, found.id)?;
        let required = 12 + new_name.len() + attrs.iter().map(|a| 4 + a.size).sum::<usize>();
        let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
        if !dir.erased || file::metadata_capacity(limit, dir.offset, config.disk_version) < required
        {
            dir = file::compact_directory(io, pcache, cache, &dir, ns.global, config, *seed)?;
            attrs = attributes(io, cache, &dir, found.id)?;
        }
        if file::metadata_capacity(limit, dir.offset, config.disk_version) < required {
            return Err(Error::NoSpace);
        }
        let mut commit = Commit::append(io, pcache, &dir, config.metadata_max)?;
        commit.attr(
            io,
            pcache,
            cache,
            Tag::new(LFS_TYPE_CREATE, destination.id, 0).0,
            Source::Memory(&[]),
        )?;
        commit.attr(
            io,
            pcache,
            cache,
            Tag::new(kind, destination.id, new_name.len() as u16).0,
            Source::Memory(new_name),
        )?;
        for attr in attrs {
            commit.attr(
                io,
                pcache,
                cache,
                Tag::new(Tag(attr.tag).type3(), destination.id, attr.size as u16).0,
                Source::Disk {
                    block: attr.block,
                    offset: attr.offset,
                },
            )?;
        }
        let old_id = found.id + u16::from(destination.id <= found.id);
        commit.attr(
            io,
            pcache,
            cache,
            Tag::new(LFS_TYPE_DELETE, old_id, 0x3ff).0,
            Source::Memory(&[]),
        )?;
        commit.finish(io, pcache, cache, config.disk_version)?;
        let updated = file::refresh_directory(io, cache, &dir, config.disk_version, *seed)?;
        allocator.committed();
        Ok(updated)
    })();
    if result.is_err() {
        allocator.failed();
    }
    result
}
