// Derived from littlefs lfs.c's caching block device operations.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// See LICENSE-littlefs for the full license.

//! Experimental, caller-buffered port of littlefs primitives.
//!
//! This is not a filesystem and is not used by the existing mounted backend.
//! Callers provide separate read and program cache buffers.

use core::cmp::{Ordering, min};

use crate::{
    block_device::BlockDevice,
    format::crc32,
    types::{Error, Result},
};

pub mod admin;
pub mod allocator;
pub mod attributes;
pub mod commit;
pub mod config;
pub mod ctz;
pub mod file;
pub mod file_handle;
pub mod legacy;
pub mod lifecycle;
pub mod metadata;
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub mod migration;
pub mod migration_no_alloc;
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub mod mutation;
pub mod namespace;
pub mod open_files;
pub mod read_only;
pub mod recovery;
#[cfg(feature = "std")]
pub mod synchronized;

/// Sentinel for an inline-file program cache, matching littlefs.
pub const BLOCK_INLINE: u32 = u32::MAX - 1;

/// Cache state backed entirely by caller-owned storage.
pub struct Cache<'a> {
    block: Option<u32>,
    off: usize,
    size: usize,
    buffer: &'a mut [u8],
}

impl<'a> Cache<'a> {
    pub fn new(buffer: &'a mut [u8]) -> Self {
        buffer.fill(0xff);
        Self {
            block: None,
            off: 0,
            size: 0,
            buffer,
        }
    }

    pub fn drop_contents(&mut self) {
        self.block = None;
    }

    pub fn zero(&mut self) {
        self.buffer.fill(0xff);
        self.drop_contents();
    }

    pub(crate) fn buffer_mut(&mut self) -> &mut [u8] {
        &mut *self.buffer
    }
}

/// Geometry for the caller-provided littlefs caches.
#[derive(Clone, Copy)]
pub struct Geometry {
    pub read_size: usize,
    pub prog_size: usize,
    pub cache_size: usize,
}

/// Ported cache operations over a borrowed block device.
pub struct BlockIo<'a, D: BlockDevice> {
    device: &'a mut D,
    geometry: Geometry,
}

impl<'a, D: BlockDevice> BlockIo<'a, D> {
    pub fn new(device: &'a mut D, geometry: Geometry) -> Result<Self> {
        let cfg = device.config();
        if cfg.block_size == 0
            || cfg.block_count == 0
            || geometry.read_size == 0
            || geometry.prog_size == 0
            || geometry.cache_size == 0
            || geometry.cache_size % geometry.read_size != 0
            || geometry.cache_size % geometry.prog_size != 0
            || cfg.block_size % geometry.cache_size != 0
        {
            return Err(Error::InvalidConfig);
        }
        Ok(Self { device, geometry })
    }

    fn check_cache(&self, cache: &Cache<'_>) -> Result<()> {
        if cache.buffer.len() == self.geometry.cache_size {
            Ok(())
        } else {
            Err(Error::InvalidConfig)
        }
    }

