//! Caller-scratch v1-to-v2 migration without dynamic allocation.
//!
//! Scratch exhaustion returns `NoMemory` before publication. The device must
//! be exclusively owned; after any error, probe v2 before mounting v1 or retrying.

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

const USED: u8 = 1;
const META: u8 = 2;
const VISITED: u8 = 4;

/// Storage for one legacy entry, including its raw name.
#[derive(Clone, Copy)]
pub struct EntrySlot {
    name: [u8; 255],
    len: usize,
    kind: u8,
    words: [u32; 2],
}
impl EntrySlot {
    pub const fn empty() -> Self {
        Self {
            name: [0; 255],
            len: 0,
            kind: 0,
            words: [0; 2],
        }
    }
    fn name(&self) -> &[u8] {
        &self.name[..self.len]
    }
}
impl Default for EntrySlot {
    fn default() -> Self {
        Self::empty()
    }
}

/// Storage for one logical legacy directory.
#[derive(Clone, Copy)]
pub struct DirectorySlot {
    old: [u32; 2],
    new: [u32; 2],
    begin: usize,
    end: usize,
}
impl DirectorySlot {
    pub const fn empty() -> Self {
        Self {
            old: [0; 2],
            new: [0; 2],
            begin: 0,
            end: 0,
        }
    }
}
impl Default for DirectorySlot {
    fn default() -> Self {
        Self::empty()
    }
}

/// Storage for one output metadata segment.
#[derive(Clone, Copy)]
pub struct SegmentSlot {
    directory: usize,
    begin: usize,
    end: usize,
    pair: [u32; 2],
    reused: bool,
}
impl SegmentSlot {
    pub const fn empty() -> Self {
        Self {
            directory: 0,
            begin: 0,
            end: 0,
            pair: [0; 2],
            reused: false,
        }
    }
}
impl Default for SegmentSlot {
    fn default() -> Self {
        Self::empty()
    }
}

/// Caller-owned migration workspace. `blocks` needs one byte per filesystem
/// block; `chain` needs one word per block in the longest file. The other
/// slices must accommodate the logical directories, their entries and output
/// segments. `parents` needs one word per directory. Insufficient capacity is
/// reported before any device writes.
pub struct Scratch<'a> {
    pub blocks: &'a mut [u8],
    pub chain: &'a mut [u32],
    pub parents: &'a mut [usize],
    pub directories: &'a mut [DirectorySlot],
    pub entries: &'a mut [EntrySlot],
    pub segments: &'a mut [SegmentSlot],
}

fn same_pair(a: [u32; 2], b: [u32; 2]) -> bool {
    a == b || a == [b[1], b[0]]
}
fn mark_metadata(blocks: &mut [u8], block: u32) -> Result<()> {
    let value = blocks.get_mut(block as usize).ok_or(Error::Corrupt)?;
    if *value & USED != 0 {
        return Err(Error::Corrupt);
    }
    *value |= USED | META;
    Ok(())
}
fn allocate(blocks: &mut [u8]) -> Result<u32> {
    let i = blocks
        .iter()
        .position(|v| v & USED == 0)
        .ok_or(Error::NoSpace)?;
    blocks[i] |= USED;
    Ok(i as u32)
}
fn directory_index(dirs: &[DirectorySlot], pair: [u32; 2]) -> Result<usize> {
    dirs.iter()
        .position(|dir| same_pair(dir.old, pair))
        .ok_or(Error::Corrupt)
}

fn reserve_file<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    read: &mut Cache<'_>,
    blocks: &mut [u8],
    chain: &mut [u32],
    head: u32,
    size: u32,
) -> Result<()> {
    if size == 0 {
        return Ok(());
    }
    let last = ctz::index(io.device.config().block_size, &mut (size - 1))? as usize;
    if last >= blocks.len() {
        return Err(Error::Corrupt);
    }
    if last >= chain.len() {
        return Err(Error::NoMemory);
    }
    for block in blocks.iter_mut() {
        *block &= !VISITED;
    }
    let mut current = head;
    for i in (0..=last).rev() {
        let value = blocks.get_mut(current as usize).ok_or(Error::Corrupt)?;
        if *value & (META | VISITED) != 0 {
            return Err(Error::Corrupt);
        }
        *value |= USED | VISITED;
        chain[i] = current;
        if i > 0 {
            let mut pointer = [0; 4];
            io.read(None, read, 4, current, 0, &mut pointer)?;
            current = u32::from_le_bytes(pointer);
        }
    }
    for i in 1..=last {
        for skip in 1..=i.trailing_zeros() {
            let mut pointer = [0; 4];
            io.read(None, read, 4, chain[i], 4 * skip as usize, &mut pointer)?;
            if u32::from_le_bytes(pointer) != chain[i - (1usize << skip)] {
                return Err(Error::Corrupt);
            }
        }
    }
    Ok(())
}

