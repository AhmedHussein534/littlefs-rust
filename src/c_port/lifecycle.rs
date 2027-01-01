// Derived from littlefs lfs.c's filesystem initialization.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause

//! Formatting and read-only mounting of littlefs v2 metadata.
//!
//! Managed mounts retain caller-provided caches and lookahead state, but do
//! not provide mounted writes, recovery, or open-file tracking.

use super::{
    BlockIo, Cache, Geometry,
    allocator::Lookahead,
    commit::{Commit, Source},
    config,
    metadata::{self, Directory, GlobalState, Query},
};
use crate::{
    BlockDevice,
    format::{LFS_NULL, LFS_TYPE_CREATE, LFS_TYPE_INLINESTRUCT, LFS_TYPE_SUPERBLOCK, Tag},
    types::{Error, Result},
};

pub const DISK_VERSION: u32 = 0x0002_0001;
pub const NAME_MAX: u32 = 255;
pub const FILE_MAX: u32 = 0x7fff_ffff;
pub const ATTR_MAX: u32 = 1022;

/// Limits of the implementation, or zero to use the littlefs defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Limits {
    pub name_max: u32,
    pub file_max: u32,
    pub attr_max: u32,
}

impl Limits {
    fn resolved(self) -> Result<Self> {
        let limits = Self {
            name_max: if self.name_max == 0 {
                NAME_MAX
            } else {
                self.name_max
            },
            file_max: if self.file_max == 0 {
                FILE_MAX
            } else {
                self.file_max
            },
            attr_max: if self.attr_max == 0 {
                ATTR_MAX
            } else {
                self.attr_max
            },
        };
        if limits.name_max > NAME_MAX || limits.file_max > FILE_MAX || limits.attr_max > ATTR_MAX {
            return Err(Error::InvalidConfig);
        }
        Ok(limits)
    }
}

/// Configuration shared by format and mount. Version 2.0 and 2.1 are supported.
#[derive(Clone, Copy)]
pub struct Options {
    pub geometry: Geometry,
    pub disk_version: u32,
    pub limits: Limits,
}

/// Decoded on-disk superblock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Superblock {
    pub version: u32,
    pub block_size: u32,
    pub block_count: u32,
    pub limits: Limits,
}

impl Superblock {
    pub(super) fn encode(self) -> [u8; 24] {
        let values = [
            self.version,
            self.block_size,
            self.block_count,
            self.limits.name_max,
            self.limits.file_max,
            self.limits.attr_max,
        ];
        let mut bytes = [0; 24];
        for (chunk, value) in bytes.chunks_exact_mut(4).zip(values) {
            chunk.copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    fn decode(bytes: [u8; 24]) -> Self {
        let word = |n: usize| u32::from_le_bytes(bytes[n..n + 4].try_into().unwrap());
        Self {
            version: word(0),
            block_size: word(4),
            block_count: word(8),
            limits: Limits {
                name_max: word(12),
                file_max: word(16),
                attr_max: word(20),
            },
        }
    }
}

fn validate<D: BlockDevice>(
    device: &mut D,
    options: Options,
    read: &[u8],
    prog: &[u8],
) -> Result<Limits> {
    let cfg = device.config();
    if cfg.block_size < 128
        || cfg.block_count < 2
        || u32::try_from(cfg.block_size).is_err()
        || cfg.block_count >= (u32::MAX - 1) as usize
        || options.disk_version >> 16 != 2
        || options.disk_version > DISK_VERSION
        || read.len() != options.geometry.cache_size
        || prog.len() != options.geometry.cache_size
    {
        return Err(Error::InvalidConfig);
    }
    BlockIo::new(device, options.geometry)?;
    options.limits.resolved()
}

/// Destructively initializes blocks 0 and 1. An error may leave a partial format.
/// Other blocks are not erased. No bad-block relocation is attempted.
pub fn format<D: BlockDevice>(
    device: &mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
) -> Result<()> {
    let limits = validate(device, options, read, prog)?;
    let cfg = device.config();
    let superblock = Superblock {
        version: options.disk_version,
        block_size: cfg.block_size as u32,
        block_count: cfg.block_count as u32,
        limits,
    };
    let mut rcache = Cache::new(read);
    let mut pcache = Cache::new(prog);
    let mut io = BlockIo::new(device, options.geometry)?;

    // Both halves must be replaced so stale revisions cannot win a later fetch.
    for (block, revision) in [(1, 1), (0, 2)] {
        rcache.drop_contents();
        let mut commit =
            Commit::new_block(&mut io, &mut pcache, &mut rcache, block, revision, None)?;
        commit.attr(
            &mut io,
            &mut pcache,
            &mut rcache,
            Tag::new(LFS_TYPE_CREATE, 0, 0).0,
            Source::Memory(&[]),
        )?;
        commit.attr(
            &mut io,
            &mut pcache,
            &mut rcache,
            Tag::new(LFS_TYPE_SUPERBLOCK, 0, 8).0,
            Source::Memory(b"littlefs"),
        )?;
        commit.attr(
            &mut io,
            &mut pcache,
            &mut rcache,
            Tag::new(LFS_TYPE_INLINESTRUCT, 0, 24).0,
            Source::Memory(&superblock.encode()),
        )?;
        commit.finish(&mut io, &mut pcache, &mut rcache, options.disk_version)?;
    }
    rcache.drop_contents();
    metadata::fetch(&mut io, &mut rcache, [0, 1], options.disk_version, &mut 0)?;
    Ok(())
}

/// A read-only lifecycle handle. It does not own caches or perform recovery.
pub struct Mounted<'a, D: BlockDevice> {
    device: &'a mut D,
    pub superblock: Superblock,
    /// Effective limits after applying nonzero on-disk values.
    pub limits: Limits,
    pub root: Directory,
    pub global_state: GlobalState,
    pub seed: u32,
    /// Older disks require a superblock upgrade before writes.
    pub needs_superblock_upgrade: bool,
}

impl<'a, D: BlockDevice> Mounted<'a, D> {
    /// Release the device. As in littlefs, unmount itself does not sync.
    pub fn unmount(self) -> &'a mut D {
        self.device
    }
}

