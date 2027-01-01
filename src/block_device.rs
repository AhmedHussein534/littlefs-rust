#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
use alloc::{boxed::Box, vec::Vec};

use crate::types::{Config, Error, Result};

#[cfg(feature = "std")]
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    sync::Mutex,
};

/// Minimal synchronous block-device interface for littlefs experiments.
///
/// The trait deliberately mirrors littlefs's block-level vocabulary instead of
/// exposing a raw byte slice. `read` and `prog` operate inside one logical
/// block, `erase` resets an entire block, and `sync` gives later writable
/// backends a place to flush durable state.
pub trait BlockDevice {
    fn config(&self) -> Config;

    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()>;

    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()>;

    fn erase(&mut self, block: u32) -> Result<()>;

    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

pub use crate::c_port::read_only::ReadOnly;

/// Exclusive device view limited to a validated filesystem block count.
/// Drop this view and remount after growth before using the new blocks.
pub struct Bounded<'a, D: BlockDevice> {
    device: &'a mut D,
    block_count: usize,
}

impl<'a, D: BlockDevice> Bounded<'a, D> {
    pub(crate) fn new(device: &'a mut D, block_count: u32) -> Self {
        Self {
            device,
            block_count: block_count as usize,
        }
    }
}

impl<D: BlockDevice> BlockDevice for Bounded<'_, D> {
    fn config(&self) -> Config {
        let mut config = self.device.config();
        config.block_count = self.block_count;
        config
    }

    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
        if block as usize >= self.block_count {
            return Err(Error::OutOfBounds);
        }
        self.device.read(block, off, out)
    }

    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()> {
        if block as usize >= self.block_count {
            return Err(Error::OutOfBounds);
        }
        self.device.prog(block, off, data)
    }

    fn erase(&mut self, block: u32) -> Result<()> {
        if block as usize >= self.block_count {
            return Err(Error::OutOfBounds);
        }
        self.device.erase(block)
    }

    fn sync(&mut self) -> Result<()> {
        self.device.sync()
    }
}

/// NOR-flash device backed by an existing, caller-owned image.
///
/// Construction preserves the image, so callers may mount existing data or
/// initialize an erased image themselves. Programming applies bitwise AND.
pub struct SliceBlockDevice<'a> {
    cfg: Config,
    storage: &'a mut [u8],
}

impl<'a> SliceBlockDevice<'a> {
    pub fn new(cfg: Config, storage: &'a mut [u8]) -> Result<Self> {
        if image_len(cfg)? != storage.len() {
            return Err(Error::InvalidConfig);
        }
        Ok(Self { cfg, storage })
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.storage
    }

    fn block_range(&self, block: u32, off: usize, len: usize) -> Result<core::ops::Range<usize>> {
        if block as usize >= self.cfg.block_count
            || off
                .checked_add(len)
                .filter(|&end| end <= self.cfg.block_size)
                .is_none()
        {
            return Err(Error::OutOfBounds);
        }
        let start = (block as usize)
            .checked_mul(self.cfg.block_size)
            .and_then(|base| base.checked_add(off))
            .ok_or(Error::OutOfBounds)?;
        let end = start.checked_add(len).ok_or(Error::OutOfBounds)?;
        Ok(start..end)
    }
}

impl BlockDevice for SliceBlockDevice<'_> {
    fn config(&self) -> Config {
        self.cfg
    }

    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
        let range = self.block_range(block, off, out.len())?;
        out.copy_from_slice(&self.storage[range]);
        Ok(())
    }

    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()> {
        let range = self.block_range(block, off, data.len())?;
        for (dst, src) in self.storage[range].iter_mut().zip(data) {
            *dst &= *src;
        }
        Ok(())
    }

    fn erase(&mut self, block: u32) -> Result<()> {
        let range = self.block_range(block, 0, self.cfg.block_size)?;
        self.storage[range].fill(0xff);
        Ok(())
    }
}

