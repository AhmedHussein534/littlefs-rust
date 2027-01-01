// Derived from the littlefs v2.9 lfs1 migration reader.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// See LICENSE-littlefs for the full license.

//! Read-only v1 metadata inspection. This is not a migration implementation.
//!
//! Entries are raw on-disk records: moved entries are not resolved, split
//! directories are not followed automatically, and file contents are not read.
//! These APIs do not identify free blocks or establish that a filesystem is
//! safe to modify. `fetch` bounds pairs by physical capacity, so callers must
//! also reject pairs outside the block count returned by `mount`.

use super::{BlockIo, Cache};
use crate::{
    BlockDevice,
    types::{Error, Result},
};

const HEADER_SIZE: usize = 16;
const ENTRY_HEADER_SIZE: usize = 12;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Directory {
    /// Validated pair, with the selected block first.
    pub pair: [u32; 2],
    pub revision: u32,
    /// Committed size including the header and CRC.
    pub size: usize,
    pub split: bool,
    pub tail: [u32; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Superblock {
    pub root: [u32; 2],
    pub block_size: u32,
    pub block_count: u32,
    pub version: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// Raw type, including the v1 pending-move bit.
    pub kind: u8,
    pub extra_len: u8,
    pub attr_len: u8,
    pub name_len: u8,
    /// File head/size or directory pair, depending on `kind`.
    pub words: [u32; 2],
    pub name_offset: usize,
    pub next_offset: usize,
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn valid_pair(pair: [u32; 2], count: usize) -> bool {
    pair[0] != pair[1] && pair.iter().all(|&b| (b as usize) < count)
}

/// Fetch a v1 metadata pair, validating CRC and comparing wrapping revisions.
/// Corrupt individual blocks are skipped; other device errors are propagated.
pub fn fetch<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    pair: [u32; 2],
) -> Result<Directory> {
    let cfg = io.device.config();
    if !valid_pair(pair, cfg.block_count) {
        return Err(Error::Corrupt);
    }
    let mut selected: Option<Directory> = None;
    for i in 0..2 {
        let mut header = [0; HEADER_SIZE];
        match io.read(None, cache, HEADER_SIZE, pair[i], 0, &mut header) {
            Ok(()) => {}
            Err(Error::Corrupt) => continue,
            Err(err) => return Err(err),
        }
        let revision = word(&header, 0);
        if selected.is_some_and(|d| (revision.wrapping_sub(d.revision) as i32) < 0) {
            continue;
        }
        let size_word = word(&header, 4);
        let size = (size_word & 0x7fff_ffff) as usize;
        if size < HEADER_SIZE + 4 || size > cfg.block_size {
            continue;
        }
        let mut crc = u32::MAX;
        match io.crc_update(None, cache, size, pair[i], 0..size, &mut crc) {
            Ok(()) => {}
            Err(Error::Corrupt) => continue,
            Err(err) => return Err(err),
        }
        if crc != 0 {
            continue;
        }
        selected = Some(Directory {
            pair: [pair[i], pair[1 - i]],
            revision,
            size,
            split: size_word >> 31 != 0,
            tail: [word(&header, 8), word(&header, 12)],
        });
    }
    selected.ok_or(Error::Corrupt)
}

/// Inspect the v1 superblock at pair `[0, 1]`. Physical capacity is checked
/// independently of the size recorded by the v1 filesystem.
pub fn mount<D: BlockDevice>(io: &mut BlockIo<'_, D>, cache: &mut Cache<'_>) -> Result<Superblock> {
    let dir = fetch(io, cache, [0, 1])?;
    if dir.size < HEADER_SIZE + 32 + 4 {
        return Err(Error::Corrupt);
    }
    let mut bytes = [0; 32];
    io.read(
        None,
        cache,
        bytes.len(),
        dir.pair[0],
        HEADER_SIZE,
        &mut bytes,
    )?;
    if &bytes[24..32] != b"littlefs" {
        return Err(Error::Corrupt);
    }
    let sb = Superblock {
        root: [word(&bytes, 4), word(&bytes, 8)],
        block_size: word(&bytes, 12),
        block_count: word(&bytes, 16),
        version: word(&bytes, 20),
    };
    let cfg = io.device.config();
    if sb.version >> 16 != 1
        || sb.version > 0x0001_0001
        || sb.block_size as usize != cfg.block_size
        || sb.block_count < 2
        || sb.block_count as usize > cfg.block_count
    {
        return Err(Error::InvalidConfig);
    }
    if !valid_pair(sb.root, sb.block_count as usize) {
        return Err(Error::Corrupt);
    }
    Ok(sb)
}

/// Return a raw entry from one pair without following its split tail. Start at
/// offset 16 and pass each returned `next_offset` to read successive entries.
/// Names and attributes remain on disk; `read_name` copies a selected name.
pub fn entry<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    dir: &Directory,
    offset: usize,
) -> Result<Option<Entry>> {
    let end = dir.size.checked_sub(4).ok_or(Error::Corrupt)?;
    if offset == end {
        return Ok(None);
    }
    if offset < HEADER_SIZE
        || offset
            .checked_add(ENTRY_HEADER_SIZE)
            .is_none_or(|n| n > end)
    {
        return Err(Error::Corrupt);
    }
    let mut bytes = [0; ENTRY_HEADER_SIZE];
    io.read(None, cache, bytes.len(), dir.pair[0], offset, &mut bytes)?;
    if bytes[1] < 8 {
        return Err(Error::Corrupt);
    }
    let name_offset = offset + 4 + bytes[1] as usize + bytes[2] as usize;
    let next_offset = name_offset + bytes[3] as usize;
    if next_offset > end {
        return Err(Error::Corrupt);
    }
    Ok(Some(Entry {
        kind: bytes[0],
        extra_len: bytes[1],
        attr_len: bytes[2],
        name_len: bytes[3],
        words: [word(&bytes, 4), word(&bytes, 8)],
        name_offset,
        next_offset,
    }))
}

/// Copy a raw entry name into a caller-owned buffer.
pub fn read_name<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    dir: &Directory,
    entry: &Entry,
    buffer: &mut [u8],
) -> Result<usize> {
    let len = entry.name_len as usize;
    if buffer.len() < len {
        return Err(Error::NoMemory);
    }
    if entry.name_offset < HEADER_SIZE
        || entry.name_offset.checked_add(len) != Some(entry.next_offset)
        || entry.next_offset > dir.size.checked_sub(4).ok_or(Error::Corrupt)?
    {
        return Err(Error::Corrupt);
    }
    io.read(
        None,
        cache,
        len,
        dir.pair[0],
        entry.name_offset,
        &mut buffer[..len],
    )?;
    Ok(len)
}