/// Scan the metadata tail list, validate the superblock, and report global state.
/// No pending move/orphan recovery is performed and no mutation API is provided.
pub fn mount<'a, D: BlockDevice>(
    device: &'a mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
) -> Result<Mounted<'a, D>> {
    mount_inner(device, options, read, prog, false)
}

pub(super) fn mount_inner<'a, D: BlockDevice>(
    device: &'a mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
    allow_larger_device: bool,
) -> Result<Mounted<'a, D>> {
    let mut limits = validate(device, options, read, prog)?;
    let cfg = device.config();
    let mut rcache = Cache::new(read);
    let _pcache = Cache::new(prog);
    let mut io = BlockIo::new(device, options.geometry)?;
    let mut pair = [0, 1];
    let mut tortoise = [LFS_NULL; 2];
    let mut period = 1usize;
    let mut steps = 1usize;
    let mut seed = 0;
    let mut root = None;
    let mut superblock = None;
    let mut global = GlobalState {
        tag: 0,
        pair: [0; 2],
    };
    while pair != [LFS_NULL; 2] {
        if pair.contains(&LFS_NULL)
            || pair[0] == pair[1]
            || pair.iter().any(|b| *b as usize >= cfg.block_count)
        {
            return Err(Error::Corrupt);
        }
        if pair == tortoise || pair == [tortoise[1], tortoise[0]] {
            return Err(Error::Corrupt);
        }
        if steps == period {
            tortoise = pair;
            steps = 0;
            period = period.saturating_mul(2);
        }
        steps += 1;
        let dir = metadata::fetch(&mut io, &mut rcache, pair, options.disk_version, &mut seed)?;
        let name = metadata::find_tag(
            &mut io,
            &mut rcache,
            &dir,
            None,
            Query {
                mask: 0x7fff_fc00,
                tag: Tag::new(LFS_TYPE_SUPERBLOCK, 0, 0).0,
                offset: 0,
            },
        );
        match name {
            Ok(found) => {
                let mut magic = [0; 8];
                if found.size == 8 {
                    io.read(None, &mut rcache, 8, found.block, found.offset, &mut magic)?;
                }
                if &magic == b"littlefs" {
                    let found = metadata::find_tag(
                        &mut io,
                        &mut rcache,
                        &dir,
                        None,
                        Query {
                            mask: 0x7fff_fc00,
                            tag: Tag::new(LFS_TYPE_INLINESTRUCT, 0, 0).0,
                            offset: 0,
                        },
                    )
                    .map_err(|e| {
                        if e == Error::NotFound {
                            Error::Corrupt
                        } else {
                            e
                        }
                    })?;
                    if found.size != 24 {
                        return Err(Error::Corrupt);
                    }
                    let mut raw = [0; 24];
                    io.read(None, &mut rcache, 24, found.block, found.offset, &mut raw)?;
                    let sb = Superblock::decode(raw);
                    if sb.version >> 16 != options.disk_version >> 16
                        || sb.version > options.disk_version
                        || sb.block_size as usize != cfg.block_size
                        || sb.block_count < 2
                        || if allow_larger_device {
                            sb.block_count as usize > cfg.block_count
                        } else {
                            sb.block_count as usize != cfg.block_count
                        }
                    {
                        return Err(Error::InvalidConfig);
                    }
                    for (disk, effective) in [
                        (sb.limits.name_max, &mut limits.name_max),
                        (sb.limits.file_max, &mut limits.file_max),
                        (sb.limits.attr_max, &mut limits.attr_max),
                    ] {
                        if disk > *effective {
                            return Err(Error::InvalidConfig);
                        }
                        if disk != 0 {
                            *effective = disk;
                        }
                    }
                    root = Some(dir);
                    superblock = Some(sb);
                }
            }
            Err(Error::NotFound) => {}
            Err(e) => return Err(e),
        }
        metadata::xor_global_state(&mut io, &mut rcache, &dir, &mut global)?;
        pair = dir.tail;
    }
    let root = root.ok_or(Error::Corrupt)?;
    let superblock = superblock.ok_or(Error::Corrupt)?;
    global.normalize_after_mount();
    let needs_superblock_upgrade = superblock.version < options.disk_version;
    Ok(Mounted {
        device,
        superblock,
        limits,
        root,
        global_state: global,
        seed,
        needs_superblock_upgrade,
    })
}