/// In-memory NOR-flash block device used by tests and early integrations.
///
/// Blocks start erased to `0xff`. Programming uses `old & new`, so accidental
/// attempts to turn a programmed zero bit back into one are visible in the
/// stored bytes just as they would be on NOR flash. This is intentionally a
/// real block device implementation for tests, not a mock of filesystem
/// behavior.
#[derive(Debug, Clone)]
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub struct MemoryBlockDevice {
    cfg: Config,
    storage: Vec<u8>,
}

/// File-backed block device for black-box tests and desktop experiments.
///
/// This backend performs direct local-file reads and writes. `sync` forwards to
/// the host file's data-sync operation so file-handle flush/sync tests exercise
/// a real backend boundary. Like `MemoryBlockDevice`, `prog` preserves NOR
/// semantics by reading the current bytes, applying `old & new`, and writing
/// the result back to the file.
#[cfg(feature = "std")]
#[derive(Debug)]
pub struct FileBlockDevice {
    cfg: Config,
    file: Mutex<File>,
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl MemoryBlockDevice {
    pub fn new_erased(cfg: Config) -> Result<Self> {
        let len = image_len(cfg)?;
        Ok(Self {
            cfg,
            storage: alloc::vec![0xff; len],
        })
    }

    pub fn from_bytes(cfg: Config, bytes: &[u8]) -> Result<Self> {
        let len = image_len(cfg)?;
        if bytes.len() != len {
            return Err(Error::InvalidConfig);
        }
        Ok(Self {
            cfg,
            storage: bytes.to_vec(),
        })
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.storage
    }

    fn block_range(&self, block: u32, off: usize, len: usize) -> Result<core::ops::Range<usize>> {
        let block = block as usize;
        if block >= self.cfg.block_count {
            return Err(Error::OutOfBounds);
        }
        let end_off = off.checked_add(len).ok_or(Error::OutOfBounds)?;
        if end_off > self.cfg.block_size {
            return Err(Error::OutOfBounds);
        }
        let start = block
            .checked_mul(self.cfg.block_size)
            .and_then(|base| base.checked_add(off))
            .ok_or(Error::OutOfBounds)?;
        let end = start.checked_add(len).ok_or(Error::OutOfBounds)?;
        Ok(start..end)
    }
}

#[cfg(feature = "std")]
impl FileBlockDevice {
    pub fn create_erased<P: AsRef<Path>>(path: P, cfg: Config) -> Result<Self> {
        let len = image_len(cfg)?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(|_| Error::Io)?;

        let erased = alloc::vec![0xff; cfg.block_size];
        for _ in 0..cfg.block_count {
            file.write_all(&erased).map_err(|_| Error::Io)?;
        }
        file.set_len(len as u64).map_err(|_| Error::Io)?;
        Ok(Self {
            cfg,
            file: Mutex::new(file),
        })
    }

    pub fn open<P: AsRef<Path>>(path: P, cfg: Config) -> Result<Self> {
        let len = image_len(cfg)? as u64;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|_| Error::Io)?;
        if file.metadata().map_err(|_| Error::Io)?.len() != len {
            return Err(Error::InvalidConfig);
        }
        Ok(Self {
            cfg,
            file: Mutex::new(file),
        })
    }

    pub fn from_bytes<P: AsRef<Path>>(path: P, cfg: Config, bytes: &[u8]) -> Result<Self> {
        let len = image_len(cfg)?;
        if bytes.len() != len {
            return Err(Error::InvalidConfig);
        }

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(|_| Error::Io)?;
        file.write_all(bytes).map_err(|_| Error::Io)?;
        Ok(Self {
            cfg,
            file: Mutex::new(file),
        })
    }

