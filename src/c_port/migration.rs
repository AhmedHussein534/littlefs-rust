//! Fail-closed in-place migration of a restricted, consistent v1 filesystem.
//!
//! Every v1 metadata and CTZ block is reserved before allocating replacement
//! directories. The inactive v1 superblock half is the final publication point.
//! Cyclic or multiply referenced directory graphs are not supported.

use alloc::vec::Vec;

use super::{
    BlockIo, Cache,
    commit::{Commit, Source},
    ctz, legacy,
    lifecycle::{self, Limits, Options},
    metadata,
};
use crate::{
    BlockDevice,
    block_device::Bounded,
    format::{
        LFS_NULL, LFS_TYPE_CREATE, LFS_TYPE_CTZSTRUCT, LFS_TYPE_DIR, LFS_TYPE_DIRSTRUCT,
        LFS_TYPE_HARDTAIL, LFS_TYPE_INLINESTRUCT, LFS_TYPE_MOVESTATE, LFS_TYPE_REG,
        LFS_TYPE_SOFTTAIL, LFS_TYPE_SUPERBLOCK, Tag,
    },
    types::{Error, Result},
};

struct Item {
    name: Vec<u8>,
    kind: u8,
    words: [u32; 2],
}

struct Directory {
    old: [u32; 2],
    new: [u32; 2],
    entries: Vec<Item>,
}

struct Segment {
    directory: usize,
    begin: usize,
    end: usize,
    pair: [u32; 2],
    reused: bool,
}

fn same_pair(a: [u32; 2], b: [u32; 2]) -> bool {
    a == b || a == [b[1], b[0]]
}

fn reserve(used: &mut [bool], block: u32) -> Result<()> {
    let slot = used.get_mut(block as usize).ok_or(Error::Corrupt)?;
    if *slot {
        return Err(Error::Corrupt);
    }
    *slot = true;
    Ok(())
}

fn new_vec<T>(count: usize) -> Result<Vec<T>> {
    let mut result = Vec::new();
    result
        .try_reserve_exact(count)
        .map_err(|_| Error::NoMemory)?;
    Ok(result)
}

fn directory_index(dirs: &[Directory], pair: [u32; 2]) -> Result<usize> {
    dirs.iter()
        .position(|dir| same_pair(dir.old, pair))
        .ok_or(Error::Corrupt)
}

fn reserve_file<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    read: &mut Cache<'_>,
    used: &mut [bool],
    head: u32,
    size: u32,
    metadata_used: &[bool],
    visited: &mut [bool],
) -> Result<()> {
    if size == 0 {
        return Ok(());
    }
    let last = ctz::index(io.device.config().block_size, &mut (size - 1))? as usize;
    if last >= used.len() {
        return Err(Error::Corrupt);
    }
    visited.fill(false);
    let mut blocks = new_vec(last + 1)?;
    blocks.resize(last + 1, 0);
    let mut current = head;
    for i in (0..=last).rev() {
        let block = current as usize;
        if block >= used.len() || metadata_used[block] || visited[block] {
            return Err(Error::Corrupt);
        }
        used[block] = true;
        visited[block] = true;
        blocks[i] = current;
        if i > 0 {
            let mut pointer = [0; 4];
            io.read(None, read, 4, current, 0, &mut pointer)?;
            current = u32::from_le_bytes(pointer);
        }
    }
    for i in 1..=last {
        for skip in 1..=i.trailing_zeros() {
            let mut pointer = [0; 4];
            io.read(None, read, 4, blocks[i], 4 * skip as usize, &mut pointer)?;
            if u32::from_le_bytes(pointer) != blocks[i - (1usize << skip)] {
                return Err(Error::Corrupt);
            }
        }
    }
    Ok(())
}

fn check_layout(dirs: &[Directory], limits: Limits) -> Result<()> {
    let mut parents = new_vec(dirs.len())?;
    parents.resize(dirs.len(), None);
    for (index, dir) in dirs.iter().enumerate() {
        let mut previous: Option<&[u8]> = None;
        for item in &dir.entries {
            if item.name.is_empty()
                || item.name.len() > limits.name_max as usize
                || item.name.contains(&0)
                || item.name.contains(&b'/')
                || item.name == b"."
                || item.name == b".."
                || previous.is_some_and(|p| p >= item.name.as_slice())
            {
                return Err(Error::Corrupt);
            }
            previous = Some(&item.name);
            if item.kind == 0x22 {
                let child = directory_index(dirs, item.words)?;
                if child == 0 || parents[child].replace(index).is_some() {
                    return Err(Error::Unsupported);
                }
            } else if item.kind == 0x11 {
                if item.words[1] > limits.file_max {
                    return Err(Error::FileTooLarge);
                }
            } else {
                return Err(Error::Unsupported);
            }
        }
    }
    for start in 1..dirs.len() {
        let mut current = start;
        for _ in 0..dirs.len() {
            match parents[current] {
                Some(parent) => current = parent,
                None => break,
            }
        }
        if parents[current].is_some() {
            return Err(Error::Unsupported);
        }
    }
    Ok(())
}

