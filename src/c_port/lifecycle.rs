// Derived from littlefs lfs.c's filesystem initialization.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause

//! Formatting and read-only mounting of littlefs v2 metadata.
//!
//! Managed mounts retain caller-provided caches and lookahead state. Path
//! reads and serialized read handles are available when allocation is enabled;
//! Mounted reads are available. Writable operations require an explicit consistency gate;
//! recovery and mutation APIs remain caller-coordinated and fail closed.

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

/// Configuration shared by format and mount. Zero selects the current version;
/// explicit disk versions 2.0 and 2.1 are supported.
#[derive(Clone, Copy)]
pub struct Options {
    pub geometry: Geometry,
    pub disk_version: u32,
    pub limits: Limits,
}

impl Options {
    pub(crate) fn normalized(mut self) -> Self {
        if self.disk_version == 0 {
            self.disk_version = DISK_VERSION;
        }
        self
    }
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

pub(super) fn validate<D: BlockDevice>(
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
    let options = options.normalized();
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
    validated_block_count: u32,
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
    /// Release into an exclusive view bounded to the validated disk geometry.
    /// Low-level mutation still requires all other safety invariants and recovery.
    pub fn unmount_bounded(self) -> crate::block_device::Bounded<'a, D> {
        crate::block_device::Bounded::new(self.device, self.validated_block_count)
    }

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

/// Mount with a filesystem block count separate from physical capacity.
/// A count of zero detects the count from the superblock, as in C.
/// The underlying device must report its actual physical capacity.
/// Use `Mounted::unmount_bounded` for low-level operations on the discovered
/// filesystem; plain `unmount` returns the unrestricted physical device.
pub fn mount_with_block_count<'a, D: BlockDevice>(
    device: &'a mut D,
    options: Options,
    configured_block_count: u32,
    read: &mut [u8],
    prog: &mut [u8],
) -> Result<Mounted<'a, D>> {
    mount_count_inner(device, options, read, prog, Some(configured_block_count))
}

pub(super) fn mount_inner<'a, D: BlockDevice>(
    device: &'a mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
    allow_larger_device: bool,
) -> Result<Mounted<'a, D>> {
    let expected = if allow_larger_device {
        None
    } else {
        Some(device.config().block_count as u32)
    };
    mount_count_inner(device, options, read, prog, expected)
}

fn mount_count_inner<'a, D: BlockDevice>(
    device: &'a mut D,
    options: Options,
    read: &mut [u8],
    prog: &mut [u8],
    expected_count: Option<u32>,
) -> Result<Mounted<'a, D>> {
    let options = options.normalized();
    let mut limits = validate(device, options, read, prog)?;
    let cfg = device.config();
    if expected_count
        .is_some_and(|count| count != 0 && (count < 2 || count as usize > cfg.block_count))
    {
        return Err(Error::InvalidConfig);
    }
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
    let mut max_visited_block = 0;
    let mut global = GlobalState {
        tag: 0,
        pair: [0; 2],
    };
    while pair != [LFS_NULL; 2] {
        if pair.contains(&LFS_NULL)
            || pair[0] == pair[1]
            || pair.iter().any(|b| *b as usize >= cfg.block_count)
            || superblock.is_some_and(|sb: Superblock| pair.iter().any(|b| *b >= sb.block_count))
        {
            return Err(Error::Corrupt);
        }
        max_visited_block = max_visited_block.max(pair[0]).max(pair[1]);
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
                        || sb.block_count as usize > cfg.block_count
                        || expected_count.is_some_and(|count| count != 0 && count != sb.block_count)
                    {
                        return Err(Error::InvalidConfig);
                    }
                    if max_visited_block >= sb.block_count {
                        return Err(Error::Corrupt);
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
        validated_block_count: superblock.block_count,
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
        let mut device = super::read_only::ReadOnly::limited(
            &*self.mounted.device,
            self.mounted.superblock.block_count,
        );
        let mut io = BlockIo::new(&mut device, self.config.geometry())?;
        let result = operation(&mut io, &mut self.read);
        self.read.zero();
        result
    }

    fn namespace(&self) -> Result<super::namespace::Namespace> {
        self.mounted.global_state.require_no_pending_state()?;
        Ok(super::namespace::Namespace {
            root: self.mounted.root.pair,
            disk_version: self.mounted.superblock.version,
            global: Some(self.mounted.global_state),
        })
    }

    /// Resolve a path using this mount's cache and retained scan seed.
    /// Pending global state is rejected; this does not perform recovery.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn stat(&mut self, path: &[u8]) -> Result<super::namespace::Info> {
        let namespace = self.namespace()?;
        let mut seed = self.mounted.seed;
        let result = self.with_read(|io, cache| namespace.stat(io, cache, path, &mut seed));
        self.mounted.seed = seed;
        result
    }

    /// Open a serialized read-only file handle. Its exclusive borrow prevents
    /// other managed operations until it is dropped.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn open_file<'m>(&'m mut self, path: &[u8]) -> Result<ManagedFile<'m, 'a, D>> {
        use super::{file::File, namespace::EntryKind};

        let namespace = self.namespace()?;
        let mut seed = self.mounted.seed;
        let result = self.with_read(|io, cache| {
            let entry = namespace.resolve(io, cache, path, &mut seed)?;
            if entry.kind != EntryKind::File {
                return Err(Error::IsDir);
            }
            let parent = entry.parent.ok_or(Error::Corrupt)?;
            let file = File::open(io, cache, &parent, namespace.global, entry.id)?;
            Ok((parent, file, entry.id))
        });
        self.mounted.seed = seed;
        let (directory, file, id) = result?;
        Ok(ManagedFile {
            mounted: self,
            directory,
            file,
            id,
            position: 0,
        })
    }

    /// Open a read-only file and load configured attributes into caller buffers.
    /// Missing attributes leave their buffers unchanged; present attributes are
    /// truncated or zero-padded. The buffers are not retained after opening.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn open_file_with_attributes<'m>(
        &'m mut self,
        path: &[u8],
        attrs: &mut [super::attributes::OpenAttribute<'_>],
    ) -> Result<ManagedFile<'m, 'a, D>> {
        let file = self.open_file(path)?;
        let directory = file.directory;
        let id = file.id;
        let global = file.mounted.mounted.global_state;
        file.mounted.with_read(|io, cache| {
            for attr in attrs {
                match super::attributes::read_attribute(
                    io,
                    cache,
                    &directory,
                    Some(global),
                    id,
                    attr.kind,
                    attr.buffer,
                ) {
                    Ok(_) | Err(Error::NoAttribute) => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        })?;
        Ok(file)
    }

    /// Count reachable blocks on a stable, clean mount. This diagnostic is not
    /// an allocator reservation and does not authorize writable operations.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn live_block_count(&mut self) -> Result<u32> {
        use super::allocator::{FilesystemTraversal, count_live_blocks};

        self.namespace()?;
        let root = self.mounted.root;
        let mut traversal = FilesystemTraversal::new(self.mounted.superblock.version);
        self.with_read(|io, cache| count_live_blocks(&mut traversal, io, cache, &root))
    }

    /// Populate the retained lookahead window from the current stable image.
    /// This performs no allocation or writes. A scan failure poisons the window
    /// until remount; it does not establish writable-mount safety.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn prepare_lookahead(&mut self) -> Result<()> {
        use super::allocator::{BlockTraversal, FilesystemTraversal};

        self.namespace()?;
        let root = self.mounted.root;
        let mut traversal = FilesystemTraversal::new(self.mounted.superblock.version);
        let block_count = self.mounted.superblock.block_count;
        self.read.zero();
        let mut device = super::read_only::ReadOnly::limited(
            &*self.mounted.device,
            self.mounted.superblock.block_count,
        );
        let mut io = BlockIo::new(&mut device, self.config.geometry())?;
        let result = self._lookahead.populate(block_count, |visit| {
            traversal.traverse(&mut io, &mut self.read, &root, visit)
        });
        self.read.zero();
        result
    }

    /// Release the device and all working buffers without syncing, as in C.
    pub fn unmount(self) -> &'a mut D {
        self.mounted.unmount()
    }
}

/// Read-only, cursor-bearing file bound to a managed mount.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub struct ManagedFile<'m, 'a, D: BlockDevice> {
    mounted: &'m mut Managed<'a, D>,
    directory: Directory,
    file: super::file::File,
    id: u16,
    position: u32,
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl<D: BlockDevice> ManagedFile<'_, '_, D> {
    pub fn size(&self) -> u32 {
        self.file.size()
    }

    pub fn tell(&self) -> u32 {
        self.position
    }

    /// Change the cursor, allowing seeks past EOF up to the mounted file limit.
    pub fn seek(&mut self, offset: i32, whence: super::file_handle::SeekFrom) -> Result<u32> {
        use super::file_handle::SeekFrom;
        let base = match whence {
            SeekFrom::Start => 0,
            SeekFrom::Current => i64::from(self.position),
            SeekFrom::End => i64::from(self.file.size()),
        };
        let position = base + i64::from(offset);
        if position < 0 || position > i64::from(self.mounted.limits().file_max) {
            return Err(Error::OutOfBounds);
        }
        self.position = position as u32;
        Ok(self.position)
    }

    /// Read at the cursor. An error leaves the cursor unchanged.
    pub fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        let file = self.file;
        let directory = self.directory;
        let position = self.position;
        let count = self
            .mounted
            .with_read(|io, cache| file.read_at(io, cache, &directory, position as usize, out))?;
        self.position += count as u32;
        Ok(count)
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
    let block_count =
        u32::try_from(device.config().block_count).map_err(|_| Error::InvalidConfig)?;
    mount_managed_with_block_count(device, options, block_count, read, program, lookahead)
}

/// Managed mount with C's configured block count: zero detects the on-disk
/// count; nonzero must match it. Physical capacity remains independently bounded
/// by `BlockDevice::config`.
pub fn mount_managed_with_block_count<'a, D: BlockDevice>(
    device: &'a mut D,
    options: config::Options,
    configured_block_count: u32,
    read: &'a mut [u8],
    program: &'a mut [u8],
    lookahead: &'a mut [u8],
) -> Result<Managed<'a, D>> {
    let mut resolved = options.resolve(device.config())?;
    resolved.check_buffer_lengths(read, program, lookahead)?;
    let mounted = mount_with_block_count(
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
        configured_block_count,
        read,
        program,
    )?;
    resolved.set_block_count(mounted.superblock.block_count);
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

