//! Caller-serialized tracked filesystem with explicit timestamp inputs.

use crate::c_port::{
    allocator::{self, BufferedFilesystemTraversal, RegisteredTraversalScratch},
    attributes::{self, OpenAttribute},
    config,
    file_handle::{OpenFlags, SeekFrom},
    lifecycle::{self, AppendManagedFile, TrackedManaged},
    metadata,
    namespace::{Info, Namespace},
    open_files::{FileSlot, ReservationSlot},
};
use crate::{BlockDevice, Error, Result};

/// File access mode. Mutating opens require a configured eight-byte `t` attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAccess {
    ReadOnly,
    WriteOnly,
    ReadWrite,
}

/// Open settings; invalid combinations are rejected before creating a file.
#[derive(Clone, Copy, Debug)]
pub struct OpenOptions {
    pub access: FileAccess,
    pub create: bool,
    pub exclusive: bool,
    pub truncate: bool,
    pub append: bool,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            access: FileAccess::ReadOnly,
            create: false,
            exclusive: false,
            truncate: false,
            append: false,
        }
    }
}

/// An independent tracked file snapshot. Close it explicitly before unmounting.
#[must_use = "close the file through its filesystem"]
pub struct FirmwareFile<'data, 'attrs> {
    inner: AppendManagedFile<'data, 'attrs>,
    mtime_index: Option<usize>,
}

impl FirmwareFile<'_, '_> {
    pub fn size(&self) -> u32 {
        self.inner.size()
    }
    pub fn tell(&self) -> u32 {
        self.inner.tell()
    }
    pub fn seek(&mut self, offset: i32, from: SeekFrom) -> Result<u32> {
        self.inner.seek(offset, from)
    }
}

/// A writable mount that owns the open-file registry and serializes operations.
/// The caller must not access the underlying device externally until unmount.
pub struct WritableFilesystem<'device, 'slots, 'cache, D: BlockDevice> {
    mount: TrackedManaged<'device, 'slots, 'cache, D>,
}