fn plan_segments(dirs: &[Directory], block_size: usize) -> Result<Vec<Segment>> {
    let capacity = super::file::metadata_capacity(block_size, 4, lifecycle::DISK_VERSION);
    let mut segments = Vec::new();
    for (directory, dir) in dirs.iter().enumerate() {
        let mut begin = 0;
        loop {
            let root = directory == 0 && begin == 0 && segments.is_empty();
            // Every segment reserves room for a tail, even the final one.
            let mut size = 12usize + if root { 44 } else { 0 };
            if size > capacity {
                return Err(Error::NoSpace);
            }
            let mut end = begin;
            while let Some(item) = dir.entries.get(end) {
                let next = size
                    .checked_add(20 + item.name.len())
                    .ok_or(Error::NoSpace)?;
                if next > capacity || end - begin + usize::from(root) >= 0x3fe {
                    break;
                }
                size = next;
                end += 1;
            }
            if end == begin && begin < dir.entries.len() && !root {
                return Err(Error::Unsupported);
            }
            segments.try_reserve(1).map_err(|_| Error::NoMemory)?;
            segments.push(Segment {
                directory,
                begin,
                end,
                pair: [LFS_NULL; 2],
                reused: false,
            });
            if end == dir.entries.len() {
                break;
            }
            begin = end;
        }
    }
    Ok(segments)
}

fn write_directory<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    read: &mut Cache<'_>,
    prog: &mut Cache<'_>,
    dirs: &[Directory],
    segments: &[Segment],
    index: usize,
    target: u32,
    limits: Limits,
    revision: u32,
    blocks: u32,
) -> Result<()> {
    let mut commit = Commit::new_block(io, prog, read, target, revision, None)?;
    let segment = &segments[index];
    if segment.reused && segment.begin == segment.end {
        commit.attr(
            io,
            prog,
            read,
            Tag::new(LFS_TYPE_MOVESTATE, 0x3ff, 12).0,
            Source::Memory(&[0; 12]),
        )?;
    }
    if index == 0 {
        let sb = lifecycle::Superblock {
            version: lifecycle::DISK_VERSION,
            block_size: io.device.config().block_size as u32,
            block_count: blocks,
            limits,
        };
        commit.attr(
            io,
            prog,
            read,
            Tag::new(LFS_TYPE_CREATE, 0, 0).0,
            Source::Memory(&[]),
        )?;
        commit.attr(
            io,
            prog,
            read,
            Tag::new(LFS_TYPE_SUPERBLOCK, 0, 8).0,
            Source::Memory(b"littlefs"),
        )?;
        commit.attr(
            io,
            prog,
            read,
            Tag::new(LFS_TYPE_INLINESTRUCT, 0, 24).0,
            Source::Memory(&sb.encode()),
        )?;
    }
    for (number, item) in dirs[segment.directory].entries[segment.begin..segment.end]
        .iter()
        .enumerate()
    {
        let id = (number + usize::from(index == 0)) as u16;
        let kind = if item.kind == 0x22 {
            LFS_TYPE_DIR
        } else {
            LFS_TYPE_REG
        };
        commit.attr(
            io,
            prog,
            read,
            Tag::new(LFS_TYPE_CREATE, id, 0).0,
            Source::Memory(&[]),
        )?;
        commit.attr(
            io,
            prog,
            read,
            Tag::new(kind, id, item.name.len() as u16).0,
            Source::Memory(&item.name),
        )?;
        if item.kind == 0x22 {
            let pair = dirs[directory_index(dirs, item.words)?].new;
            let mut payload = [0; 8];
            payload[..4].copy_from_slice(&pair[0].to_le_bytes());
            payload[4..].copy_from_slice(&pair[1].to_le_bytes());
            commit.attr(
                io,
                prog,
                read,
                Tag::new(LFS_TYPE_DIRSTRUCT, id, 8).0,
                Source::Memory(&payload),
            )?;
        } else if item.words[1] == 0 {
            commit.attr(
                io,
                prog,
                read,
                Tag::new(LFS_TYPE_INLINESTRUCT, id, 0).0,
                Source::Memory(&[]),
            )?;
        } else {
            let mut payload = [0; 8];
            payload[..4].copy_from_slice(&item.words[0].to_le_bytes());
            payload[4..].copy_from_slice(&item.words[1].to_le_bytes());
            commit.attr(
                io,
                prog,
                read,
                Tag::new(LFS_TYPE_CTZSTRUCT, id, 8).0,
                Source::Memory(&payload),
            )?;
        }
    }
    if let Some(next) = segments.get(index + 1) {
        let mut payload = [0; 8];
        payload[..4].copy_from_slice(&next.pair[0].to_le_bytes());
        payload[4..].copy_from_slice(&next.pair[1].to_le_bytes());
        let tail = if next.directory == segment.directory {
            LFS_TYPE_HARDTAIL
        } else {
            LFS_TYPE_SOFTTAIL
        };
        commit.attr(
            io,
            prog,
            read,
            Tag::new(tail, 0x3ff, 8).0,
            Source::Memory(&payload),
        )?;
    }
    commit.finish(io, prog, read, lifecycle::DISK_VERSION)?;
    Ok(())
}