    fn check_range(&self, block: u32, off: usize, len: usize) -> Result<()> {
        let cfg = self.device.config();
        if block as usize >= cfg.block_count
            || off.checked_add(len).is_none_or(|end| end > cfg.block_size)
        {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Reads through the program and read caches, in that priority order.
    pub fn read(
        &mut self,
        pcache: Option<&Cache<'_>>,
        rcache: &mut Cache<'_>,
        hint: usize,
        block: u32,
        mut off: usize,
        mut out: &mut [u8],
    ) -> Result<()> {
        self.check_cache(rcache)?;
        if let Some(cache) = pcache {
            self.check_cache(cache)?;
        }
        self.check_range(block, off, out.len())?;

        while !out.is_empty() {
            let mut diff = out.len();
            if let Some(cache) = pcache {
                if cache.block == Some(block) && off < cache.off + cache.size {
                    if off >= cache.off {
                        diff = min(diff, cache.size - (off - cache.off));
                        out[..diff].copy_from_slice(
                            &cache.buffer[off - cache.off..off - cache.off + diff],
                        );
                        off += diff;
                        out = &mut out[diff..];
                        continue;
                    }
                    diff = min(diff, cache.off - off);
                }
            }

            if rcache.block == Some(block) && off < rcache.off + rcache.size {
                if off >= rcache.off {
                    diff = min(diff, rcache.size - (off - rcache.off));
                    out[..diff]
                        .copy_from_slice(&rcache.buffer[off - rcache.off..off - rcache.off + diff]);
                    off += diff;
                    out = &mut out[diff..];
                    continue;
                }
                diff = min(diff, rcache.off - off);
            }

            let aligned = diff - diff % self.geometry.read_size;
            if out.len() >= hint && off % self.geometry.read_size == 0 && aligned > 0 {
                self.device.read(block, off, &mut out[..aligned])?;
                off += aligned;
                out = &mut out[aligned..];
                continue;
            }

            let start = off - off % self.geometry.read_size;
            let end = off
                .saturating_add(hint.max(1))
                .min(self.device.config().block_size)
                .div_ceil(self.geometry.read_size)
                * self.geometry.read_size;
            let size = min(
                min(end, self.device.config().block_size) - start,
                self.geometry.cache_size,
            );
            rcache.block = None;
            self.device.read(block, start, &mut rcache.buffer[..size])?;
            rcache.block = Some(block);
            rcache.off = start;
            rcache.size = size;
        }

        Ok(())
    }

    /// Lexicographically compares device data using littlefs's eight-byte scratch.
    pub fn compare(
        &mut self,
        pcache: Option<&Cache<'_>>,
        rcache: &mut Cache<'_>,
        hint: usize,
        block: u32,
        off: usize,
        data: &[u8],
    ) -> Result<Ordering> {
        self.check_range(block, off, data.len())?;
        let mut scratch = [0; 8];
        let mut pos = 0;
        while pos < data.len() {
            let len = min(scratch.len(), data.len() - pos);
            self.read(
                pcache,
                rcache,
                hint.saturating_sub(pos),
                block,
                off + pos,
                &mut scratch[..len],
            )?;
            let result = scratch[..len].cmp(&data[pos..pos + len]);
            if result != Ordering::Equal {
                return Ok(result);
            }
            pos += len;
        }
        Ok(Ordering::Equal)
    }

    /// Updates the littlefs CRC using eight-byte reads.
    pub fn crc(
        &mut self,
        pcache: Option<&Cache<'_>>,
        rcache: &mut Cache<'_>,
        hint: usize,
        block: u32,
        range: core::ops::Range<usize>,
        mut crc: u32,
    ) -> Result<u32> {
        self.crc_update(pcache, rcache, hint, block, range, &mut crc)?;
        Ok(crc)
    }

    /// Updates the CRC in place, retaining completed chunks if a read fails.
    pub fn crc_update(
        &mut self,
        pcache: Option<&Cache<'_>>,
        rcache: &mut Cache<'_>,
        hint: usize,
        block: u32,
        range: core::ops::Range<usize>,
        crc: &mut u32,
    ) -> Result<()> {
        let off = range.start;
        let size = range.end.checked_sub(off).ok_or(Error::Corrupt)?;
        self.check_range(block, off, size)?;
        let mut scratch = [0; 8];
        let mut pos = 0;
        while pos < size {
            let len = min(scratch.len(), size - pos);
            self.read(
                pcache,
                rcache,
                hint.saturating_sub(pos),
                block,
                off + pos,
                &mut scratch[..len],
            )?;
            *crc = crc32(*crc, &scratch[..len]);
            pos += len;
        }
        Ok(())
    }

    /// Programs bytes into the cache, flushing when the cache becomes full.
    pub fn prog(
        &mut self,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        validate: bool,
        block: u32,
        mut off: usize,
        mut data: &[u8],
    ) -> Result<()> {
        self.check_cache(pcache)?;
        self.check_cache(rcache)?;
        if block == BLOCK_INLINE {
            if off
                .checked_add(data.len())
                .is_none_or(|end| end > self.device.config().block_size)
            {
                return Err(Error::Corrupt);
            }
        } else {
            self.check_range(block, off, data.len())?;
        }
        while !data.is_empty() {
            if pcache.block == Some(block)
                && off >= pcache.off
                && off - pcache.off < self.geometry.cache_size
            {
                let start = off - pcache.off;
                let len = min(data.len(), self.geometry.cache_size - start);
                pcache.buffer[start..start + len].copy_from_slice(&data[..len]);
                off += len;
                data = &data[len..];
                pcache.size = pcache.size.max(off - pcache.off);
                if pcache.size == self.geometry.cache_size {
                    self.flush(pcache, rcache, validate)?;
                }
                continue;
            }
            if pcache.block.is_some() {
                return Err(Error::InvalidConfig);
            }
            pcache.block = Some(block);
            pcache.off = off - off % self.geometry.prog_size;
            pcache.size = 0;
        }
        Ok(())
    }

    /// Flushes the program cache and optionally validates the programmed bytes.
    pub fn flush(
        &mut self,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        validate: bool,
    ) -> Result<()> {
        self.check_cache(pcache)?;
        self.check_cache(rcache)?;
        if let Some(block) = pcache.block {
            if block == BLOCK_INLINE {
                return Ok(());
            }
            let size = pcache.size.div_ceil(self.geometry.prog_size) * self.geometry.prog_size;
            self.check_range(block, pcache.off, size)?;
            self.device
                .prog(block, pcache.off, &pcache.buffer[..size])?;
            if validate {
                rcache.drop_contents();
                if self.compare(
                    None,
                    rcache,
                    size,
                    block,
                    pcache.off,
                    &pcache.buffer[..size],
                )? != Ordering::Equal
                {
                    return Err(Error::Corrupt);
                }
            }
            pcache.zero();
        }
        Ok(())
    }

    pub fn sync(
        &mut self,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        validate: bool,
    ) -> Result<()> {
        rcache.drop_contents();
        self.flush(pcache, rcache, validate)?;
        self.device.sync()
    }

    pub fn erase(&mut self, block: u32) -> Result<()> {
        self.check_range(block, 0, self.device.config().block_size)?;
        self.device.erase(block)
    }

    /// Erases a block and verifies that every byte reads back as erased.
    ///
    /// This detects devices that report success after a partial or corrupt
    /// erase. Retrying safely additionally requires transaction-local allocation
    /// tracking; callers without it must abandon the mutation after an error.
    pub fn erase_validate(&mut self, rcache: &mut Cache<'_>, block: u32) -> Result<()> {
        self.check_cache(rcache)?;
        self.check_range(block, 0, self.device.config().block_size)?;
        rcache.drop_contents();
        self.device.erase(block)?;

        let block_size = self.device.config().block_size;
        let chunk_size = self.geometry.cache_size;
        let mut off = 0;
        while off < block_size {
            let len = min(chunk_size, block_size - off);
            self.device.read(block, off, &mut rcache.buffer[..len])?;
            if rcache.buffer[..len].iter().any(|byte| *byte != 0xff) {
                rcache.drop_contents();
                return Err(Error::Corrupt);
            }
            off += len;
        }
        rcache.drop_contents();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{block_device::MemoryBlockDevice, types::Config};
    use alloc::vec::Vec;
    use core::cell::Cell;

    struct Device {
        inner: MemoryBlockDevice,
        writes: Vec<(u32, usize, usize)>,
        fail_read: Cell<bool>,
        corrupt_write: bool,
        corrupt_erase: bool,
        syncs: usize,
    }

    impl Device {
        fn new() -> Self {
            Self {
                inner: MemoryBlockDevice::new_erased(Config {
                    block_size: 4096,
                    block_count: 4,
                })
                .unwrap(),
                writes: Vec::new(),
                fail_read: Cell::new(false),
                corrupt_write: false,
                corrupt_erase: false,
                syncs: 0,
            }
        }
    }

    impl BlockDevice for Device {
        fn config(&self) -> Config {
            self.inner.config()
        }

        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
            if self.fail_read.replace(false) {
                out.fill(0);
                return Err(Error::Io);
            }
            self.inner.read(block, off, out)
        }

        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()> {
            self.writes.push((block, off, data.len()));
            self.inner.prog(block, off, data)?;
            if self.corrupt_write {
                self.inner.prog(block, off, &[0])?;
            }
            Ok(())
        }

        fn erase(&mut self, block: u32) -> Result<()> {
            self.inner.erase(block)?;
            if self.corrupt_erase {
                self.inner.prog(block, 0, &[0])?;
            }
            Ok(())
        }

        fn sync(&mut self) -> Result<()> {
            self.syncs += 1;
            Ok(())
        }
    }

    fn geometry() -> Geometry {
        Geometry {
            read_size: 16,
            prog_size: 16,
            cache_size: 128,
        }
    }

    #[test]
    fn read_only_device_rejects_writes_without_touching_storage() {
        let mut device = Device::new();
        device.inner.prog(0, 0, &[0x5a]).unwrap();
        let mut view = crate::c_port::read_only::ReadOnly::new(&device);
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut rcache = Cache::new(&mut read);
        let mut pcache = Cache::new(&mut program);
        let mut io = BlockIo::new(&mut view, geometry()).unwrap();
        let mut byte = [0];
        io.read(None, &mut rcache, 1, 0, 0, &mut byte).unwrap();
        assert_eq!(byte, [0x5a]);
        assert_eq!(io.erase(0), Err(Error::Unsupported));
        io.prog(&mut pcache, &mut rcache, false, 0, 1, &[0])
            .unwrap();
        assert_eq!(
            io.flush(&mut pcache, &mut rcache, false),
            Err(Error::Unsupported)
        );
        drop(io);
        assert_eq!(&device.inner.as_bytes()[..2], &[0x5a, 0xff]);
        assert!(device.writes.is_empty());
    }

    #[test]
    fn pending_program_overlays_read_cache_and_sync_pads() {
        let mut device = Device::new();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();

        let mut bytes = [0; 16];
        io.read(None, &mut rcache, 128, 0, 0, &mut bytes).unwrap();
        assert_eq!(bytes, [0xff; 16]);
        io.prog(&mut pcache, &mut rcache, true, 0, 4, &[0xa5; 3])
            .unwrap();
        io.read(Some(&pcache), &mut rcache, 128, 0, 0, &mut bytes)
            .unwrap();
        assert_eq!(&bytes[..7], &[0xff, 0xff, 0xff, 0xff, 0xa5, 0xa5, 0xa5]);
        assert_eq!(&bytes[7..], &[0xff; 9]);
        io.sync(&mut pcache, &mut rcache, true).unwrap();
        io.read(None, &mut rcache, 128, 0, 0, &mut bytes).unwrap();
        assert_eq!(&bytes[4..7], &[0xa5; 3]);
        assert_eq!(device.writes, [(0, 0, 16)]);
        assert_eq!(device.syncs, 1);
    }

    #[test]
    fn full_cache_flushes_and_next_cache_is_aligned() {
        let mut device = Device::new();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        io.prog(&mut pcache, &mut rcache, true, 1, 0, &[0x5a; 140])
            .unwrap();
        io.sync(&mut pcache, &mut rcache, true).unwrap();
        assert_eq!(device.writes, [(1, 0, 128), (1, 128, 16)]);
        assert_eq!(&device.inner.as_bytes()[4096..4096 + 140], &[0x5a; 140]);
    }

    #[test]
    fn compare_crc_and_read_failure() {
        let mut device = Device::new();
        device.inner.prog(0, 0, b"littlefs").unwrap();
        let mut read_buffer = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut bytes = [0; 8];
        io.read(None, &mut rcache, 128, 0, 0, &mut bytes).unwrap();
        io.device.fail_read.set(true);
        assert_eq!(
            io.read(None, &mut rcache, 128, 1, 0, &mut bytes),
            Err(Error::Io)
        );
        io.read(None, &mut rcache, 128, 0, 0, &mut bytes).unwrap();
        assert_eq!(&bytes, b"littlefs");
        assert_eq!(
            io.crc(None, &mut rcache, 8, 0, 0..8, 0xffff_ffff),
            Ok(0x5a11_385b)
        );
        assert_eq!(
            io.compare(None, &mut rcache, 8, 0, 0, b"littlefs"),
            Ok(Ordering::Equal)
        );
        assert_eq!(
            io.compare(None, &mut rcache, 8, 0, 0, b"littleft"),
            Ok(Ordering::Less)
        );
        assert_eq!(
            io.read(None, &mut rcache, 1, 4, 0, &mut bytes),
            Err(Error::Corrupt)
        );
    }

    #[test]
    fn validation_detects_bad_program_and_keeps_cache() {
        let mut device = Device::new();
        device.corrupt_write = true;
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        io.prog(&mut pcache, &mut rcache, true, 0, 0, &[0x5a])
            .unwrap();
        assert_eq!(
            io.flush(&mut pcache, &mut rcache, true),
            Err(Error::Corrupt)
        );
        let mut byte = [0];
        io.read(Some(&pcache), &mut rcache, 1, 0, 0, &mut byte)
            .unwrap();
        assert_eq!(byte, [0x5a]);
    }

    #[test]
    fn validated_erase_detects_corruption_and_invalidates_read_cache() {
        let mut device = Device::new();
        let mut read_buffer = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();

        io.erase_validate(&mut rcache, 0).unwrap();
        assert_eq!(rcache.block, None);

        io.device.corrupt_erase = true;
        assert_eq!(io.erase_validate(&mut rcache, 1), Err(Error::Corrupt));
        assert_eq!(rcache.block, None);
    }

    #[test]
    fn ctz_write_detects_corrupt_program_without_retrying_the_block() {
        let mut device = Device::new();
        device.corrupt_write = true;
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();

        assert_eq!(
            ctz::write_new(&mut io, &mut pcache, &mut rcache, &[0x5a; 300], || Ok(1)),
            Err(Error::Corrupt)
        );
    }

    #[test]
    fn ctz_write_detects_corrupt_erase_without_retrying_the_block() {
        let mut device = Device::new();
        device.corrupt_erase = true;
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut allocations = 0;

        assert_eq!(
            ctz::write_new(&mut io, &mut pcache, &mut rcache, &[0x5a; 300], || {
                allocations += 1;
                Ok(1)
            }),
            Err(Error::Corrupt)
        );
        assert_eq!(allocations, 1);
    }

    #[test]
    fn unaligned_program_cache_does_not_stall_aligned_read() {
        let mut device = Device::new();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(
            &mut device,
            Geometry {
                read_size: 128,
                ..geometry()
            },
        )
        .unwrap();
        io.prog(&mut pcache, &mut rcache, false, 0, 16, &[0x5a; 4])
            .unwrap();
        let mut data = [0; 32];
        io.read(Some(&pcache), &mut rcache, 0, 0, 0, &mut data)
            .unwrap();
        assert_eq!(&data[16..20], &[0x5a; 4]);
        assert!(data[..16].iter().all(|byte| *byte == 0xff));
        assert!(data[20..].iter().all(|byte| *byte == 0xff));
    }
}
