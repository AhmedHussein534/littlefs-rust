//! Experimental firmware partition and filesystem adapters.
//!
//! Mounting never formats; writable operations may perform supported recovery.
//! The caller must exclude external access throughout a mount.

use crate::{BlockDevice, Config, Error, Result};

mod flash_partition;
pub use flash_partition::{FlashPartition, FlashStorage};

#[cfg(any(feature = "std", not(feature = "no-alloc")))]
mod writable;
#[cfg(any(feature = "std", not(feature = "no-alloc")))]
pub use writable::{FileAccess, FirmwareFile, OpenOptions, WritableFilesystem};

/// Byte-addressed, synchronous storage. A successful read must fill `out`.
///
/// Implementations must reject invalid addresses and map hardware failures to
/// an error. Interior mutability may be used for HALs requiring mutable access.
pub trait ReadStorage {
    fn capacity(&self) -> usize;
    fn read_at(&self, offset: usize, out: &mut [u8]) -> Result<()>;
}

/// A checked, partition-relative, read-only view over byte-addressed storage.
pub struct ReadPartition<S> {
    storage: S,
    start: usize,
    config: Config,
    read_size: usize,
}

impl<S: ReadStorage> ReadPartition<S> {
    /// The partition must fit in storage, contain whole blocks, and have a
    /// start and block size aligned to the physical read granularity.
    pub fn new(
        storage: S,
        start: usize,
        length: usize,
        block_size: usize,
        read_size: usize,
    ) -> Result<Self> {
        if block_size == 0
            || read_size == 0
            || length == 0
            || start % read_size != 0
            || block_size % read_size != 0
            || length % block_size != 0
            || start
                .checked_add(length)
                .is_none_or(|end| end > storage.capacity())
        {
            return Err(Error::InvalidConfig);
        }
        Ok(Self {
            storage,
            start,
            config: Config {
                block_size,
                block_count: length / block_size,
            },
            read_size,
        })
    }

    pub fn into_inner(self) -> S {
        self.storage
    }
}

impl<S: ReadStorage> BlockDevice for ReadPartition<S> {
    fn config(&self) -> Config {
        self.config
    }

    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
        if block as usize >= self.config.block_count
            || off
                .checked_add(out.len())
                .is_none_or(|end| end > self.config.block_size)
        {
            return Err(Error::OutOfBounds);
        }
        if off % self.read_size != 0 || out.len() % self.read_size != 0 {
            return Err(Error::InvalidConfig);
        }
        let address = (block as usize)
            .checked_mul(self.config.block_size)
            .and_then(|base| base.checked_add(off))
            .and_then(|relative| self.start.checked_add(relative))
            .ok_or(Error::OutOfBounds)?;
        self.storage.read_at(address, out)
    }

    fn prog(&mut self, _: u32, _: usize, _: &[u8]) -> Result<()> {
        Err(Error::Unsupported)
    }

    fn erase(&mut self, _: u32) -> Result<()> {
        Err(Error::Unsupported)
    }
}

#[cfg(any(feature = "std", not(feature = "no-alloc")))]
mod mounted {
    use crate::{
        BlockDevice, Error, ReadOnly, Result,
        c_port::{
            BlockIo, Cache, Geometry, admin, attributes,
            file::File,
            lifecycle::{self, Options, Superblock},
            metadata,
            namespace::{EntryKind, Info, Namespace},
        },
    };