/// Migrate a supported v1 filesystem in place using v2.1 metadata and its
/// existing CTZ data blocks. All checks and space reservations precede writes.
/// Under space pressure, a directory's inactive v1 half can be used
/// for the new metadata while its active half remains intact. An error can
/// leave unused blocks or inactive legacy halves changed. Probe for v2 before mounting v1
/// or retrying: publication may already have succeeded on a program or sync
/// error, while the stale v1 superblock is still readable. Never write that
/// stale v1 view after v2 publication.
///
/// This restricted implementation rejects cyclic or multiply referenced
/// directories and metadata/data overlap. Additional segments without a
/// reusable legacy pair require two free blocks. The caller must exclusively
/// own the filesystem and discard all old handles and caches on error.
pub fn migrate<D: BlockDevice>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
) -> Result<()> {
    let options = options.normalized();
    if options.disk_version != lifecycle::DISK_VERSION {
        return Err(Error::Unsupported);
    }
    let limits = lifecycle::validate(device, options, read, prog)?;
    let mut rcache = Cache::new(read);
    let mut pcache = Cache::new(prog);
    let mut io = BlockIo::new(device, options.geometry)?;
    match metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        lifecycle::DISK_VERSION,
        &mut 0,
    ) {
        Ok(_) => return Err(Error::AlreadyExists),
        Err(Error::Corrupt) => {}
        Err(error) => return Err(error),
    }
    rcache.drop_contents();
    let sb = legacy::mount(&mut io, &mut rcache)?;
    let superdir = legacy::fetch(&mut io, &mut rcache, [0, 1])?;
    if !same_pair(superdir.tail, sb.root) {
        return Err(Error::Unsupported);
    }
    let target = superdir.pair[1];
    let old_super = superdir.pair[0];
    drop(io);
    rcache.zero();
    let mut bounded = Bounded::new(device, sb.block_count);
    let mut io = BlockIo::new(&mut bounded, options.geometry)?;
    let mut used = new_vec(sb.block_count as usize)?;
    used.resize(sb.block_count as usize, false);
    reserve(&mut used, 0)?;
    reserve(&mut used, 1)?;
    let mut dirs = new_vec(sb.block_count as usize / 2)?;
    let mut pair = sb.root;
    while pair != [LFS_NULL; 2] {
        if dirs.len() >= sb.block_count as usize / 2 {
            return Err(Error::Corrupt);
        }
        let head = pair;
        let mut entries = Vec::new();
        loop {
            reserve(&mut used, pair[0])?;
            reserve(&mut used, pair[1])?;
            let dir = legacy::fetch(&mut io, &mut rcache, pair)?;
            let mut offset = 16;
            while let Some(entry) = legacy::entry(&mut io, &mut rcache, &dir, offset)? {
                if !legacy::entry_visible(&mut io, &mut rcache, &sb, &entry)? {
                    offset = entry.next_offset;
                    continue;
                }
                let mut name = new_vec(entry.name_len as usize)?;
                name.resize(entry.name_len as usize, 0);
                legacy::read_name(&mut io, &mut rcache, &dir, &entry, &mut name)?;
                entries.try_reserve(1).map_err(|_| Error::NoMemory)?;
                entries.push(Item {
                    name,
                    kind: entry.kind & 0x7f,
                    words: entry.words,
                });
                offset = entry.next_offset;
            }
            pair = dir.tail;
            if !dir.split {
                break;
            }
            if pair == [LFS_NULL; 2] {
                return Err(Error::Corrupt);
            }
        }
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        dirs.push(Directory {
            old: head,
            new: [LFS_NULL; 2],
            entries,
        });
    }
    if dirs.is_empty() {
        return Err(Error::Corrupt);
    }
    let mut metadata_used = new_vec(used.len())?;
    metadata_used.extend_from_slice(&used);
    let mut visited = new_vec(used.len())?;
    visited.resize(used.len(), false);
    for dir in &dirs {
        for item in &dir.entries {
            if item.kind == 0x11 {
                reserve_file(
                    &mut io,
                    &mut rcache,
                    &mut used,
                    item.words[0],
                    item.words[1],
                    &metadata_used,
                    &mut visited,
                )?;
            }
        }
    }
    check_layout(&dirs, limits)?;
    let mut segments = plan_segments(&dirs, sb.block_size as usize)?;
    segments[0].pair = [0, 1];
    let reuse = used.iter().filter(|used| !**used).count()
        < segments.len().saturating_sub(1).saturating_mul(2);
    let mut previous_directory = usize::MAX;
    let mut next_legacy = None;
    for index in 1..segments.len() {
        let directory = segments[index].directory;
        if directory != previous_directory {
            previous_directory = directory;
            next_legacy = Some(dirs[directory].old);
        }
        // CREATE, or zero MOVESTATE for an empty segment, leaves the last
        // byte of the first encoded tag at least 0xf3 after a torn program.
        if reuse && sb.block_size < 0x7300_0000 && next_legacy.is_some() {
            let old = legacy::fetch(&mut io, &mut rcache, next_legacy.unwrap())?;
            next_legacy = if old.split { Some(old.tail) } else { None };
            segments[index].pair = [old.pair[1], old.pair[0]];
            segments[index].reused = true;
        } else {
            for block in &mut segments[index].pair {
                let slot = used.iter().position(|used| !used).ok_or(Error::NoSpace)?;
                used[slot] = true;
                *block = slot as u32;
            }
        }
    }
    for index in 0..segments.len() {
        if index == 0 || segments[index - 1].directory != segments[index].directory {
            dirs[segments[index].directory].new = segments[index].pair;
        }
    }
    let mut index = 1;
    while index < segments.len() {
        let inactive = if segments[index].reused {
            Ok(())
        } else {
            io.erase_validate(&mut rcache, segments[index].pair[1])
        };
        let bad_half = match inactive {
            Ok(()) => {
                match write_directory(
                    &mut io,
                    &mut rcache,
                    &mut pcache,
                    &dirs,
                    &segments,
                    index,
                    segments[index].pair[0],
                    limits,
                    1,
                    sb.block_count,
                ) {
                    Ok(()) => match metadata::fetch(
                        &mut io,
                        &mut rcache,
                        segments[index].pair,
                        lifecycle::DISK_VERSION,
                        &mut 0,
                    ) {
                        Ok(dir) if dir.pair[0] == segments[index].pair[0] && dir.revision == 1 => {
                            None
                        }
                        Ok(_) if segments[index].reused => return Err(Error::Unsupported),
                        Ok(_) => Some(0),
                        Err(Error::Corrupt) => Some(0),
                        Err(error) => return Err(error),
                    },
                    Err(Error::Corrupt) => Some(0),
                    Err(error) => return Err(error),
                }
            }
            Err(Error::Corrupt) => Some(1),
            Err(error) => return Err(error),
        };
        if let Some(half) = bad_half {
            // No v2 metadata is published yet. Abandon the bad block and
            // rewrite every segment because directory pointers may change.
            pcache.zero();
            rcache.zero();
            let replacement = used.iter().position(|used| !used).ok_or(Error::NoSpace)?;
            used[replacement] = true;
            segments[index].pair[half] = replacement as u32;
            if segments[index - 1].directory != segments[index].directory {
                dirs[segments[index].directory].new = segments[index].pair;
            }
            index = 1;
        } else {
            index += 1;
        }
    }
    write_directory(
        &mut io,
        &mut rcache,
        &mut pcache,
        &dirs,
        &segments,
        0,
        target,
        limits,
        1,
        sb.block_count,
    )?;
    metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        lifecycle::DISK_VERSION,
        &mut 0,
    )?;
    write_directory(
        &mut io,
        &mut rcache,
        &mut pcache,
        &dirs,
        &segments,
        0,
        old_super,
        limits,
        2,
        sb.block_count,
    )?;
    drop(io);
    lifecycle::mount(&mut bounded, options, read, prog)?;
    Ok(())
}