fn check_layout(
    dirs: &[DirectorySlot],
    entries: &[EntrySlot],
    parents: &mut [usize],
    limits: Limits,
) -> Result<()> {
    if parents.len() < dirs.len() {
        return Err(Error::NoMemory);
    }
    parents[..dirs.len()].fill(usize::MAX);
    for (index, dir) in dirs.iter().enumerate() {
        let mut previous: Option<&[u8]> = None;
        for entry in &entries[dir.begin..dir.end] {
            let name = entry.name();
            if name.is_empty()
                || name.len() > limits.name_max as usize
                || name.contains(&0)
                || name.contains(&b'/')
                || name == b"."
                || name == b".."
                || previous.is_some_and(|p| p >= name)
            {
                return Err(Error::Corrupt);
            }
            previous = Some(name);
            match entry.kind {
                0x22 => {
                    let child = directory_index(dirs, entry.words)?;
                    if child == 0 || parents[child] != usize::MAX {
                        return Err(Error::Unsupported);
                    }
                    parents[child] = index;
                }
                0x11 => {
                    if entry.words[1] > limits.file_max {
                        return Err(Error::FileTooLarge);
                    }
                }
                _ => return Err(Error::Unsupported),
            }
        }
    }
    for start in 1..dirs.len() {
        let mut current = start;
        for _ in 0..dirs.len() {
            if parents[current] == usize::MAX {
                break;
            }
            current = parents[current];
        }
        if parents[current] != usize::MAX {
            return Err(Error::Unsupported);
        }
    }
    Ok(())
}

fn plan_segments(
    dirs: &[DirectorySlot],
    entries: &[EntrySlot],
    segments: &mut [SegmentSlot],
    block_size: usize,
) -> Result<usize> {
    let capacity = super::file::metadata_capacity(block_size, 4, lifecycle::DISK_VERSION);
    let mut count = 0;
    for (directory, dir) in dirs.iter().enumerate() {
        let mut begin = dir.begin;
        loop {
            let root = directory == 0 && count == 0;
            let mut size = 12usize + if root { 44 } else { 0 };
            if size > capacity {
                return Err(Error::NoSpace);
            }
            let mut end = begin;
            while end < dir.end {
                let next = size
                    .checked_add(20 + entries[end].len)
                    .ok_or(Error::NoSpace)?;
                if next > capacity || end - begin + usize::from(root) >= 0x3fe {
                    break;
                }
                size = next;
                end += 1;
            }
            if end == begin && begin < dir.end && !root {
                return Err(Error::Unsupported);
            }
            let slot = segments.get_mut(count).ok_or(Error::NoMemory)?;
            *slot = SegmentSlot {
                directory,
                begin,
                end,
                pair: [LFS_NULL; 2],
                reused: false,
            };
            count += 1;
            if end == dir.end {
                break;
            }
            begin = end;
        }
    }
    Ok(count)
}

fn write_segment<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    read: &mut Cache<'_>,
    prog: &mut Cache<'_>,
    dirs: &[DirectorySlot],
    entries: &[EntrySlot],
    segments: &[SegmentSlot],
    index: usize,
    target: u32,
    revision: u32,
    limits: Limits,
    block_count: u32,
) -> Result<()> {
    let segment = &segments[index];
    let mut commit = Commit::new_block(io, prog, read, target, revision, None)?;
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
            block_count,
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
    for (number, entry) in entries[segment.begin..segment.end].iter().enumerate() {
        let id = (number + usize::from(index == 0)) as u16;
        let kind = if entry.kind == 0x22 {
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
            Tag::new(kind, id, entry.len as u16).0,
            Source::Memory(entry.name()),
        )?;
        if entry.kind == 0x11 && entry.words[1] == 0 {
            commit.attr(
                io,
                prog,
                read,
                Tag::new(LFS_TYPE_INLINESTRUCT, id, 0).0,
                Source::Memory(&[]),
            )?;
        } else {
            let (kind, words) = if entry.kind == 0x22 {
                (
                    LFS_TYPE_DIRSTRUCT,
                    dirs[directory_index(dirs, entry.words)?].new,
                )
            } else {
                (LFS_TYPE_CTZSTRUCT, entry.words)
            };
            let mut payload = [0; 8];
            payload[..4].copy_from_slice(&words[0].to_le_bytes());
            payload[4..].copy_from_slice(&words[1].to_le_bytes());
            commit.attr(
                io,
                prog,
                read,
                Tag::new(kind, id, 8).0,
                Source::Memory(&payload),
            )?;
        }
    }
    if let Some(next) = segments.get(index + 1) {
        let mut payload = [0; 8];
        payload[..4].copy_from_slice(&next.pair[0].to_le_bytes());
        payload[4..].copy_from_slice(&next.pair[1].to_le_bytes());
        let kind = if next.directory == segment.directory {
            LFS_TYPE_HARDTAIL
        } else {
            LFS_TYPE_SOFTTAIL
        };
        commit.attr(
            io,
            prog,
            read,
            Tag::new(kind, 0x3ff, 8).0,
            Source::Memory(&payload),
        )?;
    }
    commit.finish(io, prog, read, lifecycle::DISK_VERSION)?;
    Ok(())
}

