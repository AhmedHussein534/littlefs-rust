// Derived from littlefs lfs.c's directory pair fetch.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// See LICENSE-littlefs for the full license.

//! Bounded metadata-pair fetch and sorted directory name lookup.

use super::{BlockIo, Cache};
use crate::{
    block_device::BlockDevice,
    format::{LFS_NULL, LFS_TYPE_DIR, LFS_TYPE_REG, LFS_TYPE_SUPERBLOCK, Tag, crc32},
    types::{Error, Result},
};

/// The committed directory state returned by littlefs's pair fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Directory {
    pub pair: [u32; 2],
    pub revision: u32,
    pub offset: usize,
    pub etag: u32,
    pub count: u16,
    pub erased: bool,
    pub split: bool,
    pub tail: [u32; 2],
}

/// On-disk global move state used when interpreting directory entry IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalState {
    pub tag: u32,
    pub pair: [u32; 2],
}

/// Metadata tag mask and value, plus the offset within the matching entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Query {
    pub mask: u32,
    pub tag: u32,
    pub offset: usize,
}

/// Location of the latest metadata attribute matching a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocatedTag {
    pub tag: u32,
    pub block: u32,
    pub offset: usize,
    pub size: usize,
}

/// A name match or insertion point in a particular metadata pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NameLookup {
    pub directory: Directory,
    pub id: u16,
    /// The entry's on-disk type, or `None` for an insertion point.
    pub entry_type: Option<u16>,
}

/// Finds a name or its sorted insertion point in a single directory pair.
///
/// Entries must already be in littlefs bytewise name order.
/// The root superblock, when present at ID zero, is reserved and never
/// compared as a user name. Active global moves are not supported here.
pub fn lookup_name<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    name: &[u8],
) -> Result<NameLookup> {
    if directory.count > 0x3ff {
        return Err(Error::Corrupt);
    }
    if global.is_some_and(|state| {
        state.tag & 0x7000_0000 != 0
            && state
                .pair
                .iter()
                .any(|block| directory.pair.contains(block))
    }) {
        return Err(Error::Unsupported);
    }
    for id in 0..directory.count {
        let query = Query {
            mask: (0x780 << 20) | (0x3ff << 10),
            tag: Tag::new(0, id, 0).0,
            offset: 0,
        };
        let entry = match find_tag(io, rcache, directory, global, query) {
            Ok(entry) => entry,
            Err(Error::NotFound) if id == 0 => {
                let superblock = Query {
                    mask: (0x7ff << 20) | (0x3ff << 10),
                    tag: Tag::new(LFS_TYPE_SUPERBLOCK, id, 0).0,
                    offset: 0,
                };
                match find_tag(io, rcache, directory, global, superblock) {
                    Ok(_) => continue,
                    Err(Error::NotFound) => return Err(Error::Corrupt),
                    Err(error) => return Err(error),
                }
            }
            Err(Error::NotFound) => return Err(Error::Corrupt),
            Err(error) => return Err(error),
        };
        let entry_type = Tag(entry.tag).type3();
        if entry_type != LFS_TYPE_REG && entry_type != LFS_TYPE_DIR {
            return Err(Error::Corrupt);
        }
        let prefix = core::cmp::min(entry.size, name.len());
        let order = io
            .compare(
                None,
                rcache,
                prefix,
                entry.block,
                entry.offset,
                &name[..prefix],
            )?
            .then_with(|| entry.size.cmp(&name.len()));
        if order != core::cmp::Ordering::Less {
            return Ok(NameLookup {
                directory: *directory,
                id,
                entry_type: (order == core::cmp::Ordering::Equal).then_some(entry_type),
            });
        }
    }
    Ok(NameLookup {
        directory: *directory,
        id: directory.count,
        entry_type: None,
    })
}

/// Looks up a name through hard-tail directory segments.
///
/// Soft tails link unrelated directories and are not followed. Traversal is
/// bounded by the device block count, including on cyclic or corrupt chains.
pub fn lookup_name_chain<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    name: &[u8],
    disk_version: u32,
    seed: &mut u32,
) -> Result<NameLookup> {
    let mut current = *directory;
    for _ in 0..io.device.config().block_count {
        let found = lookup_name(io, rcache, &current, global, name)?;
        if found.entry_type.is_some() || found.id < current.count || !current.split {
            return Ok(found);
        }
        if current.tail.contains(&LFS_NULL) || current.tail[0] == current.tail[1] {
            return Err(Error::Corrupt);
        }
        current = fetch(io, rcache, current.tail, disk_version, seed)?;
    }
    Err(Error::Corrupt)
}

