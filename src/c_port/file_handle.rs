// Derived from littlefs lfs.c's file operations.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause

//! Bounded, serialized file handles over the low-level file primitives.

use super::{
    BlockIo, Cache,
    allocator::BlockAllocator,
    attributes::{self, OpenAttribute},
    file::{File, FileConfig, validate_name},
    metadata::{self, Directory, GlobalState},
};
use crate::{
    block_device::BlockDevice,
    format::LFS_TYPE_REG,
    types::{Error, Result},
};
use core::ops::{BitOr, BitOrAssign};

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
use super::{mutation, namespace::Namespace};

/// C-compatible open flags. Unsupported combinations fail closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenFlags(pub(super) u32);

impl OpenFlags {
    pub const RDONLY: Self = Self(1);
    pub const WRONLY: Self = Self(2);
    pub const RDWR: Self = Self(3);
    pub const CREATE: Self = Self(0x100);
    pub const EXCL: Self = Self(0x200);
    pub const TRUNC: Self = Self(0x400);
    pub const APPEND: Self = Self(0x800);

    pub(super) fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub(super) fn readable(self) -> bool {
        self.0 & 1 != 0
    }

    pub(super) fn writable(self) -> bool {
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
/// A mutable borrow allows one writer, while shared borrows allow multiple
/// read-only handles. Dropping a dirty handle or a failed publication poisons
/// the tracker; remount/recover before creating a new tracker. Bypassing this
/// API requires external serialization.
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

struct BorrowedAllocator<'a, A>(&'a mut A);

impl<D: BlockDevice, A: BlockAllocator<D>> BlockAllocator<D> for BorrowedAllocator<'_, A> {
    fn begin(&mut self) -> Result<()> {
        self.0.begin()
    }
    fn allocate(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
    ) -> Result<u32> {
        self.0.allocate(io, rcache, directory)
    }
    fn retry_bad_block(&mut self, block: u32) -> bool {
        self.0.retry_bad_block(block)
    }
    fn committed(&mut self) {
        self.0.committed()
    }
    fn failed(&mut self) {
        self.0.failed()
    }
}

fn open_file<D: BlockDevice>(
    tracker: &mut HandleTracker,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &mut Directory,
    global: GlobalState,
    name: &[u8],
    flags: OpenFlags,
    scratch: &mut [u8],
    config: FileConfig,
    seed: u32,
    allocate: impl BlockAllocator<D>,
) -> Result<(Directory, File)> {
    if tracker.poisoned {
        return Err(Error::Unsupported);
    }
    global.require_no_pending_state()?;
    if flags.0 & 3 == 0
        || flags.0 & !0xf03 != 0
        || (!flags.writable()
            && flags.0 & (OpenFlags::CREATE.0 | OpenFlags::TRUNC.0 | OpenFlags::APPEND.0) != 0)
    {
        return Err(Error::Unsupported);
    }
    validate_name(name, config.name_max)?;
    let found = metadata::lookup_name_chain(
        io,
        rcache,
        directory,
        Some(global),
        name,
        config.disk_version,
        &mut { seed },
    )?;
    let segment = found.directory;
    match found.entry_type {
        Some(_) if flags.contains(OpenFlags::CREATE | OpenFlags::EXCL) => Err(Error::AlreadyExists),
        Some(kind) if kind != LFS_TYPE_REG => Err(Error::IsDir),
        Some(_) => Ok((
            segment,
            File::open(io, rcache, &segment, Some(global), found.id)?,
        )),
        None if !flags.contains(OpenFlags::CREATE) => Err(Error::NotFound),
        None => match File::create_in_chain(
            io,
            pcache,
            rcache,
            directory,
            global,
            name,
            &[],
            scratch,
            config,
            seed,
            allocate,
        ) {
            Ok((updated, file)) => {
                let mut segment = segment;
                adopt(directory, &mut segment, updated);
                Ok((segment, file))
            }
            Err(error) => {
                tracker.poisoned = true;
                Err(error)
            }
        },
    }
}