/// Migrate using only caller-provided caches and scratch. V1 split directories,
/// shared CTZ chains, acyclic orphan directories, v2 splitting and allocatable
/// bad-block retries are supported. Under space pressure, directory segments
/// can reuse an inactive legacy metadata half. Cyclic/multiply referenced
/// directories and metadata/data overlap fail closed. As with the allocation-backed variant,
/// fixed superblock failures are not relocatable and the old v1 view may remain
/// readable briefly after v2 publication. Always probe v2 first after an error.
pub fn migrate<D: BlockDevice>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
    scratch: &mut Scratch<'_>,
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
    if scratch.blocks.len() < sb.block_count as usize {
        return Err(Error::NoMemory);
    }
    drop(io);
    rcache.zero();
    let mut bounded = Bounded::new(device, sb.block_count);
    let mut io = BlockIo::new(&mut bounded, options.geometry)?;
    let blocks = &mut scratch.blocks[..sb.block_count as usize];
    blocks.fill(0);
    mark_metadata(blocks, 0)?;
    mark_metadata(blocks, 1)?;
    let mut pair = sb.root;
    let mut directory_count = 0;
    let mut entry_count = 0;
    while pair != [LFS_NULL; 2] {
        if directory_count >= sb.block_count as usize / 2 {
            return Err(Error::Corrupt);
        }
        if directory_count >= scratch.directories.len() {
            return Err(Error::NoMemory);
        }
        let head = pair;
        let begin = entry_count;
        loop {
            mark_metadata(blocks, pair[0])?;
            mark_metadata(blocks, pair[1])?;
            let dir = legacy::fetch(&mut io, &mut rcache, pair)?;
            let mut offset = 16;
            while let Some(entry) = legacy::entry(&mut io, &mut rcache, &dir, offset)? {
                if !legacy::entry_visible(&mut io, &mut rcache, &sb, &entry)? {
                    offset = entry.next_offset;
                    continue;
                }
                let slot = scratch
                    .entries
                    .get_mut(entry_count)
                    .ok_or(Error::NoMemory)?;
                slot.len = entry.name_len as usize;
                slot.kind = entry.kind & 0x7f;
                slot.words = entry.words;
                legacy::read_name(&mut io, &mut rcache, &dir, &entry, &mut slot.name)?;
                entry_count += 1;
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
        scratch.entries[begin..entry_count].sort_unstable_by(|a, b| a.name().cmp(b.name()));
        scratch.directories[directory_count] = DirectorySlot {
            old: head,
            new: [LFS_NULL; 2],
            begin,
            end: entry_count,
        };
        directory_count += 1;
    }
    if directory_count == 0 {
        return Err(Error::Corrupt);
    }
    let dirs = &mut scratch.directories[..directory_count];
    let entries = &scratch.entries[..entry_count];
    for entry in entries {
        if entry.kind == 0x11 {
            reserve_file(
                &mut io,
                &mut rcache,
                blocks,
                scratch.chain,
                entry.words[0],
                entry.words[1],
            )?;
        }
    }
    check_layout(dirs, entries, scratch.parents, limits)?;
    let count = plan_segments(dirs, entries, scratch.segments, sb.block_size as usize)?;
    let segments = &mut scratch.segments[..count];
    segments[0].pair = [0, 1];
    let reuse = blocks.iter().filter(|value| **value & USED == 0).count()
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
                *block = allocate(blocks)?;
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
            Ok(()) => match write_segment(
                &mut io,
                &mut rcache,
                &mut pcache,
                dirs,
                entries,
                segments,
                index,
                segments[index].pair[0],
                1,
                limits,
                sb.block_count,
            ) {
                Ok(()) => match metadata::fetch(
                    &mut io,
                    &mut rcache,
                    segments[index].pair,
                    lifecycle::DISK_VERSION,
                    &mut 0,
                ) {
                    Ok(dir) if dir.pair[0] == segments[index].pair[0] && dir.revision == 1 => None,
                    Ok(_) if segments[index].reused => return Err(Error::Unsupported),
                    Ok(_) => Some(0),
                    Err(Error::Corrupt) => Some(0),
                    Err(error) => return Err(error),
                },
                Err(Error::Corrupt) => Some(0),
                Err(error) => return Err(error),
            },
            Err(Error::Corrupt) => Some(1),
            Err(error) => return Err(error),
        };
        if let Some(half) = bad_half {
            pcache.zero();
            rcache.zero();
            segments[index].pair[half] = allocate(blocks)?;
            if segments[index - 1].directory != segments[index].directory {
                dirs[segments[index].directory].new = segments[index].pair;
            }
            index = 1;
        } else {
            index += 1;
        }
    }
    write_segment(
        &mut io,
        &mut rcache,
        &mut pcache,
        dirs,
        entries,
        segments,
        0,
        target,
        1,
        limits,
        sb.block_count,
    )?;
    metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        lifecycle::DISK_VERSION,
        &mut 0,
    )?;
    write_segment(
        &mut io,
        &mut rcache,
        &mut pcache,
        dirs,
        entries,
        segments,
        0,
        old_super,
        2,
        limits,
        sb.block_count,
    )?;
    drop(io);
    lifecycle::mount(&mut bounded, options, read, prog)?;
    Ok(())
}