/// Read-only managed mount that owns its open-file registry and slot storage.
///
/// The registry is private and cannot authorize writes. Read handles register
/// their metadata identity and cache until close. Leaking a handle prevents
/// unmount, because its slot cannot be assumed closed.
pub struct TrackedManaged<'device, 'slots, 'cache, D: BlockDevice> {
    managed: Managed<'device, D>,
    registry: super::open_files::Registry<'slots, 'cache>,
}

impl<'device, 'slots, 'cache, D: BlockDevice> TrackedManaged<'device, 'slots, 'cache, D> {
    /// Inspect mount information without bypassing tracked handle creation.
    pub fn managed(&self) -> &Managed<'device, D> {
        &self.managed
    }

    /// Number of registered handles, or an error if the registry is poisoned.
    pub fn open_file_count(&self) -> Result<usize> {
        Ok(self.registry.identities()?.count())
    }

    /// Run a read-only operation while retaining the registry's poison guard.
    pub fn with_read<R>(
        &mut self,
        operation: impl FnOnce(
            &mut BlockIo<'_, super::read_only::ReadOnly<'_, D>>,
            &mut Cache<'_>,
        ) -> Result<R>,
    ) -> Result<R> {
        if self.registry.is_poisoned() {
            return Err(Error::Unsupported);
        }
        self.managed.global_state().require_no_pending_state()?;
        self.managed.with_read(operation)
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn stat(&mut self, path: &[u8]) -> Result<super::namespace::Info> {
        if self.registry.is_poisoned() {
            return Err(Error::Unsupported);
        }
        self.managed.stat(path)
    }

    /// Open a serialized read-only handle with a caller-provided file cache.
    /// The cache stays borrowed by the registry for the mount's slot lifetime.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn open_file<'handle>(
        &'handle mut self,
        path: &[u8],
        cache: &'cache mut [u8],
    ) -> Result<TrackedManagedFile<'handle, 'device, 'slots, 'cache, D>> {
        self.open_file_with_attributes(path, cache, &mut [])
    }

    /// Open a tracked read-only file and load configured attributes. The
    /// attribute buffers are not retained, and this does not authorize writes.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn open_file_with_attributes<'handle>(
        &'handle mut self,
        path: &[u8],
        cache: &'cache mut [u8],
        attrs: &mut [super::attributes::OpenAttribute<'_>],
    ) -> Result<TrackedManagedFile<'handle, 'device, 'slots, 'cache, D>> {
        if self.registry.is_poisoned() {
            return Err(Error::Unsupported);
        }
        if cache.len() != self.managed.config.geometry().cache_size {
            return Err(Error::InvalidConfig);
        }
        let file = self.managed.open_file_with_attributes(path, attrs)?;
        let id = self.registry.register(
            super::open_files::Identity {
                pair: file.directory.pair,
                id: file.id,
            },
            Cache::new(cache),
        )?;
        Ok(TrackedManagedFile {
            file,
            registry: &mut self.registry,
            id,
        })
    }

    /// Run mounted consistency repair before any write operation.
    pub fn prepare_write(&mut self) -> Result<()> {
        if self.registry.is_poisoned() {
            return Err(Error::Unsupported);
        }
        if self.managed.needs_superblock_upgrade()
            || self.managed.global_state().has_move()
            || self.managed.global_state().orphan_count() != 0
        {
            if self.registry.identities()?.next().is_some() {
                self.registry.poison();
                return Err(Error::Unsupported);
            }
            let mount_options = Options {
                geometry: self.managed.config.geometry(),
                disk_version: self.managed.config.file.disk_version,
                limits: Limits {
                    name_max: self.managed.config.file.name_max,
                    file_max: self.managed.config.file.file_max,
                    attr_max: self.managed.config.attr_max,
                },
            };
            let result = super::admin::mkconsistent(
                &mut *self.managed.mounted.device,
                mount_options,
                self.managed.read.buffer_mut(),
                self.managed._program.buffer_mut(),
            );
            if let Err(error) = result {
                self.registry.poison();
                return Err(error);
            }
        }
        self.managed.read.zero();
        self.managed._program.zero();
        let mount_options = Options {
            geometry: self.managed.config.geometry(),
            disk_version: self.managed.config.file.disk_version,
            limits: Limits {
                name_max: self.managed.config.file.name_max,
                file_max: self.managed.config.file.file_max,
                attr_max: self.managed.config.attr_max,
            },
        };
        let remounted = mount_with_block_count(
            &mut *self.managed.mounted.device,
            mount_options,
            self.managed.mounted.validated_block_count,
            self.managed.read.buffer_mut(),
            self.managed._program.buffer_mut(),
        );
        match remounted {
            Ok(mounted) => {
                if mounted.global_state.require_no_pending_state().is_err()
                    || mounted.needs_superblock_upgrade
                {
                    self.registry.poison();
                    return Err(Error::Unsupported);
                }
                self.managed.mounted.validated_block_count = mounted.validated_block_count;
                self.managed.mounted.superblock = mounted.superblock;
                self.managed.mounted.limits = mounted.limits;
                self.managed.mounted.root = mounted.root;
                self.managed.mounted.global_state = mounted.global_state;
                self.managed.mounted.seed = mounted.seed;
                self.managed.mounted.needs_superblock_upgrade = mounted.needs_superblock_upgrade;
                mounted.unmount();
                self.managed._lookahead.drop_window();
                self.managed.read.zero();
                self.managed._program.zero();
                Ok(())
            }
            Err(error) => {
                self.registry.poison();
                Err(error)
            }
        }
    }

    pub fn make_consistent(&mut self) -> Result<()> {
        self.prepare_write()
    }

    pub fn is_write_ready(&self) -> bool {
        !self.registry.is_poisoned()
            && !self.managed.needs_superblock_upgrade()
            && self
                .managed
                .global_state()
                .require_no_pending_state()
                .is_ok()
    }

    /// Attach an already-open serialized snapshot before any concurrent mutation.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn register_legacy_snapshot(
        &mut self,
        directory: &metadata::Directory,
        file: super::file::File,
        config: super::file::FileConfig,
        cache: &'cache mut [u8],
    ) -> Result<super::open_files::FileId> {
        if config != self.managed.config.file
            || cache.len() != self.managed.config.geometry().cache_size as usize
        {
            return Err(Error::Invalid);
        }
        let global = self.managed.mounted.global_state;
        self.with_read(|io, rcache| {
            let current = metadata::fetch(io, rcache, directory.pair, config.disk_version, &mut 0)?;
            if current != *directory
                || super::file::File::open(io, rcache, &current, Some(global), file.id())? != file
            {
                return Err(Error::Unsupported);
            }
            Ok(())
        })?;
        self.registry.register(
            super::open_files::Identity {
                pair: directory.pair,
                id: file.id(),
            },
            Cache::new(cache),
        )
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn register_legacy_direct(
        &mut self,
        directory: &metadata::Directory,
        file: super::file::File,
        config: super::file::FileConfig,
        flags: super::file_handle::OpenFlags,
        position: u32,
        cache: &'cache mut [u8],
    ) -> Result<AppendManagedFile<'static, 'static>> {
        let chain = file.ctz_chain();
        let mut inline = alloc::vec::Vec::new();
        if file.is_inline() {
            let size = file.size() as usize;
            inline
                .try_reserve_exact(size)
                .map_err(|_| Error::NoMemory)?;
            inline.resize(size, 0);
            self.with_read(|io, rcache| {
                if file.read_at(io, rcache, directory, 0, &mut inline)? != size {
                    return Err(Error::Corrupt);
                }
                Ok(())
            })?;
        }
        let id = self.register_legacy_snapshot(directory, file, config, cache)?;
        if let Err(error) = self.registry.set_chains(id, chain, None) {
            self.registry.unregister(id)?;
            return Err(error);
        }
        Ok(AppendManagedFile {
            id,
            chain,
            pending_suffix: None,
            pending_gap: 0,
            fresh: None,
            tail: Tail::Closed,
            inline,
            attrs: None,
            position,
            max: config.file_max,
            flags,
            dirty: false,
            erred: false,
            retry_data: false,
            retry_publish: false,
            closed: false,
        })
    }

    pub fn registry_mut(&mut self) -> &mut super::open_files::Registry<'slots, 'cache> {
        &mut self.registry
    }

    pub fn lookahead_mut(&mut self) -> &mut Lookahead<'device> {
        &mut self.managed._lookahead
    }

    /// Run a caller-coordinated mutation on the mounted filesystem.
    /// All mutations while managed file handles are open must use tracked
    /// metadata operations. Do not retain directory cursors or unregistered
    /// handles, use external writers, or mutate registered caches and chains.
    pub fn with_write<R>(
        &mut self,
        operation: impl FnOnce(
            &mut BlockIo<'_, crate::block_device::Bounded<'_, D>>,
            &mut Cache<'_>,
            &mut Cache<'_>,
            &mut Lookahead<'_>,
            &mut super::open_files::Registry<'slots, 'cache>,
        ) -> Result<R>,
    ) -> Result<R> {
        self.prepare_write()?;
        if self.registry.is_poisoned() {
            return Err(Error::Unsupported);
        }
        self.managed.read.zero();
        self.managed._program.zero();
        let mut bounded = crate::block_device::Bounded::new(
            &mut *self.managed.mounted.device,
            self.managed.mounted.validated_block_count,
        );
        let mut io = BlockIo::new(&mut bounded, self.managed.config.geometry())?;
        let result = operation(
            &mut io,
            &mut self.managed.read,
            &mut self.managed._program,
            &mut self.managed._lookahead,
            &mut self.registry,
        );
        self.managed.read.zero();
        self.managed._program.zero();
        drop(io);
        drop(bounded);
        match result {
            Ok(value) => {
                let mount_options = Options {
                    geometry: self.managed.config.geometry(),
                    disk_version: self.managed.config.file.disk_version,
                    limits: Limits {
                        name_max: self.managed.config.file.name_max,
                        file_max: self.managed.config.file.file_max,
                        attr_max: self.managed.config.attr_max,
                    },
                };
                let remounted = mount_with_block_count(
                    &mut *self.managed.mounted.device,
                    mount_options,
                    self.managed.mounted.validated_block_count,
                    self.managed.read.buffer_mut(),
                    self.managed._program.buffer_mut(),
                );
                match remounted {
                    Ok(mounted) => {
                        if mounted.global_state.require_no_pending_state().is_err()
                            || mounted.needs_superblock_upgrade
                        {
                            self.registry.poison();
                            return Err(Error::Unsupported);
                        }
                        self.managed.mounted.validated_block_count = mounted.validated_block_count;
                        self.managed.mounted.superblock = mounted.superblock;
                        self.managed.mounted.limits = mounted.limits;
                        self.managed.mounted.root = mounted.root;
                        self.managed.mounted.global_state = mounted.global_state;
                        self.managed.mounted.seed = mounted.seed;
                        self.managed.mounted.needs_superblock_upgrade =
                            mounted.needs_superblock_upgrade;
                        mounted.unmount();
                        self.managed._lookahead.drop_window();
                        self.managed.read.zero();
                        self.managed._program.zero();
                        Ok(value)
                    }
                    Err(error) => {
                        self.registry.poison();
                        Err(error)
                    }
                }
            }
            Err(error) => Err(error),
        }
    }
    /// Attach caller-owned storage for tracked directory cursors.
    pub fn attach_directory_slots(
        &mut self,
        slots: &'slots mut [super::open_files::DirectorySlot<'slots>],
    ) -> Result<()> {
        self.registry.attach_directory_slots(slots)
    }

    /// Register the actual existing cursor before any concurrent mutation.
    /// It remains mutably borrowed by the registry until the mount is released.
    pub fn register_directory_cursor(
        &mut self,
        cursor: &'slots mut super::namespace::DirCursor,
    ) -> Result<super::open_files::DirectoryId> {
        let namespace = self.managed.namespace()?;
        let mut seed = self.managed.mounted.seed;
        self.managed
            .with_read(|io, cache| cursor.validate_for_mount(io, cache, namespace, &mut seed))?;
        self.managed.mounted.seed = seed;
        self.registry.register_borrowed_directory(cursor)
    }

    /// Open a directory cursor that receives subsequent tracked metadata fixups.
    pub fn open_directory(&mut self, path: &[u8]) -> Result<super::open_files::DirectoryId> {
        let namespace = self.managed.namespace()?;
        let mut seed = self.managed.mounted.seed;
        let cursor = self
            .managed
            .with_read(|io, cache| namespace.open_dir(io, cache, path, &mut seed))?;
        self.managed.mounted.seed = seed;
        self.registry.register_directory(cursor)
    }

    /// Read the next entry from a registered directory cursor.
    pub fn read_directory_into<'a>(
        &mut self,
        id: super::open_files::DirectoryId,
        buffer: &'a mut [u8],
    ) -> Result<Option<super::namespace::InfoRef<'a>>> {
        let namespace = self.managed.namespace()?;
        let mut seed = self.managed.mounted.seed;
        let cursor = self.registry.directory_mut(id)?;
        cursor.set_namespace(namespace);
        let result = self.managed.with_read(|io, cache| {
            cursor.refresh(io, cache, &mut seed)?;
            cursor.read_into(io, cache, &mut seed, buffer)
        });
        self.managed.mounted.seed = seed;
        result
    }

    pub fn tell_directory(&mut self, id: super::open_files::DirectoryId) -> Result<u32> {
        Ok(self.registry.directory_mut(id)?.tell())
    }

    pub fn seek_directory(
        &mut self,
        id: super::open_files::DirectoryId,
        offset: u32,
    ) -> Result<()> {
        let namespace = self.managed.namespace()?;
        let mut seed = self.managed.mounted.seed;
        let cursor = self.registry.directory_mut(id)?;
        cursor.set_namespace(namespace);
        let result = self
            .managed
            .with_read(|io, cache| cursor.seek(io, cache, offset, &mut seed));
        self.managed.mounted.seed = seed;
        result
    }

    pub fn close_directory(&mut self, id: super::open_files::DirectoryId) -> Result<()> {
        self.registry.unregister_directory(id)
    }

    /// Unmount only when all registered read handles have been closed.
    /// An error returns the still-owned mount, including its registry.
    pub fn try_unmount(self) -> core::result::Result<&'device mut D, Self> {
        let clear = self
            .registry
            .identities()
            .map(|mut files| files.next().is_none())
            .unwrap_or(false);
        if !clear || self.registry.has_open_directories() {
            return Err(self);
        }
        Ok(self.managed.unmount())
    }
}