/// A mounted device with exclusive ownership of caller-provided working
/// buffers. Only read-only device access is exposed; the retained program
/// cache and lookahead are not a license to perform mounted writes.
pub struct Managed<'a, D: BlockDevice> {
    mounted: Mounted<'a, D>,
    config: config::Resolved,
    read: Cache<'a>,
    _program: Cache<'a>,
    _lookahead: Lookahead<'a>,
}

impl<'a, D: BlockDevice> Managed<'a, D> {
    pub fn superblock(&self) -> Superblock {
        self.mounted.superblock
    }

    pub fn limits(&self) -> Limits {
        self.mounted.limits
    }

    pub fn root(&self) -> Directory {
        self.mounted.root
    }

    pub fn global_state(&self) -> GlobalState {
        self.mounted.global_state
    }

    pub fn seed(&self) -> u32 {
        self.mounted.seed
    }

    pub fn needs_superblock_upgrade(&self) -> bool {
        self.mounted.needs_superblock_upgrade
    }

    /// Resolved configuration, including limits reconciled with the disk.
    pub fn config(&self) -> &config::Resolved {
        &self.config
    }

    /// Run a read operation using the mount's cache and a write-rejecting
    /// device view. The cache is reset between calls, including after errors,
    /// because the low-level callback can also use it as a program cache.
    /// External aliases or interior mutability must not modify the device for
    /// the lifetime of the mount.
    pub fn with_read<R>(
        &mut self,
        operation: impl FnOnce(
            &mut BlockIo<'_, super::read_only::ReadOnly<'_, D>>,
            &mut Cache<'_>,
        ) -> Result<R>,
    ) -> Result<R> {
        self.read.zero();
        let mut device = super::read_only::ReadOnly::new(&*self.mounted.device);
        let mut io = BlockIo::new(&mut device, self.config.geometry())?;
        let result = operation(&mut io, &mut self.read);
        self.read.zero();
        result
    }

    /// Release the device and all working buffers without syncing, as in C.
    pub fn unmount(self) -> &'a mut D {
        self.mounted.unmount()
    }
}

/// Mount with C-style configuration and caller-owned working storage.
///
/// Buffer sizes and configuration are checked before any buffer is modified
/// or device I/O is performed. Failures during the scan may initialize caches;
/// no mounted state is returned and no writes are issued.
pub fn mount_managed<'a, D: BlockDevice>(
    device: &'a mut D,
    options: config::Options,
    read: &'a mut [u8],
    program: &'a mut [u8],
    lookahead: &'a mut [u8],
) -> Result<Managed<'a, D>> {
    let mut resolved = options.resolve(device.config())?;
    resolved.check_buffer_lengths(read, program, lookahead)?;
    let mounted = mount(
        device,
        Options {
            geometry: options.geometry,
            disk_version: resolved.file.disk_version,
            limits: Limits {
                name_max: resolved.file.name_max,
                file_max: resolved.file.file_max,
                attr_max: resolved.attr_max,
            },
        },
        read,
        program,
    )?;
    resolved.file.name_max = mounted.limits.name_max;
    resolved.file.file_max = mounted.limits.file_max;
    resolved.attr_max = mounted.limits.attr_max;
    resolved.file.inline_max = resolved.file.inline_max.min(resolved.attr_max as usize);
    let (read, program, lookahead) = resolved.buffers(read, program, lookahead, mounted.seed)?;
    Ok(Managed {
        mounted,
        config: resolved,
        read,
        _program: program,
        _lookahead: lookahead,
    })
}
