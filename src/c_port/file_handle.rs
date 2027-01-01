// Derived from littlefs lfs.c's file operations.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause

//! Bounded, serialized file handles over the low-level file primitives.

use super::{
    BlockIo, Cache,
    allocator::BlockAllocator,
    file::{File, FileConfig, validate_name},
    metadata::{self, Directory, GlobalState},
};
use crate::{
    block_device::BlockDevice,
    format::LFS_TYPE_REG,
    types::{Error, Result},
};
use core::ops::{BitOr, BitOrAssign};

/// C-compatible open flags. Unsupported combinations fail closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenFlags(u32);

impl OpenFlags {
    pub const RDONLY: Self = Self(1);
    pub const WRONLY: Self = Self(2);
    pub const RDWR: Self = Self(3);
    pub const CREATE: Self = Self(0x100);
    pub const EXCL: Self = Self(0x200);
    pub const TRUNC: Self = Self(0x400);
    pub const APPEND: Self = Self(0x800);

    fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    fn readable(self) -> bool {
        self.0 & 1 != 0
    }

    fn writable(self) -> bool {
        self.0 & 2 != 0
    }
}

impl BitOr for OpenFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for OpenFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// One tracker must be shared by all handle opens on a filesystem.
///
/// The mutable borrow allows just one handle at a time. Dropping a dirty
/// handle or a failed publication poisons the tracker; remount/recover before
/// creating a new tracker. Bypassing this API requires external serialization.
#[derive(Default, Debug)]
pub struct HandleTracker {
    poisoned: bool,
}

impl HandleTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekFrom {
    Start,
    Current,
    End,
}

/// Entire file contents are held in caller storage, not a C-sized cache.
///
/// The directory and tracker are exclusively borrowed until close or drop.
/// Other directory snapshots and low-level mutation APIs must not be used
/// concurrently. Dirty drop does not sync; it poisons the tracker.
#[must_use = "call close to publish buffered changes"]
pub struct FileHandle<'a> {
    tracker: &'a mut HandleTracker,
    directory: &'a mut Directory,
    buffer: &'a mut [u8],
    file: File,
    flags: OpenFlags,
    config: FileConfig,
    len: usize,
    pos: u32,
    dirty: bool,
}

impl<'a> FileHandle<'a> {
    /// Open a single name in an unsplit directory. `global` must be the
    /// complete normalized mount-time state, not an individual pair's share.
    /// The caller must additionally ensure mount/recovery and allocator safety,
    /// and that the pair is not any segment of a split directory.
    pub fn open<D: BlockDevice>(
        tracker: &'a mut HandleTracker,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &'a mut Directory,
        global: GlobalState,
        name: &[u8],
        flags: OpenFlags,
        buffer: &'a mut [u8],
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<Self> {
        if tracker.poisoned {
            return Err(Error::Unsupported);
        }
        global.require_no_pending_state()?;
        if flags.0 & 3 == 0
            || flags.0 & !0xf03 != 0
            || (!flags.writable() && flags.0 & (Self::write_flags()) != 0)
            || directory.split
        {
            return Err(Error::Unsupported);
        }
        validate_name(name, config.name_max)?;
        let found = metadata::lookup_name(io, rcache, directory, Some(global), name)?;
        let file = match found.entry_type {
            Some(_) if flags.contains(OpenFlags::EXCL) => return Err(Error::AlreadyExists),
            Some(kind) if kind != LFS_TYPE_REG => return Err(Error::IsDir),
            Some(_) => File::open(io, rcache, directory, Some(global), found.id)?,
            None if !flags.contains(OpenFlags::CREATE) => return Err(Error::NotFound),
            None => {
                let result = File::create(
                    io,
                    pcache,
                    rcache,
                    directory,
                    name,
                    &[],
                    scratch,
                    config,
                    seed,
                    allocate,
                );
                match result {
                    Ok((updated, file)) => {
                        *directory = updated;
                        file
                    }
                    Err(error) => {
                        tracker.poisoned = true;
                        return Err(error);
                    }
                }
            }
        };
        let trunc = flags.contains(OpenFlags::TRUNC);
        let len = if trunc { 0 } else { file.size() as usize };
        if len > config.file_max as usize {
            return Err(Error::FileTooLarge);
        }
        if len > buffer.len() {
            return Err(Error::NoSpace);
        }
        if file.read_at(io, rcache, directory, 0, &mut buffer[..len])? != len {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            tracker,
            directory,
            buffer,
            file,
            flags,
            config,
            len,
            pos: 0,
            dirty: trunc,
        })
    }