    fn block_range(&self, block: u32, off: usize, len: usize) -> Result<core::ops::Range<usize>> {
        let block = block as usize;
        if block >= self.cfg.block_count {
            return Err(Error::OutOfBounds);
        }
        let end_off = off.checked_add(len).ok_or(Error::OutOfBounds)?;
        if end_off > self.cfg.block_size {
            return Err(Error::OutOfBounds);
        }
        let start = block
            .checked_mul(self.cfg.block_size)
            .and_then(|base| base.checked_add(off))
            .ok_or(Error::OutOfBounds)?;
        let end = start.checked_add(len).ok_or(Error::OutOfBounds)?;
        Ok(start..end)
    }
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl BlockDevice for MemoryBlockDevice {
    fn config(&self) -> Config {
        self.cfg
    }

    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
        let range = self.block_range(block, off, out.len())?;
        out.copy_from_slice(&self.storage[range]);
        Ok(())
    }

    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()> {
        let range = self.block_range(block, off, data.len())?;
        for (dst, src) in self.storage[range].iter_mut().zip(data) {
            *dst &= *src;
        }
        Ok(())
    }

    fn erase(&mut self, block: u32) -> Result<()> {
        let range = self.block_range(block, 0, self.cfg.block_size)?;
        self.storage[range].fill(0xff);
        Ok(())
    }
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl<D: BlockDevice + ?Sized> BlockDevice for Box<D> {
    fn config(&self) -> Config {
        (**self).config()
    }

    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
        (**self).read(block, off, out)
    }

    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()> {
        (**self).prog(block, off, data)
    }

    fn erase(&mut self, block: u32) -> Result<()> {
        (**self).erase(block)
    }

    fn sync(&mut self) -> Result<()> {
        (**self).sync()
    }
}

#[cfg(feature = "std")]
impl BlockDevice for FileBlockDevice {
    fn config(&self) -> Config {
        self.cfg
    }

    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
        let range = self.block_range(block, off, out.len())?;
        let mut file = self.file.lock().map_err(|_| Error::Io)?;
        file.seek(SeekFrom::Start(range.start as u64))
            .map_err(|_| Error::Io)?;
        file.read_exact(out).map_err(|_| Error::Io)
    }

    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()> {
        let range = self.block_range(block, off, data.len())?;
        let mut file = self.file.lock().map_err(|_| Error::Io)?;
        let chunk_size = self.cfg.cache_size();
        let mut old = alloc::vec![0xff; chunk_size];
        let mut copied = 0usize;
        while copied < data.len() {
            let n = core::cmp::min(chunk_size, data.len() - copied);
            let file_off = range.start + copied;
            file.seek(SeekFrom::Start(file_off as u64))
                .map_err(|_| Error::Io)?;
            file.read_exact(&mut old[..n]).map_err(|_| Error::Io)?;
            for (dst, src) in old[..n].iter_mut().zip(&data[copied..copied + n]) {
                *dst &= *src;
            }
            file.seek(SeekFrom::Start(file_off as u64))
                .map_err(|_| Error::Io)?;
            file.write_all(&old[..n]).map_err(|_| Error::Io)?;
            copied += n;
        }
        Ok(())
    }

    fn erase(&mut self, block: u32) -> Result<()> {
        let range = self.block_range(block, 0, self.cfg.block_size)?;
        let mut file = self.file.lock().map_err(|_| Error::Io)?;
        let chunk_size = self.cfg.cache_size();
        let erased = alloc::vec![0xff; chunk_size];
        let mut copied = 0usize;
        while copied < self.cfg.block_size {
            let n = core::cmp::min(chunk_size, self.cfg.block_size - copied);
            file.seek(SeekFrom::Start((range.start + copied) as u64))
                .map_err(|_| Error::Io)?;
            file.write_all(&erased[..n]).map_err(|_| Error::Io)?;
            copied += n;
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        let file = self.file.lock().map_err(|_| Error::Io)?;
        file.sync_data().map_err(|_| Error::Io)
    }
}

fn image_len(cfg: Config) -> Result<usize> {
    if cfg.block_size == 0 || cfg.block_count == 0 {
        return Err(Error::InvalidConfig);
    }
    cfg.block_size
        .checked_mul(cfg.block_count)
        .ok_or(Error::InvalidConfig)
}