/// Finds the latest matching committed entry by scanning the pair backwards.
pub fn get_slice<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    query: Query,
    out: &mut [u8],
) -> Result<u32> {
    let found = find_tag(io, rcache, directory, global, query)?;
    if query.offset > found.size {
        return Err(Error::NotFound);
    }
    let len = core::cmp::min(found.size - query.offset, out.len());
    io.read(
        None,
        rcache,
        len,
        found.block,
        found.offset + query.offset,
        &mut out[..len],
    )?;
    out[len..].fill(0);
    Ok(found.tag)
}

/// Finds the latest matching tag without copying its payload.
pub fn find_tag<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    query: Query,
) -> Result<LocatedTag> {
    if directory.offset > io.device.config().block_size {
        return Err(Error::Corrupt);
    }

    let mask_id = (query.mask >> 10) & 0x3ff;
    let query_id = (query.tag >> 10) & 0x3ff;
    let mut diff = 0u32;
    if let Some(global) = global {
        let move_id = (global.tag >> 10) & 0x3ff;
        if global.tag & 0x7000_0000 != 0
            && mask_id != 0
            && global
                .pair
                .iter()
                .any(|block| directory.pair.contains(block))
        {
            if move_id == query_id {
                return Err(Error::NotFound);
            } else if move_id < query_id {
                diff = diff.wrapping_sub(1 << 10);
            }
        }
    }

    let mut off = directory.offset;
    let mut next = Tag(directory.etag);
    while off >= 4 + next.dsize()? {
        off -= next.dsize()?;
        let tag = next;
        let mut raw = [0; 4];
        io.read(None, rcache, 4, directory.pair[0], off, &mut raw)?;
        next = Tag((u32::from_be_bytes(raw) ^ tag.0) & 0x7fff_ffff);
        let target = query.tag.wrapping_sub(diff);
        if mask_id != 0
            && (tag.0 & 0x7000_0000) == 0x4000_0000
            && tag.id() as u32 <= (target >> 10) & 0x3ff
        {
            if tag.0 == (0x401u32 << 20) | (target & 0x000f_fc00) {
                return Err(Error::NotFound);
            }
            let splice = ((tag.0 >> 20) & 0xff) as u8 as i8;
            diff = diff.wrapping_add((splice as i32 as u32).wrapping_shl(10));
        }

        if (query.mask & tag.0) == (query.mask & query.tag.wrapping_sub(diff)) {
            if tag.is_delete() {
                return Err(Error::NotFound);
            }
            let offset = off.checked_add(4).ok_or(Error::Corrupt)?;
            return Ok(LocatedTag {
                tag: tag.0.wrapping_add(diff),
                block: directory.pair[0],
                offset,
                size: tag.size() as usize,
            });
        }
    }
    Err(Error::NotFound)
}

/// Checks whether the committed metadata contains any user-attribute tags.
pub fn has_user_attributes<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
) -> Result<bool> {
    if directory.offset > io.device.config().block_size {
        return Err(Error::Corrupt);
    }
    let mut off = 0usize;
    let mut previous = Tag(u32::MAX);
    loop {
        off = off.checked_add(previous.dsize()?).ok_or(Error::Corrupt)?;
        if off >= directory.offset {
            return if off == directory.offset {
                Ok(false)
            } else {
                Err(Error::Corrupt)
            };
        }
        let mut raw = [0; 4];
        io.read(None, rcache, 4, directory.pair[0], off, &mut raw)?;
        let tag = Tag(u32::from_be_bytes(raw) ^ previous.0);
        if !tag.is_valid() {
            return Err(Error::Corrupt);
        }
        let end = off
            .checked_add(tag.dsize()?)
            .filter(|&end| end <= directory.offset)
            .ok_or(Error::Corrupt)?;
        if (0x300..=0x3ff).contains(&tag.type3()) {
            return Ok(true);
        }
        previous = tag;
        if tag.is_ccrc() {
            previous.0 ^= ((tag.type3() as u32) & 1) << 31;
        }
        if end == directory.offset {
            return Ok(false);
        }
    }
}