/// Independently owned, caller-buffered mounted file handle.
///
/// Multiple handles may coexist. Data is buffered until sync; the buffer must
/// hold the entire file. Reads use that independent snapshot, and sync fetches
/// the current directory using its registry identity. When metadata changes,
/// every open handle must satisfy [`super::open_files::Registry::metadata_transaction`]'s snapshot
/// requirements; unregistered files and directory cursors are not
/// supported. Registered directory cursors use caller-provided slots. Drop does not sync or unregister: a dropped handle keeps the
/// mount from unmounting, so close every handle explicitly.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
#[must_use = "close the handle through its mount"]
pub struct BufferedManagedFile<'data, 'attrs> {
    pub(super) id: super::open_files::FileId,
    pub(super) buffer: &'data mut [u8],
    pub(super) attrs: &'data mut [super::attributes::OpenAttribute<'attrs>],
    pub(super) flags: super::file_handle::OpenFlags,
    pub(super) max: u32,
    pub(super) len: usize,
    pub(super) pos: u32,
    pub(super) dirty: bool,
    pub(super) erred: bool,
    pub(super) closed: bool,
}

/// Split the file's directory segment when `needed` bytes cannot be appended
/// even after compaction. Returns whether metadata moved.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
fn split_for_publish<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    registry: &mut super::open_files::Registry<'_, '_>,
    file: super::open_files::FileId,
    needed: usize,
    global: GlobalState,
    config: super::file::FileConfig,
    seed: u32,
    lookahead: &mut Lookahead<'_>,
    traversal: &mut super::allocator::RegisteredTraversalScratch<'_>,
) -> Result<bool> {
    let identity = registry.identity(file)?.ok_or(Error::Unsupported)?;
    let directory = metadata::fetch(io, rcache, identity.pair, config.disk_version, &mut 0)?;
    let point = super::file::split_point_for_insert(
        io,
        pcache,
        rcache,
        &directory,
        identity.id,
        needed,
        config,
    );
    match point {
        Ok(Some(at)) => {
            super::allocator::split_segment_registered::<N, D>(
                io, pcache, rcache, &directory, global, at, config, seed, lookahead, registry,
                traversal,
            )?;
            Ok(true)
        }
        // Publication reports NoSpace itself if nothing else fits either.
        Ok(None) | Err(Error::NoSpace) => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl BufferedManagedFile<'_, '_> {
    pub fn size(&self) -> u32 {
        self.len as u32
    }
    pub fn tell(&self) -> u32 {
        self.pos
    }
    pub fn attribute_buffer_mut(&mut self, index: usize) -> Option<&mut [u8]> {
        if self.closed {
            return None;
        }
        self.attrs.get_mut(index).map(|attr| &mut *attr.buffer)
    }
    pub fn seek(&mut self, offset: i32, whence: super::file_handle::SeekFrom) -> Result<u32> {
        use super::file_handle::SeekFrom;
        if self.closed {
            return Err(Error::BadFile);
        }
        let base = match whence {
            SeekFrom::Start => 0,
            SeekFrom::Current => i64::from(self.pos),
            SeekFrom::End => self.len as i64,
        };
        let next = base + i64::from(offset);
        if next < 0 || next > i64::from(self.max) {
            return Err(Error::Invalid);
        }
        self.pos = next as u32;
        Ok(self.pos)
    }
    pub fn rewind(&mut self) {
        if !self.closed {
            self.pos = 0;
        }
    }
    pub fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        if self.closed {
            return Err(Error::BadFile);
        }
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
        use super::file_handle::OpenFlags;
        if self.closed {
            return Err(Error::BadFile);
        }
        if !self.flags.writable() {
            return Err(Error::Unsupported);
        }
        let start = if self.flags.contains(OpenFlags::APPEND) {
            (self.pos as usize).max(self.len)
        } else {
            self.pos as usize
        };
        let end = start.checked_add(data.len()).ok_or(Error::FileTooLarge)?;
        if end > self.max as usize {
            return Err(Error::FileTooLarge);
        }
        if end > self.buffer.len() {
            return Err(Error::NoSpace);
        }
        if start > self.len {
            self.buffer[self.len..start].fill(0);
        }
        self.buffer[start..end].copy_from_slice(data);
        self.dirty |= end > self.len || !data.is_empty();
        self.len = self.len.max(end);
        self.pos = end as u32;
        Ok(data.len())
    }
    pub fn truncate(&mut self, size: u32) -> Result<()> {
        if self.closed {
            return Err(Error::BadFile);
        }
        if !self.flags.writable() {
            return Err(Error::Unsupported);
        }
        if size > self.max {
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
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl<'device, 'slots, 'cache, D: BlockDevice> TrackedManaged<'device, 'slots, 'cache, D> {
    fn create_empty_automatically(&mut self, path: &[u8]) -> Result<()> {
        use super::allocator::{RegisteredTraversalScratch, TraversalPair};
        fn scratch<T: Clone>(len: usize, value: T) -> Result<alloc::vec::Vec<T>> {
            let mut result = alloc::vec::Vec::new();
            result.try_reserve_exact(len).map_err(|_| Error::NoMemory)?;
            result.resize(len, value);
            Ok(result)
        }
        let count = self.registry.block_count() as usize;
        let mut reserved = scratch(count, 0)?;
        let mut bitmap = scratch(count.div_ceil(8), 0)?;
        let mut pairs = scratch(count, TraversalPair::default())?;
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        let namespace = self.managed.namespace()?;
        let config = self.managed.config.file;
        let mut seed = self.managed.mounted.seed;
        self.with_write(|io, rcache, pcache, lookahead, registry| {
            super::mutation::create_automatically::<0, _>(
                &namespace,
                io,
                pcache,
                rcache,
                path,
                config,
                &mut seed,
                lookahead,
                registry,
                &mut scratch,
            )?;
            Ok(())
        })
    }

    /// Rename a path using registered split and relocation fixups.
    pub fn rename_path(&mut self, old: &[u8], new: &[u8]) -> Result<()> {
        use super::allocator::{RegisteredTraversalScratch, TraversalPair};
        fn scratch<T: Clone>(len: usize, value: T) -> Result<alloc::vec::Vec<T>> {
            let mut result = alloc::vec::Vec::new();
            result.try_reserve_exact(len).map_err(|_| Error::NoMemory)?;
            result.resize(len, value);
            Ok(result)
        }
        let count = self.registry.block_count() as usize;
        let mut reserved = scratch(count, 0)?;
        let mut bitmap = scratch(count.div_ceil(8), 0)?;
        let mut pairs = scratch(count, TraversalPair::default())?;
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        let namespace = self.managed.namespace()?;
        let config = self.managed.config.file;
        let mut seed = self.managed.mounted.seed;
        self.with_write(|io, rcache, pcache, lookahead, registry| {
            super::mutation::rename_automatically::<0, _>(
                &namespace,
                io,
                pcache,
                rcache,
                old,
                new,
                config,
                &mut seed,
                lookahead,
                registry,
                &mut scratch,
            )?;
            Ok(())
        })
    }

    /// Set a path's user attribute using registered metadata fixups.
    pub fn set_attribute(&mut self, path: &[u8], kind: u8, value: &[u8]) -> Result<()> {
        self.mutate_attribute(path, kind, Some(value))
    }

    /// Remove a path's user attribute using registered metadata fixups.
    pub fn remove_attribute(&mut self, path: &[u8], kind: u8) -> Result<()> {
        self.mutate_attribute(path, kind, None)
    }

    fn mutate_attribute(&mut self, path: &[u8], kind: u8, value: Option<&[u8]>) -> Result<()> {
        use super::allocator::{RegisteredTraversalScratch, TraversalPair};
        fn scratch<T: Clone>(len: usize, value: T) -> Result<alloc::vec::Vec<T>> {
            let mut result = alloc::vec::Vec::new();
            result.try_reserve_exact(len).map_err(|_| Error::NoMemory)?;
            result.resize(len, value);
            Ok(result)
        }
        let count = self.registry.block_count() as usize;
        let mut reserved = scratch(count, 0)?;
        let mut bitmap = scratch(count.div_ceil(8), 0)?;
        let mut pairs = scratch(count, TraversalPair::default())?;
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        let namespace = self.managed.namespace()?;
        let config = self.managed.config.file;
        let attr_max = self.managed.config.attr_max as usize;
        let mut seed = self.managed.mounted.seed;
        self.with_write(|io, rcache, pcache, lookahead, registry| {
            super::mutation::attribute_automatically::<0, _>(
                &namespace,
                io,
                pcache,
                rcache,
                path,
                kind,
                value,
                attr_max,
                config,
                &mut seed,
                lookahead,
                registry,
                &mut scratch,
            )?;
            Ok(())
        })
    }

    /// Create a directory with registered split and relocation fixups.
    pub fn mkdir_path(&mut self, path: &[u8]) -> Result<()> {
        use super::allocator::{RegisteredTraversalScratch, TraversalPair};
        fn scratch<T: Clone>(len: usize, value: T) -> Result<alloc::vec::Vec<T>> {
            let mut result = alloc::vec::Vec::new();
            result.try_reserve_exact(len).map_err(|_| Error::NoMemory)?;
            result.resize(len, value);
            Ok(result)
        }
        let count = self.registry.block_count() as usize;
        let mut reserved = scratch(count, 0)?;
        let mut bitmap = scratch(count.div_ceil(8), 0)?;
        let mut pairs = scratch(count, TraversalPair::default())?;
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        let namespace = self.managed.namespace()?;
        let config = self.managed.config.file;
        let mut seed = self.managed.mounted.seed;
        self.with_write(|io, rcache, pcache, lookahead, registry| {
            super::mutation::mkdir_automatically::<0, _>(
                &namespace,
                io,
                pcache,
                rcache,
                path,
                config,
                &mut seed,
                lookahead,
                registry,
                &mut scratch,
            )?;
            Ok(())
        })
    }

    /// Expand the fixed superblock into a new root, preserving registered files.
    /// A failed transaction poisons the mount and requires remount/recovery.
    pub fn expand_root(&mut self) -> Result<()> {
        use super::allocator::{RegisteredTraversalScratch, TraversalPair};
        fn scratch<T: Clone>(len: usize, value: T) -> Result<alloc::vec::Vec<T>> {
            let mut result = alloc::vec::Vec::new();
            result.try_reserve_exact(len).map_err(|_| Error::NoMemory)?;
            result.resize(len, value);
            Ok(result)
        }
        let count = self.registry.block_count() as usize;
        let mut reserved = scratch(count, 0)?;
        let mut bitmap = scratch(count.div_ceil(8), 0)?;
        let mut pairs = scratch(count, TraversalPair::default())?;
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        let root = self.managed.root();
        let config = self.managed.config.file;
        let global = self.managed.mounted.global_state;
        let seed = self.managed.mounted.seed;
        self.with_write(|io, rcache, pcache, lookahead, registry| {
            super::allocator::expand_root_registered::<0, _>(
                io,
                pcache,
                rcache,
                &root,
                global,
                config,
                seed,
                lookahead,
                registry,
                &mut scratch,
            )?;
            Ok(())
        })
    }

    /// Remove a path while keeping registered file identities consistent.
    /// Unsupported metadata topologies and non-head predecessor relocations
    /// fail closed; a failed metadata transaction requires remount.
    pub fn remove_path(&mut self, path: &[u8]) -> Result<()> {
        use super::allocator::{RegisteredTraversalScratch, TraversalPair};
        fn scratch<T: Clone>(len: usize, value: T) -> Result<alloc::vec::Vec<T>> {
            let mut result = alloc::vec::Vec::new();
            result.try_reserve_exact(len).map_err(|_| Error::NoMemory)?;
            result.resize(len, value);
            Ok(result)
        }
        let count = self.registry.block_count() as usize;
        let mut reserved = scratch(count, 0)?;
        let mut bitmap = scratch(count.div_ceil(8), 0)?;
        let mut pairs = scratch(count, TraversalPair::default())?;
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        let namespace = self.managed.namespace()?;
        let config = self.managed.config.file;
        let mut seed = self.managed.mounted.seed;
        self.with_write(|io, rcache, pcache, lookahead, registry| {
            super::mutation::remove_automatically::<0, _>(
                &namespace,
                io,
                pcache,
                rcache,
                path,
                config,
                &mut seed,
                lookahead,
                registry,
                &mut scratch,
            )?;
            Ok(())
        })
    }

    /// Open an existing file into caller-owned storage without borrowing the
    /// mount for the handle's lifetime. Creation uses the tracked namespace
    /// transaction, automatically splitting or relocating supported metadata.
    pub fn open_buffered_file<'data, 'attrs>(
        &mut self,
        path: &[u8],
        flags: super::file_handle::OpenFlags,
        buffer: &'data mut [u8],
        cache: &'cache mut [u8],
        attrs: &'data mut [super::attributes::OpenAttribute<'attrs>],
    ) -> Result<BufferedManagedFile<'data, 'attrs>> {
        use super::file_handle::OpenFlags;
        if self.registry.is_poisoned() {
            return Err(Error::Unsupported);
        }
        if flags.0 & 3 == 0 || flags.0 & !0xf03 != 0 {
            return Err(Error::Unsupported);
        }
        if cache.len() != self.managed.config.geometry().cache_size {
            return Err(Error::InvalidConfig);
        }
        if flags.writable()
            && attrs
                .iter()
                .any(|a| a.buffer.len() > self.managed.config.attr_max as usize)
        {
            return Err(Error::NoSpace);
        }
        if flags.writable() || flags.contains(OpenFlags::CREATE) || flags.contains(OpenFlags::TRUNC)
        {
            self.prepare_write()?;
        }
        let mut created = false;
        if flags.contains(OpenFlags::CREATE) || flags.contains(OpenFlags::EXCL) {
            match self.managed.stat(path) {
                Ok(_) if flags.contains(OpenFlags::EXCL) => return Err(Error::AlreadyExists),
                Ok(_) => {}
                Err(Error::NotFound) if flags.contains(OpenFlags::CREATE) => {
                    self.create_empty_automatically(path)?;
                    created = true;
                }
                Err(error) => return Err(error),
            }
        }
        let max = self.managed.config.file.file_max;
        let global = self.managed.mounted.global_state;
        let mut file = self.managed.open_file(path)?;
        let len = if flags.contains(OpenFlags::TRUNC) {
            0
        } else {
            file.size() as usize
        };
        if len > max as usize {
            return Err(Error::FileTooLarge);
        }
        if len > buffer.len() {
            return Err(Error::NoSpace);
        }
        if file.read(&mut buffer[..len])? != len {
            return Err(Error::Corrupt);
        }
        if flags.readable() {
            let directory = file.directory;
            let id = file.id;
            file.mounted.with_read(|io, rcache| {
                for attr in attrs.iter_mut() {
                    match super::attributes::read_attribute(
                        io,
                        rcache,
                        &directory,
                        Some(global),
                        id,
                        attr.kind,
                        attr.buffer,
                    ) {
                        Ok(_) | Err(Error::NoAttribute) => {}
                        Err(error) => return Err(error),
                    }
                }
                Ok(())
            })?;
        }
        let identity = super::open_files::Identity {
            pair: file.directory.pair,
            id: file.id,
        };
        let id = self.registry.register(identity, Cache::new(cache))?;
        Ok(BufferedManagedFile {
            id,
            buffer,
            dirty: (flags.contains(OpenFlags::TRUNC) && !created)
                || (flags.writable() && !attrs.is_empty()),
            attrs,
            flags,
            max,
            len,
            pos: 0,
            erred: false,
            closed: false,
        })
    }

    /// Flush a buffered handle using the current registry identity. The caller
    /// supplies traversal scratch for the complete filesystem and reservations.
    pub fn sync_buffered_file<const N: usize>(
        &mut self,
        file: &mut BufferedManagedFile<'_, '_>,
        scratch: &mut [u8],
        mut traversal: super::allocator::RegisteredTraversalScratch<'_>,
    ) -> Result<()> {
        use super::{allocator::RegisteredBlockAllocator, file::File};
        if file.closed {
            return Err(Error::BadFile);
        }
        if file.erred {
            return if self.registry.contains_file(file.id) {
                Ok(())
            } else {
                Err(Error::BadFile)
            };
        }
        let identity = self.registry.identity(file.id)?;
        if !file.dirty {
            return Ok(());
        }
        if identity.is_none() {
            self.registry.published(file.id)?;
            file.dirty = false;
            return Ok(());
        }
        let identity = identity.unwrap();
        let config = self.managed.config.file;
        let global = self.managed.mounted.global_state;
        let seed = self.managed.mounted.seed;
        let result = self.with_write(|io, rcache, pcache, lookahead, registry| {
            let directory =
                metadata::fetch(io, rcache, identity.pair, config.disk_version, &mut 0)?;
            let compact = super::file::rewrite_requires_compaction(
                &directory,
                file.len,
                scratch.len(),
                file.attrs,
                config,
                io.device.config().block_size,
            )?;
            let prepare = compact && !directory.pair.contains(&0) && !directory.pair.contains(&1);
            let expand = compact
                && super::allocator::root_expansion_due::<N, _>(
                    io,
                    rcache,
                    &directory,
                    config,
                    registry,
                    &mut traversal,
                )?;
            if expand {
                super::allocator::expand_root_registered::<N, _>(
                    io,
                    pcache,
                    rcache,
                    &directory,
                    global,
                    config,
                    seed,
                    lookahead,
                    registry,
                    &mut traversal,
                )?;
            } else if prepare {
                super::allocator::compact_directory_discovering_with_root::<N, _>(
                    io,
                    pcache,
                    rcache,
                    &directory,
                    global,
                    config,
                    seed,
                    lookahead,
                    registry,
                    &mut traversal,
                )?;
            }
            let needed =
                super::file::rewrite_commit_size(file.len, scratch.len(), file.attrs, config)?;
            let split = compact
                && split_for_publish::<N, _>(
                    io,
                    pcache,
                    rcache,
                    registry,
                    file.id,
                    needed,
                    global,
                    config,
                    seed,
                    lookahead,
                    &mut traversal,
                )?;
            let finish = |registry: &mut super::open_files::Registry<'_, '_>| {
                let identity = registry.identity(file.id)?.ok_or(Error::Unsupported)?;
                let directory =
                    metadata::fetch(io, rcache, identity.pair, config.disk_version, &mut 0)?;
                let current = File::open(io, rcache, &directory, Some(global), identity.id)?;
                let mut allocator = RegisteredBlockAllocator::<N>::new(
                    lookahead,
                    registry,
                    file.id,
                    config.disk_version,
                    traversal,
                )?;
                current.rewrite(
                    io,
                    pcache,
                    rcache,
                    &directory,
                    file.len,
                    scratch,
                    config,
                    seed,
                    file.attrs,
                    |_, _, off, out| {
                        out.copy_from_slice(&file.buffer[off..off + out.len()]);
                        Ok(())
                    },
                    &mut allocator,
                )?;
                Ok(())
            };
            if prepare || expand || split {
                registry.metadata_transaction(&[], finish)
            } else {
                finish(registry)
            }
        });
        if let Err(error) = result {
            file.erred = true;
            self.registry.poison();
            return Err(error);
        }
        if let Err(error) = self.registry.published(file.id) {
            file.erred = true;
            self.registry.poison();
            return Err(error);
        }
        file.dirty = false;
        Ok(())
    }

    /// Sync and unregister a handle. On failure it remains available to the
    /// caller for inspection; the mount may require recovery.
    pub fn close_buffered_file<const N: usize>(
        &mut self,
        file: &mut BufferedManagedFile<'_, '_>,
        scratch: &mut [u8],
        traversal: super::allocator::RegisteredTraversalScratch<'_>,
    ) -> Result<()> {
        self.sync_buffered_file::<N>(file, scratch, traversal)?;
        if file.erred {
            file.closed = true;
            return Ok(());
        }
        self.registry.unregister(file.id)?;
        file.closed = true;
        Ok(())
    }
}

/// State of the head block between consecutive appends.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
enum Tail {
    /// Fully programmed; extending a partial block copies it.
    Closed,
    /// Partly in the file cache, and appends keep programming it.
    Open,
    /// Held in RAM after a failed program, until rewritten to a new block.
    Saved(alloc::vec::Vec<u8>),
    /// Could not be read back, so the buffered data is gone.
    Lost,
}

/// A registered snapshot with copy-on-write CTZ writes and no whole-file buffer.
/// Consecutive appends are buffered and programmed by the next read, sync,
/// truncate or non-append write.
///
/// Operations use the mount explicitly. New blocks remain reserved until sync,
/// and the source chain remains pinned while the handle is open. Inline data
/// is independently buffered until the first write converts it to CTZ. The caller
/// must close every handle and use only tracked metadata mutations.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
#[must_use = "close the handle through its mount"]
pub struct AppendManagedFile<'data, 'attrs> {
    id: super::open_files::FileId,
    chain: Option<super::open_files::Chain>,
    pending_suffix: Option<super::open_files::Chain>,
    pending_gap: u32,
    /// Head block created by the write in progress.
    fresh: Option<u32>,
    tail: Tail,
    inline: alloc::vec::Vec<u8>,
    attrs: Option<&'data mut [super::attributes::OpenAttribute<'attrs>]>,
    position: u32,
    max: u32,
    flags: super::file_handle::OpenFlags,
    dirty: bool,
    erred: bool,
    retry_data: bool,
    retry_publish: bool,
    closed: bool,
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl AppendManagedFile<'_, '_> {
    pub fn size(&self) -> u32 {
        let size = self
            .chain
            .map_or(self.inline.len() as u32, |chain| chain.size)
            .saturating_add(self.pending_gap);
        self.pending_suffix
            .map_or(size, |chain| size.max(chain.size))
    }
    pub fn tell(&self) -> u32 {
        self.position
    }
    pub fn attribute_buffer_mut(&mut self, index: usize) -> Option<&mut [u8]> {
        if self.closed {
            return None;
        }
        self.attrs
            .as_deref_mut()?
            .get_mut(index)
            .map(|attr| &mut *attr.buffer)
    }

    /// Replace a configured writable attribute and mark it for the next sync.
    pub fn set_attribute_buffer(&mut self, index: usize, value: &[u8]) -> Result<()> {
        if self.closed {
            return Err(Error::BadFile);
        }
        if self.erred || !self.flags.writable() {
            return Err(Error::Unsupported);
        }
        let attr = self
            .attrs
            .as_deref_mut()
            .and_then(|attrs| attrs.get_mut(index))
            .ok_or(Error::Invalid)?;
        if attr.buffer.len() != value.len() {
            return Err(Error::Invalid);
        }
        attr.buffer.copy_from_slice(value);
        self.dirty = true;
        Ok(())
    }

    pub fn seek(&mut self, offset: i32, whence: super::file_handle::SeekFrom) -> Result<u32> {
        use super::file_handle::SeekFrom;
        if self.closed {
            return Err(Error::BadFile);
        }
        let base = match whence {
            SeekFrom::Start => 0,
            SeekFrom::Current => i64::from(self.position),
            SeekFrom::End => i64::from(self.size()),
        };
        let next = base + i64::from(offset);
        if next < 0 || next > i64::from(self.max) {
            return Err(Error::Invalid);
        }
        self.position = next as u32;
        Ok(self.position)
    }
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl<'device, 'slots, 'cache, D: BlockDevice> TrackedManaged<'device, 'slots, 'cache, D> {
    /// Open or create a CTZ or inline file as an independent snapshot.
    /// Creation automatically splits or relocates supported metadata.
    pub fn open_append_file(
        &mut self,
        path: &[u8],
        flags: super::file_handle::OpenFlags,
        cache: &'cache mut [u8],
    ) -> Result<AppendManagedFile<'static, 'static>> {
        self.open_append_file_inner(path, flags, cache, None)
    }

    /// Open with C-style caller-owned attribute buffers, committed with data.
    pub fn open_append_file_configured<'data, 'attrs>(
        &mut self,
        path: &[u8],
        flags: super::file_handle::OpenFlags,
        cache: &'cache mut [u8],
        attrs: &'data mut [super::attributes::OpenAttribute<'attrs>],
    ) -> Result<AppendManagedFile<'data, 'attrs>> {
        self.open_append_file_inner(path, flags, cache, Some(attrs))
    }

    fn open_append_file_inner<'data, 'attrs>(
        &mut self,
        path: &[u8],
        flags: super::file_handle::OpenFlags,
        cache: &'cache mut [u8],
        mut attrs: Option<&'data mut [super::attributes::OpenAttribute<'attrs>]>,
    ) -> Result<AppendManagedFile<'data, 'attrs>> {
        use super::file_handle::OpenFlags;
        if self.registry.is_poisoned() {
            return Err(Error::Unsupported);
        }
        if flags.0 & 3 == 0 || flags.0 & !0xf03 != 0 {
            return Err(Error::Unsupported);
        }
        if cache.len() != self.managed.config.geometry().cache_size {
            return Err(Error::InvalidConfig);
        }
        if flags.writable()
            && attrs.as_ref().is_some_and(|attrs| {
                attrs
                    .iter()
                    .any(|a| a.buffer.len() > self.managed.config.attr_max as usize)
            })
        {
            return Err(Error::NoSpace);
        }
        if flags.writable() || flags.contains(OpenFlags::CREATE) || flags.contains(OpenFlags::TRUNC)
        {
            self.prepare_write()?;
        }
        let mut created = false;
        if flags.contains(OpenFlags::CREATE) || flags.contains(OpenFlags::EXCL) {
            match self.managed.stat(path) {
                Ok(_) if flags.contains(OpenFlags::EXCL) => return Err(Error::AlreadyExists),
                Ok(_) => {}
                Err(Error::NotFound) if flags.contains(OpenFlags::CREATE) => {
                    self.create_empty_automatically(path)?;
                    created = true;
                }
                Err(error) => return Err(error),
            }
        }
        let max = self.managed.config.file.file_max;
        let global = self.managed.mounted.global_state;
        let mut file = self.managed.open_file(path)?;
        let chain = file.file.ctz_chain();
        let mut inline = alloc::vec::Vec::new();
        if chain.is_none() {
            let size = file.size() as usize;
            inline
                .try_reserve_exact(size)
                .map_err(|_| Error::NoMemory)?;
            inline.resize(size, 0);
            if file.read(&mut inline)? != size {
                return Err(Error::Corrupt);
            }
        }
        if flags.readable() {
            if let Some(attrs) = attrs.as_deref_mut() {
                let directory = file.directory;
                let id = file.id;
                file.mounted.with_read(|io, rcache| {
                    for attr in attrs.iter_mut() {
                        match super::attributes::read_attribute(
                            io,
                            rcache,
                            &directory,
                            Some(global),
                            id,
                            attr.kind,
                            attr.buffer,
                        ) {
                            Ok(_) | Err(Error::NoAttribute) => {}
                            Err(error) => return Err(error),
                        }
                    }
                    Ok(())
                })?;
            }
        }
        let identity = super::open_files::Identity {
            pair: file.directory.pair,
            id: file.id,
        };
        let id = self.registry.register(identity, Cache::new(cache))?;
        if let Some(chain) = chain {
            if let Err(error) = self.registry.set_chains(id, Some(chain), None) {
                self.registry.poison();
                return Err(error);
            }
        }
        let truncate = flags.contains(OpenFlags::TRUNC) && !created;
        let dirty = truncate || (flags.writable() && attrs.as_ref().is_some_and(|a| !a.is_empty()));
        let chain = if truncate {
            inline.clear();
            None
        } else {
            chain
        };
        Ok(AppendManagedFile {
            id,
            chain,
            pending_suffix: None,
            pending_gap: 0,
            fresh: None,
            tail: Tail::Closed,
            inline,
            attrs,
            position: 0,
            max,
            flags,
            dirty,
            erred: false,
            retry_data: false,
            retry_publish: false,
            closed: false,
        })
    }

    /// Read from the handle's pinned CTZ snapshot.
    pub fn read_append_file(
        &mut self,
        file: &mut AppendManagedFile<'_, '_>,
        out: &mut [u8],
    ) -> Result<usize> {
        if file.closed {
            return Err(Error::BadFile);
        }
        self.registry.identity(file.id)?;
        if !file.flags.readable() || file.pending_suffix.is_some() || file.pending_gap != 0 {
            return Err(Error::Unsupported);
        }
        self.flush_tail(file)?;
        let Some(chain) = file.chain else {
            let start = core::cmp::min(file.position as usize, file.inline.len());
            let count = core::cmp::min(out.len(), file.inline.len() - start);
            out[..count].copy_from_slice(&file.inline[start..start + count]);
            file.position += count as u32;
            return Ok(count);
        };
        let wanted = core::cmp::min(out.len(), chain.size.saturating_sub(file.position) as usize);
        let mut copied = 0;
        self.managed.with_read(|io, rcache| {
            while copied < wanted {
                let position = file.position + copied as u32;
                let (block, off) =
                    super::ctz::find(io, None, rcache, chain.head, chain.size, position)?;
                let count = core::cmp::min(wanted - copied, io.device.config().block_size - off);
                io.read(
                    None,
                    rcache,
                    count,
                    block,
                    off,
                    &mut out[copied..copied + count],
                )?;
                copied += count;
            }
            Ok(())
        })?;
        file.position += copied as u32;
        Ok(copied)
    }

    fn append_bytes<const N: usize>(
        &mut self,
        file: &mut AppendManagedFile<'_, '_>,
        data: &[u8],
        scratch: &mut super::allocator::RegisteredTraversalScratch<'_>,
    ) -> Result<()> {
        let mut written = 0;
        let mut corrupt = 0;
        while written < data.len() {
            if matches!(file.tail, Tail::Saved(_)) {
                self.restore_tail(file)?;
            }
            if let (Tail::Open, Some(chain)) = (&file.tail, file.chain) {
                let block_size = self.managed.mounted.device.config().block_size;
                let off = super::ctz::tail_end(block_size, chain.size)?;
                if off == block_size {
                    self.flush_tail(file)?;
                    continue;
                }
                let count = core::cmp::min(data.len() - written, block_size - off);
                let size = chain.size.checked_add(count as u32).ok_or(Error::NoSpace)?;
                let result = self.with_write(|io, rcache, _, _, registry| {
                    super::ctz::append_open(
                        io,
                        rcache,
                        registry,
                        file.id,
                        chain.head,
                        off,
                        &data[written..written + count],
                    )
                });
                match result {
                    Ok(()) => {
                        file.chain = Some(super::open_files::Chain { size, ..chain });
                        file.dirty = true;
                        written += count;
                    }
                    Err(Error::Corrupt)
                        if corrupt < self.managed.mounted.device.config().block_count =>
                    {
                        corrupt += 1;
                        self.save_tail(file)?;
                    }
                    Err(error) => return Err(error),
                }
                continue;
            }
            let root = self.managed.root();
            let version = self.managed.config.file.disk_version;
            let chain = file.chain;
            self.registry.set_append_progress(None);
            let (head, size, count) = self.with_write(|io, rcache, _, lookahead, registry| {
                super::ctz::append_buffered::<N, _>(
                    io,
                    rcache,
                    registry,
                    file.id,
                    chain.map_or(LFS_NULL, |c| c.head),
                    chain.map_or(0, |c| c.size),
                    &data[written..],
                    &root,
                    version,
                    lookahead,
                    scratch,
                )
            })?;
            let replaced = match chain {
                Some(old) if file.fresh == Some(old.head) => {
                    let block_size = self.managed.mounted.device.config().block_size;
                    (super::ctz::tail_end(block_size, old.size)? < block_size).then_some(old.head)
                }
                _ => None,
            };
            file.chain = Some(super::open_files::Chain { head, size });
            file.fresh = Some(head);
            file.tail = Tail::Open;
            file.dirty = true;
            if let Some(replaced) = replaced {
                self.registry
                    .release_reservations(file.id, |block| block != replaced)?;
            }
            written += count;
        }
        Ok(())
    }

    /// Program the buffered head block, relocating it if the block is bad.
    fn flush_tail(&mut self, file: &mut AppendManagedFile<'_, '_>) -> Result<()> {
        let block_count = self.managed.mounted.device.config().block_count;
        for _ in 0..block_count {
            match file.tail {
                Tail::Closed => return Ok(()),
                Tail::Lost => return Err(Error::Corrupt),
                Tail::Saved(_) => self.restore_tail(file)?,
                Tail::Open => {}
            }
            let result = self.with_write(|io, rcache, _, _, registry| {
                io.flush(registry.cache_mut(file.id)?, rcache, true)
            });
            match result {
                Ok(()) => {
                    file.tail = Tail::Closed;
                    return Ok(());
                }
                Err(Error::Corrupt) => self.save_tail(file)?,
                Err(error) => {
                    self.save_tail(file)?;
                    return Err(error);
                }
            }
        }
        Err(Error::Corrupt)
    }

    /// Copy the open head block into RAM so its cache can be abandoned.
    fn save_tail(&mut self, file: &mut AppendManagedFile<'_, '_>) -> Result<()> {
        let chain = file.chain.ok_or(Error::Corrupt)?;
        let block_size = self.managed.mounted.device.config().block_size;
        let len = super::ctz::tail_end(block_size, chain.size)?;
        let registry = &self.registry;
        let mut data = alloc::vec::Vec::new();
        let result = if data.try_reserve_exact(len).is_err() {
            Err(Error::NoMemory)
        } else {
            data.resize(len, 0);
            self.managed.with_read(|io, rcache| {
                rcache.drop_contents();
                io.read(
                    Some(registry.cache(file.id)?),
                    rcache,
                    len,
                    chain.head,
                    0,
                    &mut data,
                )
            })
        };
        self.registry.discard_cache(file.id)?;
        if let Err(error) = result {
            file.tail = Tail::Lost;
            file.erred = true;
            file.retry_data = false;
            self.registry.poison();
            return Err(error);
        }
        file.tail = Tail::Saved(data);
        Ok(())
    }

    /// Rewrite a saved head block into a newly allocated one, leaving it open.
    fn restore_tail(&mut self, file: &mut AppendManagedFile<'_, '_>) -> Result<()> {
        use super::allocator::{RegisteredTraversalScratch, TraversalPair};
        fn buffer<T: Clone>(len: usize, value: T) -> Result<alloc::vec::Vec<T>> {
            let mut result = alloc::vec::Vec::new();
            result.try_reserve_exact(len).map_err(|_| Error::NoMemory)?;
            result.resize(len, value);
            Ok(result)
        }
        let Tail::Saved(data) = &file.tail else {
            return Ok(());
        };
        let chain = file.chain.ok_or(Error::Corrupt)?;
        let count = self.registry.block_count() as usize;
        let mut reserved = buffer(count, 0)?;
        let mut bitmap = buffer(count.div_ceil(8), 0)?;
        let mut pairs = buffer(count, TraversalPair::default())?;
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        let root = self.managed.root();
        let version = self.managed.config.file.disk_version;
        let head = self.with_write(|io, rcache, _, lookahead, registry| {
            super::ctz::relocate_open::<0, _>(
                io,
                rcache,
                registry,
                file.id,
                data,
                &root,
                version,
                lookahead,
                &mut scratch,
            )
        })?;
        file.chain = Some(super::open_files::Chain { head, ..chain });
        file.fresh = Some(head);
        file.tail = Tail::Open;
        self.registry
            .release_reservations(file.id, |block| block != chain.head)
    }

    /// Free the unpublished blocks that the handle's chains no longer reach.
    fn release_superseded(&mut self, file: &AppendManagedFile<'_, '_>) -> Result<()> {
        // A saved head cannot be walked, and publication frees everything anyway.
        if matches!(file.tail, Tail::Saved(_) | Tail::Lost) {
            return Ok(());
        }
        let registry = &self.registry;
        let mut live = alloc::vec::Vec::new();
        self.managed.with_read(|io, rcache| {
            for chain in [file.chain, file.pending_suffix].into_iter().flatten() {
                super::ctz::unpublished_blocks(
                    io,
                    registry.cache(file.id)?,
                    rcache,
                    chain.head,
                    chain.size,
                    |block| registry.is_reserved(file.id, block),
                    &mut live,
                )?;
            }
            Ok(())
        })?;
        self.registry
            .release_reservations(file.id, |block| live.contains(&block))
    }

    /// A full disk leaves the mount usable; any other failure is uncertain.
    fn poison_unless_full(&mut self, error: &Error) {
        if *error != Error::NoSpace {
            self.registry.poison();
        }
    }

    fn read_chain_exact(
        &mut self,
        chain: super::open_files::Chain,
        position: u32,
        out: &mut [u8],
    ) -> Result<()> {
        self.managed.with_read(|io, rcache| {
            let mut copied = 0;
            while copied < out.len() {
                let (block, off) = super::ctz::find(
                    io,
                    None,
                    rcache,
                    chain.head,
                    chain.size,
                    position + copied as u32,
                )?;
                let count = core::cmp::min(out.len() - copied, io.device.config().block_size - off);
                io.read(
                    None,
                    rcache,
                    count,
                    block,
                    off,
                    &mut out[copied..copied + count],
                )?;
                copied += count;
            }
            Ok(())
        })
    }

    fn recover_append_failure(&mut self, file: &mut AppendManagedFile<'_, '_>) -> Result<()> {
        if !(file.retry_data || file.retry_publish) || !self.registry.contains_file(file.id) {
            return Err(Error::Unsupported);
        }
        // Resuming discards the file cache.
        match file.tail {
            Tail::Open => self.save_tail(file)?,
            Tail::Lost => return Err(Error::Unsupported),
            Tail::Closed | Tail::Saved(_) => {}
        }
        let previous_root = self.managed.mounted.root;
        let previous_superblock = self.managed.mounted.superblock;
        let previous_global = self.managed.mounted.global_state;
        let options = Options {
            geometry: self.managed.config.geometry(),
            disk_version: self.managed.config.file.disk_version,
            limits: Limits {
                name_max: self.managed.config.file.name_max,
                file_max: self.managed.config.file.file_max,
                attr_max: self.managed.config.attr_max,
            },
        };
        self.managed.read.zero();
        self.managed._program.zero();
        let mounted = mount_with_block_count(
            &mut *self.managed.mounted.device,
            options,
            self.managed.mounted.validated_block_count,
            self.managed.read.buffer_mut(),
            self.managed._program.buffer_mut(),
        )?;
        if (file.retry_data && mounted.root != previous_root)
            || mounted.superblock != previous_superblock
            || mounted.global_state != previous_global
            || mounted.needs_superblock_upgrade
            || mounted.global_state.require_no_pending_state().is_err()
        {
            return Err(Error::Unsupported);
        }
        let root = mounted.root;
        let limits = mounted.limits;
        let global = mounted.global_state;
        let seed = mounted.seed;
        mounted.unmount();
        let version = self.managed.config.file.disk_version;
        let registry = &self.registry;
        self.managed.with_read(|io, rcache| {
            for identity in registry.recovery_identities() {
                let directory = metadata::fetch(io, rcache, identity.pair, version, &mut 0)?;
                super::file::File::open(io, rcache, &directory, Some(global), identity.id)?;
            }
            Ok(())
        })?;
        self.registry.resume_unchanged_identities(file.id)?;
        self.managed.mounted.root = root;
        self.managed.mounted.limits = limits;
        self.managed.mounted.global_state = global;
        self.managed.mounted.seed = seed;
        self.managed._lookahead.drop_window();
        self.managed.read.zero();
        self.managed._program.zero();
        file.retry_data = false;
        file.retry_publish = false;
        Ok(())
    }

    /// Write at the current position, preserving a CTZ prefix and copying the
    /// untouched suffix with bounded scratch. APPEND follows C's seek rule.
    pub fn write_append_file<const N: usize>(
        &mut self,
        file: &mut AppendManagedFile<'_, '_>,
        data: &[u8],
        scratch: &mut super::allocator::RegisteredTraversalScratch<'_>,
    ) -> Result<usize> {
        if file.closed {
            return Err(Error::BadFile);
        }
        if file.erred && self.registry.is_poisoned() {
            self.recover_append_failure(file)?;
        }
        self.registry.identity(file.id)?;
        if file.pending_gap != 0 {
            if file.chain.is_none() && !file.inline.is_empty() {
                let inline = core::mem::take(&mut file.inline);
                if let Err(error) = self.append_bytes::<N>(file, &inline, scratch) {
                    file.inline = inline;
                    file.retry_data = true;
                    self.poison_unless_full(&error);
                    return Err(error);
                }
            }
            let zeros = [0; 128];
            while file.pending_gap != 0 {
                let count = core::cmp::min(file.pending_gap as usize, zeros.len());
                let before = file.chain.map_or(0, |chain| chain.size);
                let result = self.append_bytes::<N>(file, &zeros[..count], scratch);
                let after = file.chain.map_or(0, |chain| chain.size);
                let completed = after.checked_sub(before).filter(|n| *n <= count as u32);
                let Some(completed) = completed else {
                    self.registry.poison();
                    return Err(Error::Corrupt);
                };
                file.pending_gap -= completed;
                if let Err(error) = result {
                    file.retry_data = true;
                    self.poison_unless_full(&error);
                    return Err(error);
                }
                if completed != count as u32 {
                    self.registry.poison();
                    return Err(Error::Corrupt);
                }
            }
        }
        if let Some(source) = file.pending_suffix {
            let block_size = self.managed.mounted.device.config().block_size;
            let mut chunk = alloc::vec::Vec::new();
            if chunk.try_reserve_exact(block_size).is_err() {
                file.retry_data = true;
                self.registry.poison();
                return Err(Error::NoMemory);
            }
            chunk.resize(block_size, 0);
            let restored = (|| {
                let mut offset = file.chain.map_or(0, |chain| chain.size);
                while offset < source.size {
                    let count = core::cmp::min((source.size - offset) as usize, chunk.len());
                    self.read_chain_exact(source, offset, &mut chunk[..count])?;
                    self.append_bytes::<N>(file, &chunk[..count], scratch)?;
                    offset = file.chain.unwrap().size;
                }
                Ok(())
            })();
            if let Err(error) = restored {
                file.retry_data = true;
                self.poison_unless_full(&error);
                return Err(error);
            }
            file.pending_suffix = None;
        }
        if !file.flags.writable() {
            return Err(Error::Unsupported);
        }
        let old_size = file.size();
        let start = if file.flags.contains(super::file_handle::OpenFlags::APPEND) {
            core::cmp::max(file.position, old_size)
        } else {
            file.position
        };
        if file.flags.contains(super::file_handle::OpenFlags::APPEND) {
            file.position = start;
        }
        let len = u32::try_from(data.len()).map_err(|_| Error::FileTooLarge)?;
        let end = start
            .checked_add(len)
            .filter(|&n| n <= file.max)
            .ok_or(Error::FileTooLarge)?;
        if data.is_empty() && start <= old_size {
            file.position = start;
            file.erred = false;
            return Ok(0);
        }
        let prefix_size = core::cmp::min(start, old_size);
        // Anything but a plain append reads the existing chain from the device.
        if start < old_size {
            self.flush_tail(file)?;
        }
        let original = file.chain;
        let prefix = match (original, prefix_size) {
            (Some(source), n) if n != 0 => {
                let block = self
                    .managed
                    .with_read(|io, rcache| {
                        super::ctz::find(io, None, rcache, source.head, source.size, n - 1)
                            .map(|(block, _)| block)
                    })
                    .map_err(|error| {
                        file.erred = true;
                        file.retry_data = true;
                        self.registry.poison();
                        error
                    })?;
                Some(super::open_files::Chain {
                    head: block,
                    size: n,
                })
            }
            _ => None,
        };
        let suffix_start = core::cmp::min(end, old_size);
        let gap = start.saturating_sub(old_size);
        let suffix = old_size - suffix_start;
        let block_size = self.managed.mounted.device.config().block_size;
        let chunk_size = core::cmp::min(block_size, core::cmp::max(gap, suffix) as usize);
        let mut chunk = alloc::vec::Vec::new();
        chunk
            .try_reserve_exact(chunk_size)
            .map_err(|_| Error::NoMemory)?;
        chunk.resize(chunk_size, 0);
        let inline = core::mem::take(&mut file.inline);
        let was_dirty = file.dirty;
        file.chain = prefix;
        // Blocks of `original` must survive for a retry.
        file.fresh = None;
        let mut filling_gap = false;
        let result = (|| {
            if original.is_none() {
                self.append_bytes::<N>(file, &inline[..prefix_size as usize], scratch)?;
            }
            let mut remaining = gap as usize;
            filling_gap = remaining != 0;
            while remaining != 0 {
                let count = core::cmp::min(remaining, chunk.len());
                self.append_bytes::<N>(file, &chunk[..count], scratch)?;
                remaining -= count;
            }
            filling_gap = false;
            self.append_bytes::<N>(file, data, scratch)?;
            if let Some(source) = original {
                let mut offset = suffix_start;
                while offset < old_size {
                    let count = core::cmp::min((old_size - offset) as usize, chunk.len());
                    self.read_chain_exact(source, offset, &mut chunk[..count])?;
                    self.append_bytes::<N>(file, &chunk[..count], scratch)?;
                    offset += count as u32;
                }
            } else {
                self.append_bytes::<N>(file, &inline[suffix_start as usize..], scratch)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            let progress = self.registry.take_append_progress();
            let inline_gap_failure = original.is_none()
                && gap != 0
                && file.chain.is_none()
                && matches!(
                    progress,
                    Some(super::open_files::AppendProgress::BeforeData)
                );
            let gap_progress = if inline_gap_failure {
                gap.min((self.managed.config.file.inline_max as u32).saturating_sub(old_size))
            } else if filling_gap {
                match progress {
                    Some(super::open_files::AppendProgress::Data(progress)) => progress,
                    _ => 0,
                }
            } else {
                0
            };
            // Bytes appended before the failure stay buffered or flushed.
            let partial_append = file
                .chain
                .filter(|chain| start >= old_size && chain.size > old_size);
            let partial_overwrite = file.chain.filter(|chain| {
                start < old_size
                    && chain.size > start
                    && (original.is_some() || chain.size >= old_size)
            });
            let inline_prefix =
                original.is_none() && file.chain.is_some_and(|chain| chain.size == prefix_size);
            // An append leaves the old head in place, though relocation may move it.
            let untouched_append = start >= old_size
                && original.is_some()
                && file.chain.is_some_and(|chain| chain.size == old_size);
            file.retry_data = file.chain == prefix
                || untouched_append
                || inline_prefix
                || partial_append.is_some()
                || partial_overwrite.is_some();
            if let Some(chain) = partial_append {
                file.position = chain.size.saturating_add(gap_progress);
                file.pending_gap = gap_progress;
            } else if let Some(chain) = partial_overwrite {
                file.position = core::cmp::min(chain.size, end);
                file.pending_suffix = original.filter(|source| source.size > chain.size);
            } else if file.retry_data {
                if !untouched_append {
                    file.chain = original;
                    file.tail = Tail::Closed;
                    self.registry.discard_cache(file.id)?;
                }
                file.inline = inline;
                file.dirty = was_dirty;
                if filling_gap || inline_gap_failure {
                    file.position = old_size.saturating_add(gap_progress);
                    file.pending_gap = gap_progress;
                }
            }
            self.poison_unless_full(&error);
            file.erred = true;
            if error == Error::NoSpace {
                self.release_superseded(file)?;
            }
            return Err(error);
        }
        file.erred = false;
        file.retry_data = false;
        file.position = end;
        self.release_superseded(file)?;
        Ok(data.len())
    }

    /// Change the file length while preserving the cursor. Extensions are zero-filled.
    pub fn truncate_append_file<const N: usize>(
        &mut self,
        file: &mut AppendManagedFile<'_, '_>,
        size: u32,
        scratch: &mut super::allocator::RegisteredTraversalScratch<'_>,
    ) -> Result<()> {
        if file.closed {
            return Err(Error::BadFile);
        }
        self.registry.identity(file.id)?;
        if file.pending_suffix.is_some() || file.pending_gap != 0 || !file.flags.writable() {
            return Err(Error::Unsupported);
        }
        if size > file.max {
            return Err(Error::FileTooLarge);
        }
        let old_size = file.size();
        if size < old_size {
            self.flush_tail(file)?;
            if let Some(chain) = file.chain {
                file.chain = if size == 0 {
                    None
                } else {
                    let block = self
                        .managed
                        .with_read(|io, rcache| {
                            super::ctz::find(io, None, rcache, chain.head, chain.size, size - 1)
                                .map(|(block, _)| block)
                        })
                        .map_err(|error| {
                            file.erred = true;
                            self.registry.poison();
                            error
                        })?;
                    Some(super::open_files::Chain { head: block, size })
                };
            } else {
                file.inline.truncate(size as usize);
            }
            file.dirty = true;
        } else if size > old_size {
            let chunk_size = core::cmp::min(
                self.managed.mounted.device.config().block_size,
                (size - old_size) as usize,
            );
            let mut zeros = alloc::vec::Vec::new();
            zeros
                .try_reserve_exact(chunk_size)
                .map_err(|_| Error::NoMemory)?;
            zeros.resize(chunk_size, 0);
            let position = file.position;
            file.position = old_size;
            while file.size() < size {
                let count = core::cmp::min((size - file.size()) as usize, zeros.len());
                self.write_append_file::<N>(file, &zeros[..count], scratch)?;
            }
            file.position = position;
        }
        self.release_superseded(file)
    }

    /// Sync data before publishing metadata, then keep the new chain pinned.
    pub fn sync_append_file(&mut self, file: &mut AppendManagedFile) -> Result<()> {
        if file.closed {
            return Err(Error::BadFile);
        }
        if file.erred {
            return if self.registry.contains_file(file.id) {
                Ok(())
            } else {
                Err(Error::BadFile)
            };
        }
        let identity = self.registry.identity(file.id)?;
        if !file.dirty {
            return Ok(());
        }
        if let Err(error) = self.flush_tail(file) {
            // C marks the file errored; a later write retries the buffered data.
            file.erred = true;
            return Err(error);
        }
        let chain = file.chain;
        if let Some(identity) = identity {
            let config = self.managed.config.file;
            let global = self.managed.mounted.global_state;
            let seed = self.managed.mounted.seed;
            let mut publishing = false;
            let mut data_sync_failed = false;
            let result = self.with_write(|io, rcache, pcache, lookahead, registry| {
                // with_write starts with an empty global program cache.
                if chain.is_some() {
                    if let Err(error) = io.sync(pcache, rcache, true) {
                        data_sync_failed = true;
                        return Err(error);
                    }
                }
                let directory =
                    metadata::fetch(io, rcache, identity.pair, config.disk_version, &mut 0)?;
                let compact = super::file::File::snapshot_requires_compaction(
                    &directory,
                    chain,
                    &file.inline,
                    file.attrs.as_deref().unwrap_or(&[]),
                    config,
                    io.device.config().block_size,
                )?;
                let fixed_root = directory.pair == [0, 1] || directory.pair == [1, 0];
                if compact {
                    use super::allocator::{RegisteredTraversalScratch, TraversalPair};
                    fn scratch<T: Clone>(len: usize, value: T) -> Result<alloc::vec::Vec<T>> {
                        let mut result = alloc::vec::Vec::new();
                        result.try_reserve_exact(len).map_err(|_| Error::NoMemory)?;
                        result.resize(len, value);
                        Ok(result)
                    }
                    let count = registry.block_count() as usize;
                    let mut reserved = scratch(count, 0)?;
                    let mut bitmap = scratch(count.div_ceil(8), 0)?;
                    let mut pairs = scratch(count, TraversalPair::default())?;
                    let mut traversal = RegisteredTraversalScratch {
                        reserved: &mut reserved,
                        bitmap: &mut bitmap,
                        pairs: &mut pairs,
                    };
                    if (!fixed_root || config.block_cycles > 0)
                        && super::allocator::root_expansion_due::<0, _>(
                            io,
                            rcache,
                            &directory,
                            config,
                            registry,
                            &mut traversal,
                        )?
                    {
                        super::allocator::expand_root_registered::<0, _>(
                            io,
                            pcache,
                            rcache,
                            &directory,
                            global,
                            config,
                            seed,
                            lookahead,
                            registry,
                            &mut traversal,
                        )?;
                    } else if !fixed_root {
                        super::allocator::compact_directory_discovering_with_root::<0, _>(
                            io,
                            pcache,
                            rcache,
                            &directory,
                            global,
                            config,
                            seed,
                            lookahead,
                            registry,
                            &mut traversal,
                        )?;
                    }
                    let needed = super::file::File::snapshot_commit_size(
                        chain,
                        file.inline.len(),
                        file.attrs.as_deref().unwrap_or(&[]),
                    )?;
                    split_for_publish::<0, _>(
                        io,
                        pcache,
                        rcache,
                        registry,
                        file.id,
                        needed,
                        global,
                        config,
                        seed,
                        lookahead,
                        &mut traversal,
                    )?;
                }
                registry.metadata_transaction(&[], |registry| {
                    let identity = registry.identity(file.id)?.ok_or(Error::Unsupported)?;
                    let directory =
                        metadata::fetch(io, rcache, identity.pair, config.disk_version, &mut 0)?;
                    let current =
                        super::file::File::open(io, rcache, &directory, Some(global), identity.id)?;
                    // Only this transaction is known to preserve every file ID.
                    // A preceding relocation failure must remain poisoned.
                    publishing = true;
                    current.publish_snapshot(
                        io,
                        pcache,
                        rcache,
                        &directory,
                        chain,
                        &file.inline,
                        file.attrs.as_deref().unwrap_or(&[]),
                        config,
                        seed,
                    )
                })
            });
            if let Err(error) = result {
                if data_sync_failed {
                    return Err(error);
                }
                file.retry_publish = publishing;
                file.erred = true;
                self.registry.poison();
                return Err(error);
            }
        }
        if let Err(error) = self.registry.published(file.id) {
            file.erred = true;
            self.registry.poison();
            return Err(error);
        }
        if let Err(error) = self.registry.set_chains(file.id, chain, None) {
            file.erred = true;
            self.registry.poison();
            return Err(error);
        }
        file.dirty = false;
        Ok(())
    }

    pub fn close_append_file(&mut self, file: &mut AppendManagedFile) -> Result<()> {
        self.sync_append_file(file)?;
        if file.erred {
            if !self.registry.is_poisoned() {
                // Nothing was committed, so the handle's blocks are free again.
                self.registry.published(file.id)?;
                self.registry.unregister(file.id)?;
            }
            file.closed = true;
            return Ok(());
        }
        self.registry.published(file.id)?;
        self.registry.unregister(file.id)?;
        file.closed = true;
        Ok(())
    }
}

/// A read-only file registered for the lifetime of its exclusive mount borrow.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub struct TrackedManagedFile<'handle, 'device, 'slots, 'cache, D: BlockDevice> {
    file: ManagedFile<'handle, 'device, D>,
    registry: &'handle mut super::open_files::Registry<'slots, 'cache>,
    id: super::open_files::FileId,
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl<D: BlockDevice> TrackedManagedFile<'_, '_, '_, '_, D> {
    pub fn size(&self) -> u32 {
        self.file.size()
    }

    pub fn tell(&self) -> u32 {
        self.file.tell()
    }

    pub fn seek(&mut self, offset: i32, whence: super::file_handle::SeekFrom) -> Result<u32> {
        self.file.seek(offset, whence)
    }

    pub fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        self.file.read(out)
    }
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
impl<D: BlockDevice> Drop for TrackedManagedFile<'_, '_, '_, '_, D> {
    fn drop(&mut self) {
        if self.registry.unregister(self.id).is_err() {
            self.registry.poison();
        }
    }
}

/// Create a read-only tracked mount with fresh caller-owned registry slots.
///
/// `incarnation` must be nonzero and never reused by the filesystem's mount
/// owner, including after failed attempts and remounts. This does not perform
/// recovery or make writable operations safe.
pub fn mount_managed_tracked<'device, 'slots, 'cache, D: BlockDevice>(
    device: &'device mut D,
    options: config::Options,
    read: &'device mut [u8],
    program: &'device mut [u8],
    lookahead: &'device mut [u8],
    files: &'slots mut [super::open_files::FileSlot<'cache>],
    reservations: &'slots mut [super::open_files::ReservationSlot],
    incarnation: u64,
) -> Result<TrackedManaged<'device, 'slots, 'cache, D>> {
    let block_count =
        u32::try_from(device.config().block_count).map_err(|_| Error::InvalidConfig)?;
    let registry = super::open_files::Registry::new(files, reservations, block_count, incarnation)?;
    let managed = mount_managed(device, options, read, program, lookahead)?;
    Ok(TrackedManaged { managed, registry })
}

/// Mount a caller-tracked writable lifecycle. The mount starts read-only; call
/// `prepare_write` or `with_write` before mutations. Recovery is performed at
/// the write gate, never implicitly on mount.
pub fn mount_managed_writable<'device, 'slots, 'cache, D: BlockDevice>(
    device: &'device mut D,
    options: config::Options,
    read: &'device mut [u8],
    program: &'device mut [u8],
    lookahead: &'device mut [u8],
    files: &'slots mut [super::open_files::FileSlot<'cache>],
    reservations: &'slots mut [super::open_files::ReservationSlot],
    incarnation: u64,
) -> Result<TrackedManaged<'device, 'slots, 'cache, D>> {
    mount_managed_tracked(
        device,
        options,
        read,
        program,
        lookahead,
        files,
        reservations,
        incarnation,
    )
}