/// Records a committed segment, refreshing the caller's snapshot only when it
/// is the chain head so that the snapshot stays usable for later lookups.
fn adopt(head: &mut Directory, segment: &mut Directory, updated: Directory) {
    // Compaction swaps the pair order.
    if head.pair == updated.pair || head.pair == [updated.pair[1], updated.pair[0]] {
        *head = updated;
    }
    *segment = updated;
}

/// Entire file contents are held in caller storage, not a C-sized cache.
///
/// The directory and tracker are exclusively borrowed until close or drop.
/// Other directory snapshots and low-level mutation APIs must not be used
/// concurrently. Dirty drop does not sync; it poisons the tracker.
#[must_use = "call close to publish buffered changes"]
pub struct FileHandle<'a, 'b> {
    tracker: &'a mut HandleTracker,
    directory: &'a mut Directory,
    /// The chain segment holding the file; equals `directory` when unsplit.
    segment: Directory,
    buffer: &'a mut [u8],
    attrs: Option<&'a mut [OpenAttribute<'b>]>,
    file: File,
    flags: OpenFlags,
    config: FileConfig,
    len: usize,
    pos: u32,
    dirty: bool,
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    tracked: Option<super::open_files::FileId>,
}

impl<'a, 'b> FileHandle<'a, 'b> {
    /// Resolve a path from the supplied namespace and open its final name.
    ///
    /// The namespace must describe the current mounted filesystem. As with
    /// [`Self::open`], all other access must be externally serialized.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn open_path<D: BlockDevice>(
        tracker: &'a mut HandleTracker,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        namespace: &Namespace,
        directory: &'a mut Directory,
        path: &[u8],
        flags: OpenFlags,
        buffer: &'a mut [u8],
        scratch: &mut [u8],
        config: FileConfig,
        seed: &mut u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<Self> {
        if tracker.poisoned {
            return Err(Error::Unsupported);
        }
        mutation::check(namespace, config)?;
        let (parent, name) = mutation::parent(namespace, io, rcache, path, seed)?;
        *directory = parent;
        Self::open(
            tracker,
            io,
            pcache,
            rcache,
            directory,
            namespace.global.unwrap(),
            name,
            flags,
            buffer,
            scratch,
            config,
            *seed,
            allocate,
        )
    }

