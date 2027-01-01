// Derived from littlefs v2.9 lfs_init configuration checks.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause

//! Configuration checks for callers building filesystem-level state.
//!
//! This does not mount a filesystem or reconcile limits with a superblock.

use super::{Cache, Geometry, allocator::Lookahead, file::FileConfig};
use crate::types::{Config, Error, Result};

/// Default compile-time limits of the C v2.9 implementation.
pub const NAME_MAX: u32 = 255;
pub const FILE_MAX: u32 = 0x7fff_ffff;
pub const ATTR_MAX: u32 = 1022;
pub const DISK_VERSION: u32 = 0x0002_0001;
/// C's unsigned -1 sentinel for disabled inline files or GC compaction.
pub const DISABLED: u32 = u32::MAX;

/// C-style initialization settings. Zero selects the C default for optional
/// limits and disk version; `inline_max = DISABLED` disables inline data.
#[derive(Clone, Copy)]
pub struct Options {
    pub geometry: Geometry,
    pub lookahead_size: usize,
    pub block_cycles: i32,
    pub compact_thresh: u32,
    pub name_max: u32,
    pub file_max: u32,
    pub attr_max: u32,
    pub metadata_max: u32,
    pub inline_max: u32,
    pub disk_version: u32,
}

/// Validated, effective limits. These do not replace on-disk mount checks.
pub struct Resolved {
    geometry: Geometry,
    lookahead_size: usize,
    block_count: u32,
    pub file: FileConfig,
    pub attr_max: u32,
    /// Metadata wear-leveling interval.
    pub block_cycles: i32,
    pub compact_thresh: u32,
}

impl Options {
    /// Validates against the C defaults and the constraints of these low-level
    /// primitives. The supplied device must report a nonzero physical capacity;
    /// managed mount can separately autodetect the filesystem block count.
    pub fn resolve(&self, device: Config) -> Result<Resolved> {
        let g = self.geometry;
        if device.block_size < 128
            || u32::try_from(device.block_size).is_err()
            || device.block_count == 0
            || device.block_count > (u32::MAX - 1) as usize
            || g.read_size == 0
            || g.prog_size == 0
            || g.cache_size == 0
            || g.cache_size % g.read_size != 0
            || g.cache_size % g.prog_size != 0
            || device.block_size % g.cache_size != 0
            || self.lookahead_size == 0
            || self.lookahead_size > u32::MAX as usize / 8
            || self.block_cycles == 0
            || (self.compact_thresh != 0
                && self.compact_thresh != DISABLED
                && ((self.compact_thresh as usize) < device.block_size / 2
                    || self.compact_thresh as usize > device.block_size))
            || self.name_max > NAME_MAX
            || self.file_max > FILE_MAX
            || self.attr_max > ATTR_MAX
            || self.metadata_max as usize > device.block_size
            || (self.disk_version != 0
                && !(0x0002_0000..=DISK_VERSION).contains(&self.disk_version))
        {
            return Err(Error::InvalidConfig);
        }

        let metadata_max = if self.metadata_max == 0 {
            device.block_size
        } else {
            self.metadata_max as usize
        };
        // The current commit primitives require an aligned, >=128-byte limit.
        if metadata_max < 128 || metadata_max % g.prog_size != 0 {
            return Err(Error::InvalidConfig);
        }
        let attr_max = if self.attr_max == 0 {
            ATTR_MAX
        } else {
            self.attr_max
        };
        let inline_limit = g.cache_size.min(attr_max as usize).min(metadata_max / 8);
        let inline_max = match self.inline_max {
            DISABLED => 0,
            0 => inline_limit,
            n if n as usize <= inline_limit => n as usize,
            _ => return Err(Error::InvalidConfig),
        };
        Ok(Resolved {
            geometry: g,
            lookahead_size: self.lookahead_size,
            block_count: device.block_count as u32,
            file: FileConfig {
                disk_version: if self.disk_version == 0 {
                    DISK_VERSION
                } else {
                    self.disk_version
                },
                file_max: if self.file_max == 0 {
                    FILE_MAX
                } else {
                    self.file_max
                },
                name_max: if self.name_max == 0 {
                    NAME_MAX
                } else {
                    self.name_max
                },
                inline_max,
                metadata_max: (self.metadata_max != 0).then_some(metadata_max),
                block_cycles: self.block_cycles,
            },
            attr_max,
            block_cycles: self.block_cycles,
            compact_thresh: self.compact_thresh,
        })
    }
}

impl Resolved {
    pub(crate) fn set_block_count(&mut self, block_count: u32) {
        self.block_count = block_count;
    }

    pub(crate) fn geometry(&self) -> Geometry {
        self.geometry
    }

    pub(crate) fn check_buffer_lengths(
        &self,
        read: &[u8],
        program: &[u8],
        lookahead: &[u8],
    ) -> Result<()> {
        if read.len() != self.geometry.cache_size
            || program.len() != self.geometry.cache_size
            || lookahead.len() != self.lookahead_size
        {
            return Err(Error::InvalidConfig);
        }
        Ok(())
    }