/// Fetches the latest valid commit from a metadata pair without heap storage.
///
/// This implements the no-match `lfs_dir_fetch` case, not `lfs_dir_fetchmatch`.
/// `seed` is updated for each verified commit, as in the C implementation.
pub fn fetch<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    pair: [u32; 2],
    disk_version: u32,
    seed: &mut u32,
) -> Result<Directory> {
    let cfg = io.device.config();
    if pair.iter().any(|&block| block as usize >= cfg.block_count) {
        return Err(Error::Corrupt);
    }

    let mut revisions = [0u32; 2];
    let mut newest = 0;
    for i in 0..2 {
        let mut bytes = [0; 4];
        match io.read(None, rcache, 4, pair[i], 0, &mut bytes) {
            Ok(()) => {
                revisions[i] = u32::from_le_bytes(bytes);
                if (revisions[i].wrapping_sub(revisions[(i + 1) % 2]) as i32) > 0 {
                    newest = i;
                }
            }
            Err(Error::Corrupt) => {}
            Err(error) => return Err(error),
        }
    }

    for i in 0..2 {
        let index = (newest + i) % 2;
        let block = pair[index];
        let mut previous = Tag(u32::MAX);
        let mut offset = 0usize;
        let mut count = 0u16;
        let mut tail = [LFS_NULL; 2];
        let mut split = false;
        let mut may_be_erased = false;
        let mut forward_crc = None;
        let mut committed = None;
        let revision = revisions[index];
        let mut crc = crc32(u32::MAX, &revision.to_le_bytes());

        loop {
            offset += previous.dsize()?;
            let mut raw = [0; 4];
            match io.read(None, rcache, cfg.block_size, block, offset, &mut raw) {
                Ok(()) => {}
                Err(Error::Corrupt) => break,
                Err(error) => return Err(error),
            }
            crc = crc32(crc, &raw);
            let tag = Tag(u32::from_be_bytes(raw) ^ previous.0);
            if !tag.is_valid() {
                may_be_erased = previous.is_ccrc();
                break;
            }
            let size = tag.dsize()?;
            if offset
                .checked_add(size)
                .is_none_or(|end| end > cfg.block_size)
            {
                break;
            }
            previous = tag;

            if tag.is_ccrc() {
                let mut stored = [0; 4];
                match io.read(None, rcache, cfg.block_size, block, offset + 4, &mut stored) {
                    Ok(()) => {}
                    Err(Error::Corrupt) => break,
                    Err(error) => return Err(error),
                }
                if crc != u32::from_le_bytes(stored) {
                    break;
                }
                previous.0 ^= ((tag.type3() as u32) & 1) << 31;
                *seed = crc32(*seed, &crc.to_le_bytes());
                committed = Some(Directory {
                    pair: [block, pair[(index + 1) % 2]],
                    revision,
                    offset: offset + size,
                    etag: previous.0,
                    count,
                    erased: false,
                    split,
                    tail,
                });
                crc = u32::MAX;
                continue;
            }

            crc = match io.crc(
                None,
                rcache,
                cfg.block_size,
                block,
                offset + 4..offset + size,
                crc,
            ) {
                Ok(value) => value,
                Err(Error::Corrupt) => break,
                Err(error) => return Err(error),
            };

            match (tag.0 & 0x7000_0000) >> 20 {
                0x000 => {
                    if tag.id() >= count {
                        count = tag.id() + 1;
                    }
                }
                0x400 => {
                    let splice = ((tag.0 >> 20) & 0xff) as u8 as i8;
                    count = count.wrapping_add_signed(splice as i16);
                }
                0x600 => {
                    if tag.size() != 8 {
                        return Err(Error::Corrupt);
                    }
                    split = tag.type3() & 1 != 0;
                    let mut raw_tail = [0; 8];
                    match io.read(
                        None,
                        rcache,
                        cfg.block_size,
                        block,
                        offset + 4,
                        &mut raw_tail,
                    ) {
                        Ok(()) => {}
                        Err(Error::Corrupt) => break,
                        Err(error) => return Err(error),
                    }
                    tail = [
                        u32::from_le_bytes(raw_tail[..4].try_into().unwrap()),
                        u32::from_le_bytes(raw_tail[4..].try_into().unwrap()),
                    ];
                }
                _ if tag.type3() == 0x5ff => {
                    let mut raw_crc = [0; 8];
                    match io.read(
                        None,
                        rcache,
                        cfg.block_size,
                        block,
                        offset + 4,
                        &mut raw_crc,
                    ) {
                        Ok(()) => {}
                        Err(Error::Corrupt) => break,
                        Err(error) => return Err(error),
                    }
                    forward_crc = Some((
                        u32::from_le_bytes(raw_crc[..4].try_into().unwrap()) as usize,
                        u32::from_le_bytes(raw_crc[4..].try_into().unwrap()),
                    ));
                }
                _ => {}
            }
        }

        if let Some(mut directory) = committed {
            if may_be_erased && directory.offset % io.geometry.prog_size == 0 {
                if disk_version < 0x0002_0001 {
                    directory.erased = true;
                } else if let Some((size, expected)) = forward_crc {
                    directory.erased = match directory.offset.checked_add(size) {
                        Some(end) => match io.crc(
                            None,
                            rcache,
                            cfg.block_size,
                            block,
                            directory.offset..end,
                            u32::MAX,
                        ) {
                            Ok(actual) => actual == expected,
                            Err(Error::Corrupt) => false,
                            Err(error) => return Err(error),
                        },
                        None => false,
                    };
                }
            }
            return Ok(directory);
        }
    }
    Err(Error::Corrupt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        block_device::MemoryBlockDevice,
        c_port::{
            Geometry,
            commit::{Commit, Source},
        },
        format::LFS_TYPE_SOFTTAIL,
        types::Config,
    };

    fn write_empty_commit(device: &mut MemoryBlockDevice, block: u32, revision: u32) {
        let revision = revision.to_le_bytes();
        let tag = ((0x500u32 << 20) | (0x3ff << 10) | 4) ^ u32::MAX;
        let tag = tag.to_be_bytes();
        let crc = crc32(crc32(u32::MAX, &revision), &tag).to_le_bytes();
        device.prog(block, 0, &revision).unwrap();
        device.prog(block, 4, &tag).unwrap();
        device.prog(block, 8, &crc).unwrap();
    }

    fn fetch_test(device: &mut impl BlockDevice, pair: [u32; 2]) -> Result<Directory> {
        let mut bytes = [0; 16];
        let mut cache = Cache::new(&mut bytes);
        let mut io = BlockIo::new(
            device,
            Geometry {
                read_size: 16,
                prog_size: 16,
                cache_size: 16,
            },
        )?;
        fetch(&mut io, &mut cache, pair, 0x0002_0001, &mut 0)
    }

    #[test]
    fn wraps_revisions_and_falls_back_after_a_bad_crc() {
        let cfg = Config {
            block_size: 512,
            block_count: 2,
        };
        let mut device = MemoryBlockDevice::new_erased(cfg).unwrap();
        write_empty_commit(&mut device, 0, u32::MAX - 1);
        write_empty_commit(&mut device, 1, 1);
        let latest = fetch_test(&mut device, [0, 1]).unwrap();
        assert_eq!(latest.pair, [1, 0]);
        assert_eq!(latest.revision, 1);
        assert_eq!(latest.offset, 12);

        let mut image = device.as_bytes().to_vec();
        image[512 + 8] ^= 1;
        let mut damaged = MemoryBlockDevice::from_bytes(cfg, &image).unwrap();
        let fallback = fetch_test(&mut damaged, [0, 1]).unwrap();
        assert_eq!(fallback.pair, [0, 1]);
        assert_eq!(fallback.revision, u32::MAX - 1);

        image[8] ^= 1;
        let mut damaged = MemoryBlockDevice::from_bytes(cfg, &image).unwrap();
        assert_eq!(fetch_test(&mut damaged, [0, 1]), Err(Error::Corrupt));
        assert_eq!(fetch_test(&mut damaged, [0, 2]), Err(Error::Corrupt));
    }

    struct ReadError;

    impl BlockDevice for ReadError {
        fn config(&self) -> Config {
            Config {
                block_size: 512,
                block_count: 2,
            }
        }

        fn read(&self, _: u32, _: usize, _: &mut [u8]) -> Result<()> {
            Err(Error::Io)
        }

        fn prog(&mut self, _: u32, _: usize, _: &[u8]) -> Result<()> {
            Err(Error::Io)
        }

        fn erase(&mut self, _: u32) -> Result<()> {
            Err(Error::Io)
        }
    }

    #[test]
    fn propagates_read_errors_instead_of_treating_them_as_corruption() {
        assert_eq!(fetch_test(&mut ReadError, [0, 1]), Err(Error::Io));
    }

    #[test]
    fn rejects_commit_with_short_tail_payload() {
        let cfg = Config {
            block_size: 512,
            block_count: 2,
        };
        let mut device = MemoryBlockDevice::new_erased(cfg).unwrap();
        let mut rb = [0; 16];
        let mut pb = [0; 16];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(
            &mut device,
            Geometry {
                read_size: 16,
                prog_size: 16,
                cache_size: 16,
            },
        )
        .unwrap();
        Commit::new_block(&mut io, &mut pcache, &mut rcache, 0, 0, None)
            .unwrap()
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        let first = fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        let mut commit = Commit::append(&io, &pcache, &first, None).unwrap();
        commit
            .attr(
                &mut io,
                &mut pcache,
                &mut rcache,
                Tag::new(LFS_TYPE_SOFTTAIL, 0x3ff, 4).0,
                Source::Memory(&[0; 4]),
            )
            .unwrap();
        commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        assert_eq!(
            fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0),
            Err(Error::Corrupt)
        );
    }
}