    /// Open a single name in a directory. `global` must be the complete
    /// normalized mount-time state, not an individual pair's share. The caller
    /// must additionally ensure mount/recovery and allocator safety, and that
    /// `directory` is the head of its split chain, not a later segment.
    /// Creation does not split a full segment.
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
        Self::open_inner(
            tracker, io, pcache, rcache, directory, global, name, flags, buffer, None, 0, scratch,
            config, seed, allocate,
        )
    }

    /// Opens with caller-owned attribute buffers retained until close or drop.
    /// Readable opens load existing attributes; writable opens publish all
    /// attributes on the next dirty sync. `attr_max` is the mounted limit.
    pub fn open_with_attributes<D: BlockDevice>(
        tracker: &'a mut HandleTracker,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &'a mut Directory,
        global: GlobalState,
        name: &[u8],
        flags: OpenFlags,
        buffer: &'a mut [u8],
        attrs: &'a mut [OpenAttribute<'b>],
        attr_max: usize,
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<Self> {
        if attr_max > attributes::ATTR_MAX {
            return Err(Error::InvalidConfig);
        }
        Self::open_inner(
            tracker,
            io,
            pcache,
            rcache,
            directory,
            global,
            name,
            flags,
            buffer,
            Some(attrs),
            attr_max,
            scratch,
            config,
            seed,
            allocate,
        )
    }

    fn open_inner<D: BlockDevice>(
        tracker: &'a mut HandleTracker,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &'a mut Directory,
        global: GlobalState,
        name: &[u8],
        flags: OpenFlags,
        buffer: &'a mut [u8],
        mut attrs: Option<&'a mut [OpenAttribute<'b>]>,
        attr_max: usize,
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<Self> {
        let (segment, file) = open_file(
            tracker, io, pcache, rcache, directory, global, name, flags, scratch, config, seed,
            allocate,
        )?;
        let trunc = flags.contains(OpenFlags::TRUNC);
        if let Some(attrs) = attrs.as_deref_mut() {
            for attr in attrs {
                if flags.readable() {
                    match attributes::read_attribute(
                        io,
                        rcache,
                        &segment,
                        Some(global),
                        file.id(),
                        attr.kind,
                        attr.buffer,
                    ) {
                        Ok(_) | Err(Error::NoAttribute) => {}
                        Err(error) => return Err(error),
                    }
                }
                if flags.writable() && attr.buffer.len() > attr_max {
                    return Err(Error::NoSpace);
                }
            }
        }
        let len = if trunc { 0 } else { file.size() as usize };
        if len > config.file_max as usize {
            return Err(Error::FileTooLarge);
        }
        if len > buffer.len() {
            return Err(Error::NoSpace);
        }
        if file.read_at(io, rcache, &segment, 0, &mut buffer[..len])? != len {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            tracker,
            directory,
            segment,
            buffer,
            dirty: trunc || (flags.writable() && attrs.as_ref().is_some_and(|a| !a.is_empty())),
            attrs,
            file,
            flags,
            config,
            len,
            pos: 0,
            #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
            tracked: None,
        })
    }

    /// Register this exact handle before any tracked mutation can occur.
    /// Once attached, publish and close only through the tracked methods.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn register_tracked<'cache, D: BlockDevice>(
        &mut self,
        mount: &mut super::lifecycle::TrackedManaged<'_, '_, 'cache, D>,
        cache: &'cache mut [u8],
    ) -> Result<()> {
        if self.tracker.poisoned || self.tracked.is_some() {
            return Err(Error::Unsupported);
        }
        self.tracked =
            Some(mount.register_legacy_snapshot(&self.segment, self.file, self.config, cache)?);
        Ok(())
    }

    /// Publish this handle using its current registered identity.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn sync_tracked<const N: usize, D: BlockDevice>(
        &mut self,
        mount: &mut super::lifecycle::TrackedManaged<'_, '_, '_, D>,
        scratch: &mut [u8],
        traversal: super::allocator::RegisteredTraversalScratch<'_>,
    ) -> Result<()> {
        if self.tracker.poisoned {
            return Err(Error::Unsupported);
        }
        let id = self.tracked.ok_or(Error::BadFile)?;
        let mut view = super::lifecycle::BufferedManagedFile {
            id,
            buffer: self.buffer,
            attrs: self.attrs.as_deref_mut().unwrap_or(&mut []),
            flags: self.flags,
            max: self.config.file_max,
            len: self.len,
            pos: self.pos,
            dirty: self.dirty,
            erred: false,
            closed: false,
        };
        let result = mount.sync_buffered_file::<N>(&mut view, scratch, traversal);
        self.dirty = view.dirty;
        if view.erred {
            self.tracker.poisoned = true;
        }
        result
    }

    /// Sync and unregister this handle from its mount.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn close_tracked<const N: usize, D: BlockDevice>(
        mut self,
        mount: &mut super::lifecycle::TrackedManaged<'_, '_, '_, D>,
        scratch: &mut [u8],
        traversal: super::allocator::RegisteredTraversalScratch<'_>,
    ) -> Result<()> {
        self.sync_tracked::<N, D>(mount, scratch, traversal)?;
        mount
            .registry_mut()
            .unregister(self.tracked.ok_or(Error::BadFile)?)?;
        self.tracked = None;
        Ok(())
    }

    pub fn tell(&self) -> u32 {
        self.pos
    }
    pub fn size(&self) -> u32 {
        self.len as u32
    }

    /// Editing an attribute after sync does not itself dirty the file.
    pub fn attribute_buffer_mut(&mut self, index: usize) -> Option<&mut [u8]> {
        self.attrs
            .as_deref_mut()?
            .get_mut(index)
            .map(|a| &mut *a.buffer)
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
        mut allocate: impl BlockAllocator<D>,
    ) -> Result<()> {
        if self.tracker.poisoned {
            return Err(Error::Unsupported);
        }
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if self.tracked.is_some() {
            return Err(Error::Unsupported);
        }
        if !self.dirty {
            return Ok(());
        }
        let result = (|| {
            if self.attrs.is_some() {
                rcache.drop_contents();
                let mut current_seed = seed;
                let current = metadata::fetch(
                    io,
                    rcache,
                    self.segment.pair,
                    self.config.disk_version,
                    &mut current_seed,
                )?;
                if current != self.segment {
                    return Err(Error::Unsupported);
                }
            }
            self.file.rewrite(
                io,
                pcache,
                rcache,
                &self.segment,
                self.len,
                scratch,
                self.config,
                seed,
                self.attrs.as_deref().unwrap_or(&[]),
                |_, _, offset, out| {
                    let end = offset.checked_add(out.len()).ok_or(Error::NoSpace)?;
                    out.copy_from_slice(self.buffer.get(offset..end).ok_or(Error::Corrupt)?);
                    Ok(())
                },
                &mut allocate,
            )
        })();
        match result {
            Ok((directory, file)) => {
                adopt(self.directory, &mut self.segment, directory);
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

impl Drop for FileHandle<'_, '_> {
    fn drop(&mut self) {
        if self.dirty {
            self.tracker.poisoned = true;
        }
    }
}

/// A read-only handle that may coexist with other `ReadFileHandle`s using the
/// same tracker. Safe Rust excludes the writable handle APIs until every
/// reader is dropped. All other filesystem access must still be serialized
/// externally, and every directory snapshot must remain current. In allocation-
/// enabled builds, attach with `register_tracked` before concurrent mutations.
pub struct ReadFileHandle<'a> {
    _tracker: &'a HandleTracker,
    /// Holds the caller's snapshot borrowed while `segment` is in use.
    _directory: &'a Directory,
    segment: Directory,
    file: File,
    config: FileConfig,
    pos: u32,
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    tracked: Option<super::lifecycle::AppendManagedFile<'static, 'static>>,
}

impl<'a> ReadFileHandle<'a> {
    /// Open a single name in a directory, given the head of its split chain.
    pub fn open<D: BlockDevice>(
        tracker: &'a HandleTracker,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &'a Directory,
        global: GlobalState,
        name: &[u8],
        config: FileConfig,
    ) -> Result<Self> {
        if tracker.poisoned {
            return Err(Error::Unsupported);
        }
        global.require_no_pending_state()?;
        validate_name(name, config.name_max)?;
        let found = metadata::lookup_name_chain(
            io,
            rcache,
            directory,
            Some(global),
            name,
            config.disk_version,
            &mut 0,
        )?;
        let file = match found.entry_type {
            None => return Err(Error::NotFound),
            Some(kind) if kind != LFS_TYPE_REG => return Err(Error::IsDir),
            Some(_) => File::open(io, rcache, &found.directory, Some(global), found.id)?,
        };
        if file.size() > config.file_max {
            return Err(Error::FileTooLarge);
        }
        Ok(Self {
            _tracker: tracker,
            _directory: directory,
            segment: found.directory,
            file,
            config,
            pos: 0,
            #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
            tracked: None,
        })
    }

    /// Resolve a path and open its final name.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn open_path<D: BlockDevice>(
        tracker: &'a HandleTracker,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        namespace: &Namespace,
        directory: &'a mut Directory,
        path: &[u8],
        config: FileConfig,
        seed: &mut u32,
    ) -> Result<Self> {
        if tracker.poisoned {
            return Err(Error::Unsupported);
        }
        mutation::check(namespace, config)?;
        let (parent, name) = mutation::parent(namespace, io, rcache, path, seed)?;
        *directory = parent;
        Self::open(
            tracker,
            io,
            rcache,
            directory,
            namespace.global.unwrap(),
            name,
            config,
        )
    }

    /// Attach this open handle before any tracked mutation can occur.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn register_tracked<'cache, D: BlockDevice>(
        &mut self,
        mount: &mut super::lifecycle::TrackedManaged<'_, '_, 'cache, D>,
        cache: &'cache mut [u8],
    ) -> Result<()> {
        if self._tracker.poisoned || self.tracked.is_some() {
            return Err(Error::Unsupported);
        }
        self.tracked = Some(mount.register_legacy_direct(
            &self.segment,
            self.file,
            self.config,
            OpenFlags::RDONLY,
            self.pos,
            cache,
        )?);
        Ok(())
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn read_tracked<D: BlockDevice>(
        &mut self,
        mount: &mut super::lifecycle::TrackedManaged<'_, '_, '_, D>,
        out: &mut [u8],
    ) -> Result<usize> {
        mount.read_append_file(self.tracked.as_mut().ok_or(Error::BadFile)?, out)
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn close_tracked<D: BlockDevice>(
        mut self,
        mount: &mut super::lifecycle::TrackedManaged<'_, '_, '_, D>,
    ) -> Result<()> {
        mount.close_append_file(self.tracked.as_mut().ok_or(Error::BadFile)?)
    }

    pub fn tell(&self) -> u32 {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if let Some(file) = &self.tracked {
            return file.tell();
        }
        self.pos
    }
    pub fn size(&self) -> u32 {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if let Some(file) = &self.tracked {
            return file.size();
        }
        self.file.size()
    }
    pub fn rewind(&mut self) {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if let Some(file) = &mut self.tracked {
            let _ = file.seek(0, SeekFrom::Start);
            return;
        }
        self.pos = 0;
    }

    pub fn seek(&mut self, offset: i32, whence: SeekFrom) -> Result<u32> {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if let Some(file) = &mut self.tracked {
            return file.seek(offset, whence).map_err(|error| {
                if error == Error::Invalid {
                    Error::OutOfBounds
                } else {
                    error
                }
            });
        }
        let base = match whence {
            SeekFrom::Start => 0,
            SeekFrom::Current => i64::from(self.pos),
            SeekFrom::End => i64::from(self.file.size()),
        };
        let next = base + i64::from(offset);
        if next < 0 || next > i64::from(self.config.file_max) {
            return Err(Error::OutOfBounds);
        }
        self.pos = next as u32;
        Ok(self.pos)
    }

    pub fn read<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        out: &mut [u8],
    ) -> Result<usize> {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if self.tracked.is_some() {
            return Err(Error::Unsupported);
        }
        let count = self
            .file
            .read_at(io, rcache, &self.segment, self.pos as usize, out)?;
        self.pos += count as u32;
        Ok(count)
    }
}

/// Serialized, bounded-memory, write-through handle.
///
/// Unlike C's buffered handle, each nonempty write and truncate publishes
/// immediately, rebuilding the CTZ chain with bounded scratch. This is not an
/// incremental CTZ writer and does not provide C's sync visibility semantics.
/// The tracker and directory must be shared exclusively across all operations,
/// including other APIs. A failed mutation poisons the tracker. In allocation-
/// enabled builds, `register_tracked` switches this handle to registered COW
/// operations that publish on sync or close rather than on each write.
pub struct DirectFileHandle<'a> {
    tracker: &'a mut HandleTracker,
    directory: &'a mut Directory,
    segment: Directory,
    file: File,
    flags: OpenFlags,
    config: FileConfig,
    pos: u32,
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    tracked: Option<super::lifecycle::AppendManagedFile<'static, 'static>>,
}