    const fn write_flags() -> u32 {
        OpenFlags::CREATE.0 | OpenFlags::TRUNC.0 | OpenFlags::APPEND.0
    }

    pub fn tell(&self) -> u32 {
        self.pos
    }
    pub fn size(&self) -> u32 {
        self.len as u32
    }

    pub fn seek(&mut self, offset: i32, whence: SeekFrom) -> Result<u32> {
        let base = match whence {
            SeekFrom::Start => 0,
            SeekFrom::Current => i64::from(self.pos),
            SeekFrom::End => self.len as i64,
        };
        let next = base + i64::from(offset);
        if next < 0 || next > i64::from(self.config.file_max) {
            return Err(Error::OutOfBounds);
        }
        self.pos = next as u32;
        Ok(self.pos)
    }

    pub fn rewind(&mut self) {
        self.pos = 0;
    }

    pub fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        if !self.flags.readable() {
            return Err(Error::Unsupported);
        }
        let start = self.pos as usize;
        let count = core::cmp::min(out.len(), self.len.saturating_sub(start));
        if count != 0 {
            out[..count].copy_from_slice(&self.buffer[start..start + count]);
            self.pos += count as u32;
        }
        Ok(count)
    }

    pub fn write(&mut self, data: &[u8]) -> Result<usize> {
        if !self.flags.writable() {
            return Err(Error::Unsupported);
        }
        let start = if self.flags.contains(OpenFlags::APPEND) {
            core::cmp::max(self.pos as usize, self.len)
        } else {
            self.pos as usize
        };
        let end = start.checked_add(data.len()).ok_or(Error::FileTooLarge)?;
        if end > self.config.file_max as usize {
            return Err(Error::FileTooLarge);
        }
        if end > self.buffer.len() {
            return Err(Error::NoSpace);
        }
        if start > self.len {
            self.buffer[self.len..start].fill(0);
        }
        self.buffer[start..end].copy_from_slice(data);
        if end > self.len || !data.is_empty() {
            self.dirty = true;
        }
        self.len = core::cmp::max(self.len, end);
        self.pos = end as u32;
        Ok(data.len())
    }

    pub fn truncate(&mut self, size: u32) -> Result<()> {
        if !self.flags.writable() {
            return Err(Error::Unsupported);
        }
        if size > self.config.file_max {
            return Err(Error::FileTooLarge);
        }
        let size = size as usize;
        if size > self.buffer.len() {
            return Err(Error::NoSpace);
        }
        if size > self.len {
            self.buffer[self.len..size].fill(0);
        }
        self.dirty |= size != self.len;
        self.len = size;
        Ok(())
    }

    pub fn sync<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        scratch: &mut [u8],
        seed: u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<()> {
        if self.tracker.poisoned {
            return Err(Error::Unsupported);
        }
        if !self.dirty {
            return Ok(());
        }
        match self.file.replace(
            io,
            pcache,
            rcache,
            self.directory,
            &self.buffer[..self.len],
            scratch,
            self.config,
            seed,
            allocate,
        ) {
            Ok((directory, file)) => {
                *self.directory = directory;
                self.file = file;
                self.dirty = false;
                Ok(())
            }
            Err(error) => {
                self.tracker.poisoned = true;
                Err(error)
            }
        }
    }

    pub fn close<D: BlockDevice>(
        mut self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        scratch: &mut [u8],
        seed: u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<()> {
        self.sync(io, pcache, rcache, scratch, seed, allocate)
    }
}

impl Drop for FileHandle<'_> {
    fn drop(&mut self) {
        if self.dirty {
            self.tracker.poisoned = true;
        }
    }
}