impl<'device, 'slots, 'cache, D: BlockDevice> WritableFilesystem<'device, 'slots, 'cache, D> {
    /// Mount without formatting. `incarnation` must be nonzero and never reused.
    pub fn mount(
        device: &'device mut D,
        options: config::Options,
        read: &'device mut [u8],
        program: &'device mut [u8],
        lookahead: &'device mut [u8],
        files: &'slots mut [FileSlot<'cache>],
        reservations: &'slots mut [ReservationSlot],
        incarnation: u64,
    ) -> Result<Self> {
        Ok(Self {
            mount: lifecycle::mount_managed_writable(
                device,
                options,
                read,
                program,
                lookahead,
                files,
                reservations,
                incarnation,
            )?,
        })
    }

    /// Recovery, if necessary, runs before the first write and fails closed.
    pub fn make_consistent(&mut self) -> Result<()> {
        self.mount.make_consistent()
    }
    pub fn stat(&mut self, path: &[u8]) -> Result<Info> {
        self.mount.stat(path)
    }
    pub fn open_file_count(&self) -> Result<usize> {
        self.mount.open_file_count()
    }

    /// The caller owns attribute storage until close. Writable opens require
    /// exactly one `t` attribute with an eight-byte buffer. The timestamp is
    /// supplied explicitly to sync/close and committed with the file snapshot.
    pub fn open<'data, 'attrs>(
        &mut self,
        path: &[u8],
        options: OpenOptions,
        cache: &'cache mut [u8],
        attrs: &'data mut [OpenAttribute<'attrs>],
    ) -> Result<FirmwareFile<'data, 'attrs>> {
        let writable = options.access != FileAccess::ReadOnly;
        if (options.exclusive && !options.create)
            || (!writable
                && (options.create || options.exclusive || options.truncate || options.append))
        {
            return Err(Error::Invalid);
        }
        let mut mtime_index = None;
        for (index, attr) in attrs.iter().enumerate() {
            if attr.kind == b't' {
                if mtime_index.is_some() || attr.buffer.len() != 8 {
                    return Err(Error::Invalid);
                }
                mtime_index = Some(index);
            }
        }
        if writable && (mtime_index.is_none() || self.mount.managed().config().attr_max < 8) {
            return Err(Error::InvalidConfig);
        }
        let mut flags = match options.access {
            FileAccess::ReadOnly => OpenFlags::RDONLY,
            FileAccess::WriteOnly => OpenFlags::WRONLY,
            FileAccess::ReadWrite => OpenFlags::RDWR,
        };
        if options.create {
            flags |= OpenFlags::CREATE;
        }
        if options.exclusive {
            flags |= OpenFlags::EXCL;
        }
        if options.truncate {
            flags |= OpenFlags::TRUNC;
        }
        if options.append {
            flags |= OpenFlags::APPEND;
        }
        let inner = self
            .mount
            .open_append_file_configured(path, flags, cache, attrs)?;
        Ok(FirmwareFile {
            inner,
            mtime_index: if writable { mtime_index } else { None },
        })
    }

    pub fn read(&mut self, file: &mut FirmwareFile<'_, '_>, out: &mut [u8]) -> Result<usize> {
        self.mount.read_append_file(&mut file.inner, out)
    }

    /// `N` bounds the number of registered in-flight chains.
    pub fn write<const N: usize>(
        &mut self,
        file: &mut FirmwareFile<'_, '_>,
        data: &[u8],
        scratch: &mut RegisteredTraversalScratch<'_>,
    ) -> Result<usize> {
        self.mount
            .write_append_file::<N>(&mut file.inner, data, scratch)
    }

    pub fn truncate<const N: usize>(
        &mut self,
        file: &mut FirmwareFile<'_, '_>,
        size: u32,
        scratch: &mut RegisteredTraversalScratch<'_>,
    ) -> Result<()> {
        self.mount
            .truncate_append_file::<N>(&mut file.inner, size, scratch)
    }

    /// Publish file data and caller-supplied signed 64-bit little-endian mtime
    /// together. Read-only handles ignore the timestamp.
    pub fn sync(&mut self, file: &mut FirmwareFile<'_, '_>, timestamp: i64) -> Result<()> {
        if let Some(index) = file.mtime_index {
            file.inner
                .set_attribute_buffer(index, &timestamp.to_le_bytes())?;
        }
        self.mount.sync_append_file(&mut file.inner)
    }

    /// Sync and unregister; a failure leaves the handle and mount owned by caller.
    pub fn close(&mut self, file: &mut FirmwareFile<'_, '_>, timestamp: i64) -> Result<()> {
        self.sync(file, timestamp)?;
        self.mount.close_append_file(&mut file.inner)
    }

    /// Create a directory and set its mtime. If the second operation fails the
    /// directory may already exist; the two operations are not atomic.
    pub fn mkdir(&mut self, path: &[u8], timestamp: i64) -> Result<()> {
        if self.mount.managed().config().attr_max < 8 {
            return Err(Error::InvalidConfig);
        }
        self.mount.mkdir_path(path)?;
        self.set_mtime(path, timestamp)
    }

    pub fn rename(&mut self, old: &[u8], new: &[u8]) -> Result<()> {
        self.mount.rename_path(old, new)
    }
    pub fn remove(&mut self, path: &[u8]) -> Result<()> {
        self.mount.remove_path(path)
    }
    pub fn set_mtime(&mut self, path: &[u8], timestamp: i64) -> Result<()> {
        self.mount
            .set_attribute(path, b't', &timestamp.to_le_bytes())
    }

    /// Read an exact eight-byte ESP-compatible timestamp; missing is `None`.
    pub fn mtime(&mut self, path: &[u8]) -> Result<Option<i64>> {
        let managed = self.mount.managed();
        let ns = Namespace {
            root: managed.root().pair,
            disk_version: managed.superblock().version,
            global: Some(managed.global_state()),
        };
        let attr_max = managed.config().attr_max as usize;
        let mut seed = managed.seed();
        self.mount.with_read(|io, rcache| {
            let entry = ns.resolve(io, rcache, path, &mut seed)?;
            let (directory, id) = match entry.parent {
                Some(parent) => (parent, entry.id),
                None => (
                    metadata::fetch(io, rcache, ns.root, ns.disk_version, &mut seed)?,
                    0,
                ),
            };
            let mut value = [0; 8];
            match attributes::get(
                io, rcache, &directory, ns.global, id, b't', attr_max, &mut value,
            ) {
                Ok(8) if attr_max >= 8 => Ok(Some(i64::from_le_bytes(value))),
                Ok(_) => Err(Error::Corrupt),
                Err(Error::NoAttribute) => Ok(None),
                Err(e) => Err(e),
            }
        })
    }

    /// Visit entries without retaining an untracked directory cursor.
    pub fn read_dir(
        &mut self,
        path: &[u8],
        mut visit: impl FnMut(&Info) -> Result<()>,
    ) -> Result<()> {
        let managed = self.mount.managed();
        let ns = Namespace {
            root: managed.root().pair,
            disk_version: managed.superblock().version,
            global: Some(managed.global_state()),
        };
        let mut seed = managed.seed();
        self.mount.with_read(|io, rcache| {
            let mut dir = ns.open_dir(io, rcache, path, &mut seed)?;
            while let Some(entry) = dir.read(io, rcache, &mut seed)? {
                visit(&entry)?;
            }
            Ok(())
        })
    }

    /// Count unique reachable or reserved physical blocks, including all open
    /// in-flight chains; reservations alone are included. Unlike lfs_fs_size,
    /// repeated references are not counted twice. This is not a free-space
    /// guarantee or an estimate of space needed by unsynced inline data.
    /// May run consistency recovery before taking the serialized snapshot.
    pub fn space_blocks<const N: usize>(
        &mut self,
        scratch: &mut RegisteredTraversalScratch<'_>,
    ) -> Result<(u32, u32)> {
        self.mount.prepare_write()?;
        let root = self.mount.managed().root();
        let version = self.mount.managed().superblock().version;
        let total = self.mount.managed().superblock().block_count;
        let used = self.mount.with_write(|io, rcache, _, _, registry| {
            registry.with_snapshot::<N, _>(scratch.reserved, |snapshot| {
                let mut traversal = BufferedFilesystemTraversal {
                    disk_version: version,
                    in_flight: snapshot.chains,
                    reserved: snapshot.reserved,
                    bitmap: scratch.bitmap,
                    pairs: scratch.pairs,
                };
                allocator::count_live_blocks(&mut traversal, io, rcache, &root)
            })
        })?;
        Ok((used, total))
    }

    /// Unmount only after every file is closed; failure returns the mount.
    pub fn try_unmount(self) -> core::result::Result<&'device mut D, Self> {
        match self.mount.try_unmount() {
            Ok(device) => Ok(device),
            Err(mount) => Err(Self { mount }),
        }
    }
}