impl<'a> DirectFileHandle<'a> {
    /// Open a single name in a directory. Truncation is published
    /// during open. The same allocator and serialization requirements as
    /// [`FileHandle::open`] apply.
    pub fn open<D: BlockDevice>(
        tracker: &'a mut HandleTracker,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        directory: &'a mut Directory,
        global: GlobalState,
        name: &[u8],
        flags: OpenFlags,
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        mut allocate: impl BlockAllocator<D>,
    ) -> Result<Self> {
        let (mut segment, mut file) = open_file(
            tracker,
            io,
            pcache,
            rcache,
            directory,
            global,
            name,
            flags,
            scratch,
            config,
            seed,
            BorrowedAllocator(&mut allocate),
        )?;
        if file.size() > config.file_max {
            return Err(Error::FileTooLarge);
        }
        if flags.contains(OpenFlags::TRUNC) && file.size() != 0 {
            match file.truncate(
                io,
                pcache,
                rcache,
                &segment,
                0,
                scratch,
                config,
                seed,
                BorrowedAllocator(&mut allocate),
            ) {
                Ok((updated, truncated)) => {
                    adopt(directory, &mut segment, updated);
                    file = truncated;
                }
                Err(error) => {
                    tracker.poisoned = true;
                    return Err(error);
                }
            }
        }
        Ok(Self {
            tracker,
            directory,
            segment,
            file,
            flags,
            config,
            pos: 0,
            #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
            tracked: None,
        })
    }