    /// Checks buffer lengths before initializing either cache or the bitmap.
    pub fn buffers<'a>(
        &self,
        read: &'a mut [u8],
        program: &'a mut [u8],
        lookahead: &'a mut [u8],
        seed: u32,
    ) -> Result<(Cache<'a>, Cache<'a>, Lookahead<'a>)> {
        self.check_buffer_lengths(read, program, lookahead)?;
        let bitmap = Lookahead::new(self.block_count, seed, lookahead)?;
        Ok((Cache::new(read), Cache::new(program), bitmap))
    }

    /// Validates a caller-owned per-file cache when integrating file handles.
    pub fn file_cache<'a>(&self, buffer: &'a mut [u8]) -> Result<Cache<'a>> {
        if buffer.len() != self.geometry.cache_size {
            return Err(Error::InvalidConfig);
        }
        Ok(Cache::new(buffer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Options {
        Options {
            geometry: Geometry {
                read_size: 16,
                prog_size: 16,
                cache_size: 128,
            },
            lookahead_size: 8,
            block_cycles: -1,
            compact_thresh: 0,
            name_max: 0,
            file_max: 0,
            attr_max: 0,
            metadata_max: 0,
            inline_max: 0,
            disk_version: 0,
        }
    }

    fn device() -> Config {
        Config {
            block_size: 512,
            block_count: 32,
        }
    }

    #[test]
    fn resolves_defaults_and_inline_sentinel() {
        let mut opts = options();
        let resolved = opts.resolve(device()).unwrap();
        assert_eq!(resolved.file.name_max, NAME_MAX);
        assert_eq!(resolved.file.file_max, FILE_MAX);
        assert_eq!(resolved.attr_max, ATTR_MAX);
        assert_eq!(resolved.file.disk_version, DISK_VERSION);
        assert_eq!(resolved.file.inline_max, 64);
        assert_eq!(resolved.file.metadata_max, None);
        opts.block_cycles = 9;
        assert_eq!(opts.resolve(device()).unwrap().file.block_cycles, 9);
        opts.metadata_max = 256;
        opts.attr_max = 12;
        assert_eq!(opts.resolve(device()).unwrap().file.inline_max, 12);
        opts.inline_max = DISABLED;
        assert_eq!(opts.resolve(device()).unwrap().file.inline_max, 0);
        opts.inline_max = 13;
        assert!(matches!(opts.resolve(device()), Err(Error::InvalidConfig)));
    }

    #[test]
    fn rejects_invalid_geometry_and_limits() {
        let mut opts = options();
        opts.geometry.read_size = 0;
        assert!(opts.resolve(device()).is_err());
        opts.geometry.read_size = 24;
        assert!(opts.resolve(device()).is_err());
        opts = options();
        assert!(
            opts.resolve(Config {
                block_size: 64,
                ..device()
            })
            .is_err()
        );
        assert!(
            opts.resolve(Config {
                block_count: 0,
                ..device()
            })
            .is_err()
        );
        opts.lookahead_size = 0;
        assert!(opts.resolve(device()).is_err());
        opts = options();
        opts.block_cycles = 0;
        assert!(opts.resolve(device()).is_err());
        opts = options();
        opts.compact_thresh = 255;
        assert!(opts.resolve(device()).is_err());
        opts.compact_thresh = DISABLED;
        assert!(opts.resolve(device()).is_ok());
        opts.metadata_max = 255;
        assert!(opts.resolve(device()).is_err());
        opts.metadata_max = 1024;
        assert!(opts.resolve(device()).is_err());
        opts = options();
        opts.name_max = NAME_MAX + 1;
        assert!(opts.resolve(device()).is_err());
        opts.name_max = 0;
        opts.file_max = FILE_MAX + 1;
        assert!(opts.resolve(device()).is_err());
        opts.file_max = 0;
        opts.attr_max = ATTR_MAX + 1;
        assert!(opts.resolve(device()).is_err());
        opts.attr_max = 0;
        opts.disk_version = DISK_VERSION + 1;
        assert!(opts.resolve(device()).is_err());
    }

    #[test]
    fn buffer_validation_precedes_initialization() {
        let resolved = options().resolve(device()).unwrap();
        let mut read = [7; 128];
        let mut program = [7; 127];
        let mut bitmap = [7; 8];
        assert!(
            resolved
                .buffers(&mut read, &mut program, &mut bitmap, 0)
                .is_err()
        );
        assert_eq!(read, [7; 128]);
        assert_eq!(program, [7; 127]);
        assert_eq!(bitmap, [7; 8]);
        let mut program = [7; 128];
        let (read_cache, prog_cache, mut lookahead) = resolved
            .buffers(&mut read, &mut program, &mut bitmap, 31)
            .unwrap();
        assert_eq!(lookahead.allocate(|_| Ok(())), Ok(31));
        drop((read_cache, prog_cache, lookahead));
        assert_eq!(read, [0xff; 128]);
        assert_eq!(program, [0xff; 128]);
        assert!(resolved.file_cache(&mut [0; 127]).is_err());
    }

    #[test]
    fn c_limit_boundaries_and_local_restrictions() {
        let mut opts = options();
        opts.name_max = NAME_MAX;
        opts.file_max = FILE_MAX;
        opts.attr_max = ATTR_MAX;
        opts.compact_thresh = 256;
        opts.inline_max = 64;
        opts.disk_version = 0x0002_0000;
        assert!(opts.resolve(device()).is_ok());
        opts.compact_thresh = 512;
        assert!(opts.resolve(device()).is_ok());
        opts.compact_thresh = 513;
        assert!(opts.resolve(device()).is_err());
        opts.compact_thresh = 0;
        opts.inline_max = 65;
        assert!(opts.resolve(device()).is_err());
        opts.inline_max = DISABLED;
        opts.disk_version = 0x0001_ffff;
        assert!(opts.resolve(device()).is_err());
        opts.disk_version = DISK_VERSION;
        opts.metadata_max = 127;
        // C asserts only an upper bound; our commit primitives need >=128.
        assert!(opts.resolve(device()).is_err());
        opts.metadata_max = 129;
        // C does not assert alignment; our commit primitives require it.
        assert!(opts.resolve(device()).is_err());
    }
}