    /// A read-only path adapter. It holds the device borrow until dropped.
    ///
    /// Namespace operations allocate and require caller-owned cache buffers.
    /// Other handles must not modify the device during the mount. Pending
    /// global state is rejected rather than recovered; no consistency repair
    /// or writable-mount safety is implied.
    pub struct ReadFilesystem<'a, D: BlockDevice> {
        device: ReadOnly<'a, D>,
        geometry: Geometry,
        namespace: Namespace,
        seed: u32,
        superblock: Superblock,
        options: Options,
        attr_max: usize,
    }

    impl<'a, D: BlockDevice> ReadFilesystem<'a, D> {
        pub fn mount(
            device: &'a mut D,
            options: Options,
            read_buffer: &mut [u8],
            program_buffer: &mut [u8],
        ) -> Result<Self> {
            let mut view = ReadOnly::new(device);
            let mounted = lifecycle::mount(&mut view, options, read_buffer, program_buffer)?;
            mounted.global_state.require_no_pending_state()?;
            let namespace = Namespace {
                root: mounted.root.pair,
                disk_version: mounted.superblock.version,
                global: Some(mounted.global_state),
            };
            let seed = mounted.seed;
            let superblock = mounted.superblock;
            let attr_max = mounted.limits.attr_max as usize;
            mounted.unmount();
            Ok(Self {
                device: view,
                geometry: options.geometry,
                namespace,
                seed,
                superblock,
                options,
                attr_max,
            })
        }

        pub fn superblock(&self) -> Superblock {
            self.superblock
        }

        /// Return C `lfs_fs_size` counts in blocks and total capacity in blocks.
        /// Repeated references count repeatedly. Requires a stable device and no
        /// unpublished open files; this read-only mount enforces neither against
        /// external aliases. I/O or metadata corruption is returned as an error.
        pub fn space_blocks(&mut self, read: &mut [u8], program: &mut [u8]) -> Result<(u32, u32)> {
            let used = admin::size(&mut self.device, self.options, read, program)?;
            Ok((used, self.superblock.block_count))
        }

        /// Read the ESP VFS `'t'` attribute as an eight-byte little-endian
        /// signed timestamp. Missing or differently sized attributes fail closed.
        /// This does not update timestamps or implement a clock/nonce policy.
        pub fn mtime(&mut self, path: &[u8], read: &mut [u8]) -> Result<i64> {
            if read.len() != self.geometry.cache_size {
                return Err(Error::InvalidConfig);
            }
            let mut io = BlockIo::new(&mut self.device, self.geometry)?;
            let mut cache = Cache::new(read);
            let entry = self
                .namespace
                .resolve(&mut io, &mut cache, path, &mut self.seed)?;
            let (directory, id) = match entry.parent {
                Some(parent) => (parent, entry.id),
                None => (
                    metadata::fetch(
                        &mut io,
                        &mut cache,
                        self.namespace.root,
                        self.namespace.disk_version,
                        &mut self.seed,
                    )?,
                    0,
                ),
            };
            let mut value = [0; 8];
            let size = attributes::get(
                &mut io,
                &mut cache,
                &directory,
                self.namespace.global,
                id,
                b't',
                self.attr_max,
                &mut value,
            )?;
            if size != value.len() || self.attr_max < value.len() {
                return Err(Error::Corrupt);
            }
            Ok(i64::from_le_bytes(value))
        }

        /// Paths are littlefs byte paths, not VFS paths prefixed by `/littlefs`.
        pub fn stat(&mut self, path: &[u8], read_buffer: &mut [u8]) -> Result<Info> {
            if read_buffer.len() != self.geometry.cache_size {
                return Err(Error::InvalidConfig);
            }
            let mut io = BlockIo::new(&mut self.device, self.geometry)?;
            let mut cache = Cache::new(read_buffer);
            self.namespace
                .stat(&mut io, &mut cache, path, &mut self.seed)
        }

        /// Resolve and read a file without retaining a stale file descriptor.
        pub fn read_at(
            &mut self,
            path: &[u8],
            offset: usize,
            out: &mut [u8],
            read_buffer: &mut [u8],
        ) -> Result<usize> {
            if read_buffer.len() != self.geometry.cache_size {
                return Err(Error::InvalidConfig);
            }
            let mut io = BlockIo::new(&mut self.device, self.geometry)?;
            let mut cache = Cache::new(read_buffer);
            let entry = self
                .namespace
                .resolve(&mut io, &mut cache, path, &mut self.seed)?;
            if entry.kind != EntryKind::File {
                return Err(Error::IsDir);
            }
            let parent = entry.parent.ok_or(Error::Corrupt)?;
            let file = File::open(
                &mut io,
                &mut cache,
                &parent,
                self.namespace.global,
                entry.id,
            )?;
            file.read_at(&mut io, &mut cache, &parent, offset, out)
        }

        /// Visit entries including `.` and `..`, with no cursor escaping the mount.
        pub fn read_dir(
            &mut self,
            path: &[u8],
            read_buffer: &mut [u8],
            mut visit: impl FnMut(Info) -> Result<()>,
        ) -> Result<()> {
            if read_buffer.len() != self.geometry.cache_size {
                return Err(Error::InvalidConfig);
            }
            let mut io = BlockIo::new(&mut self.device, self.geometry)?;
            let mut cache = Cache::new(read_buffer);
            let mut dir = self
                .namespace
                .open_dir(&mut io, &mut cache, path, &mut self.seed)?;
            while let Some(info) = dir.read(&mut io, &mut cache, &mut self.seed)? {
                visit(info)?;
            }
            Ok(())
        }
    }
}

#[cfg(any(feature = "std", not(feature = "no-alloc")))]
pub use mounted::ReadFilesystem;