    /// Resolve a path from the current namespace and open its final name.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn open_path<D: BlockDevice>(
        tracker: &'a mut HandleTracker,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        namespace: &Namespace,
        directory: &'a mut Directory,
        path: &[u8],
        flags: OpenFlags,
        scratch: &mut [u8],
        config: FileConfig,
        seed: &mut u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<Self> {
        if tracker.poisoned {
            return Err(Error::Unsupported);
        }
        mutation::check(namespace, config)?;
        let (parent, name) = mutation::parent(namespace, io, rcache, path, seed)?;
        *directory = parent;
        Self::open(
            tracker,
            io,
            pcache,
            rcache,
            directory,
            namespace.global.unwrap(),
            name,
            flags,
            scratch,
            config,
            *seed,
            allocate,
        )
    }

    /// Attach this open handle before any tracked mutation can occur.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn register_tracked<'cache, D: BlockDevice>(
        &mut self,
        mount: &mut super::lifecycle::TrackedManaged<'_, '_, 'cache, D>,
        cache: &'cache mut [u8],
    ) -> Result<()> {
        if self.tracker.poisoned || self.tracked.is_some() {
            return Err(Error::Unsupported);
        }
        self.tracked = Some(mount.register_legacy_direct(
            &self.segment,
            self.file,
            self.config,
            self.flags,
            self.pos,
            cache,
        )?);
        Ok(())
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn read_tracked<D: BlockDevice>(
        &mut self,
        mount: &mut super::lifecycle::TrackedManaged<'_, '_, '_, D>,
        out: &mut [u8],
    ) -> Result<usize> {
        mount.read_append_file(self.tracked.as_mut().ok_or(Error::BadFile)?, out)
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn write_tracked<const N: usize, D: BlockDevice>(
        &mut self,
        mount: &mut super::lifecycle::TrackedManaged<'_, '_, '_, D>,
        data: &[u8],
        scratch: &mut super::allocator::RegisteredTraversalScratch<'_>,
    ) -> Result<usize> {
        mount.write_append_file::<N>(self.tracked.as_mut().ok_or(Error::BadFile)?, data, scratch)
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn truncate_tracked<const N: usize, D: BlockDevice>(
        &mut self,
        mount: &mut super::lifecycle::TrackedManaged<'_, '_, '_, D>,
        size: u32,
        scratch: &mut super::allocator::RegisteredTraversalScratch<'_>,
    ) -> Result<()> {
        mount.truncate_append_file::<N>(self.tracked.as_mut().ok_or(Error::BadFile)?, size, scratch)
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn sync_tracked<D: BlockDevice>(
        &mut self,
        mount: &mut super::lifecycle::TrackedManaged<'_, '_, '_, D>,
    ) -> Result<()> {
        mount.sync_append_file(self.tracked.as_mut().ok_or(Error::BadFile)?)
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn close_tracked<D: BlockDevice>(
        mut self,
        mount: &mut super::lifecycle::TrackedManaged<'_, '_, '_, D>,
    ) -> Result<()> {
        mount.close_append_file(self.tracked.as_mut().ok_or(Error::BadFile)?)
    }

    pub fn tell(&self) -> u32 {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if let Some(file) = &self.tracked {
            return file.tell();
        }
        self.pos
    }
    pub fn size(&self) -> u32 {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if let Some(file) = &self.tracked {
            return file.size();
        }
        self.file.size()
    }
    pub fn rewind(&mut self) {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if let Some(file) = &mut self.tracked {
            let _ = file.seek(0, SeekFrom::Start);
            return;
        }
        self.pos = 0;
    }

    pub fn seek(&mut self, offset: i32, whence: SeekFrom) -> Result<u32> {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if let Some(file) = &mut self.tracked {
            return file.seek(offset, whence).map_err(|error| {
                if error == Error::Invalid {
                    Error::OutOfBounds
                } else {
                    error
                }
            });
        }
        let base = match whence {
            SeekFrom::Start => 0,
            SeekFrom::Current => i64::from(self.pos),
            SeekFrom::End => i64::from(self.file.size()),
        };
        let next = base + i64::from(offset);
        if next < 0 || next > i64::from(self.config.file_max) {
            return Err(Error::OutOfBounds);
        }
        self.pos = next as u32;
        Ok(self.pos)
    }

    pub fn read<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        out: &mut [u8],
    ) -> Result<usize> {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if self.tracked.is_some() {
            return Err(Error::Unsupported);
        }
        if self.tracker.poisoned || !self.flags.readable() {
            return Err(Error::Unsupported);
        }
        let count = self
            .file
            .read_at(io, rcache, &self.segment, self.pos as usize, out)?;
        self.pos += count as u32;
        Ok(count)
    }

    pub fn write<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        data: &[u8],
        scratch: &mut [u8],
        seed: u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<usize> {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if self.tracked.is_some() {
            return Err(Error::Unsupported);
        }
        if self.tracker.poisoned || !self.flags.writable() {
            return Err(Error::Unsupported);
        }
        let start = if self.flags.contains(OpenFlags::APPEND) {
            core::cmp::max(self.pos, self.file.size())
        } else {
            self.pos
        };
        let end = (start as usize)
            .checked_add(data.len())
            .ok_or(Error::FileTooLarge)?;
        if end > self.config.file_max as usize {
            return Err(Error::FileTooLarge);
        }
        if data.is_empty() {
            return Ok(0);
        }
        match self.file.write_at(
            io,
            pcache,
            rcache,
            &self.segment,
            start as usize,
            data,
            scratch,
            self.config,
            seed,
            allocate,
        ) {
            Ok((directory, file)) => {
                adopt(self.directory, &mut self.segment, directory);
                self.file = file;
                self.pos = end as u32;
                Ok(data.len())
            }
            Err(error) => {
                self.tracker.poisoned = true;
                Err(error)
            }
        }
    }

    pub fn truncate<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        size: u32,
        scratch: &mut [u8],
        seed: u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<()> {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if self.tracked.is_some() {
            return Err(Error::Unsupported);
        }
        if self.tracker.poisoned || !self.flags.writable() {
            return Err(Error::Unsupported);
        }
        if size > self.config.file_max {
            return Err(Error::FileTooLarge);
        }
        match self.file.truncate(
            io,
            pcache,
            rcache,
            &self.segment,
            size as usize,
            scratch,
            self.config,
            seed,
            allocate,
        ) {
            Ok((directory, file)) => {
                adopt(self.directory, &mut self.segment, directory);
                self.file = file;
                Ok(())
            }
            Err(error) => {
                self.tracker.poisoned = true;
                Err(error)
            }
        }
    }

    /// Writes are already published; closing releases the serialized borrow.
    pub fn close(self) -> Result<()> {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if self.tracked.is_some() {
            return Err(Error::Unsupported);
        }
        if self.tracker.poisoned {
            Err(Error::Unsupported)
        } else {
            Ok(())
        }
    }
}
