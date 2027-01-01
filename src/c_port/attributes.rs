// Derived from littlefs lfs.c's user-attribute operations.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// See LICENSE-littlefs for the full license.

//! User attributes on entries in an already-fetched metadata pair.
//!
//! The caller resolves paths, including the root entry, and supplies its ID
//! and current global move state. IDs and directories must be refreshed after
//! mutations. Writable opens require exclusive, caller-coordinated access.

use super::{
    BlockIo, Cache,
    allocator::BlockAllocator,
    commit::Source,
    file::{self, File, FileConfig},
    metadata::{self, Directory, GlobalState, Query},
};
use crate::{
    block_device::BlockDevice,
    format::{LFS_TYPE_DIR, LFS_TYPE_REG, LFS_TYPE_SUPERBLOCK, LFS_TYPE_USERATTR, Tag},
    types::{Error, Result},
};

/// Largest on-disk user attribute; the mounted filesystem may impose less.
pub const ATTR_MAX: usize = 1022;

fn query(id: u16, kind: u8) -> Query {
    Query {
        mask: (0x7ff << 20) | (0x3ff << 10),
        tag: Tag::new(LFS_TYPE_USERATTR + u16::from(kind), id, 0).0,
        offset: 0,
    }
}

fn validate_entry<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    id: u16,
) -> Result<()> {
    if id >= directory.count || id >= 0x3ff {
        return Err(Error::NotFound);
    }
    for kind in [LFS_TYPE_REG, LFS_TYPE_DIR, LFS_TYPE_SUPERBLOCK] {
        if kind == LFS_TYPE_SUPERBLOCK && id != 0 {
            continue;
        }
        let tag = Tag::new(kind, id, 0);
        match metadata::find_tag(
            io,
            rcache,
            directory,
            global,
            Query {
                mask: tag.lookup_mask().0,
                tag: tag.0,
                offset: 0,
            },
        ) {
            Ok(_) => return Ok(()),
            Err(Error::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    Err(Error::NotFound)
}

pub(super) fn read_attribute<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    id: u16,
    kind: u8,
    out: &mut [u8],
) -> Result<usize> {
    let tag = metadata::get_slice(io, rcache, directory, global, query(id, kind), out).map_err(
        |error| {
            if error == Error::NotFound {
                Error::NoAttribute
            } else {
                error
            }
        },
    )?;
    Ok(Tag(tag).size() as usize)
}

/// Reads an attribute, returning its actual size even if `out` is shorter.
/// The copied region is zero-padded, up to `min(out.len(), attr_max)`.
pub fn get<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    id: u16,
    kind: u8,
    attr_max: usize,
    out: &mut [u8],
) -> Result<usize> {
    if attr_max > ATTR_MAX {
        return Err(Error::InvalidConfig);
    }
    validate_entry(io, rcache, directory, global, id)?;
    let len = out.len().min(attr_max);
    read_attribute(io, rcache, directory, global, id, kind, &mut out[..len])
}

/// A caller-owned attribute buffer to load when opening a file for reading.
pub struct OpenAttribute<'a> {
    pub kind: u8,
    pub buffer: &'a mut [u8],
}

/// Opens an existing file and loads requested attributes as C's read-open does.
/// Missing attributes leave their buffers unchanged.
pub fn open_read<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    id: u16,
    attrs: &mut [OpenAttribute<'_>],
) -> Result<File> {
    let file = File::open(io, rcache, directory, global, id)?;
    for attr in attrs {
        match read_attribute(io, rcache, directory, global, id, attr.kind, attr.buffer) {
            Ok(_) | Err(Error::NoAttribute) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(file)
}

/// An existing file opened for writable attributes.
///
/// The caller must exclusively coordinate the filesystem and keep the entry,
/// global state and allocation view stable until this handle is closed. This
/// low-level handle cannot track renames, removes, other open files or external
/// device writes. Dropping it does not sync.
pub struct WritableOpen<'a, 'b> {
    file: File,
    directory: Directory,
    attrs: &'a mut [OpenAttribute<'b>],
    dirty: bool,
    failed: bool,
}

/// Opens an existing file for writing; when `read` is true, loads attributes
/// first. Missing attributes leave their buffers unchanged. Attribute buffers
/// are sampled at the next dirty sync, not at open.
pub fn open_writable<'a, 'b, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    id: u16,
    attrs: &'a mut [OpenAttribute<'b>],
    attr_max: usize,
    read: bool,
) -> Result<WritableOpen<'a, 'b>> {
    if attr_max > ATTR_MAX {
        return Err(Error::InvalidConfig);
    }
    let file = File::open(io, rcache, directory, global, id)?;
    for attr in attrs.iter_mut() {
        if read {
            match read_attribute(io, rcache, directory, global, id, attr.kind, attr.buffer) {
                Ok(_) | Err(Error::NoAttribute) => {}
                Err(error) => return Err(error),
            }
        }
        if attr.buffer.len() > attr_max {
            return Err(Error::NoSpace);
        }
    }
    let dirty = !attrs.is_empty();
    Ok(WritableOpen {
        file,
        directory: *directory,
        attrs,
        dirty,
        failed: false,
    })
}

impl WritableOpen<'_, '_> {
    /// Accesses a caller-owned attribute buffer without marking a clean file
    /// dirty, matching C's behavior after a successful sync.
    pub fn buffer_mut(&mut self, index: usize) -> Option<&mut [u8]> {
        self.attrs.get_mut(index).map(|attr| &mut *attr.buffer)
    }

    pub fn file(&self) -> File {
        self.file
    }

    pub fn directory(&self) -> Directory {
        self.directory
    }

    fn check_current<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        config: FileConfig,
        seed: u32,
    ) -> Result<()> {
        if self.failed {
            return Err(Error::Unsupported);
        }
        let mut current_seed = seed;
        rcache.drop_contents();
        let current = metadata::fetch(
            io,
            rcache,
            self.directory.pair,
            config.disk_version,
            &mut current_seed,
        )?;
        if current != self.directory {
            return Err(Error::Unsupported);
        }
        Ok(())
    }

    /// Atomically replaces the whole file and publishes all configured
    /// attributes in the same metadata commit. This is an immediate sync,
    /// not a buffered C-style write.
    pub fn replace<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        data: &[u8],
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        mut allocate: impl BlockAllocator<D>,
    ) -> Result<()> {
        let result = (|| {
            self.check_current(io, rcache, config, seed)?;
            self.file.rewrite(
                io,
                pcache,
                rcache,
                &self.directory,
                data.len(),
                scratch,
                config,
                seed,
                self.attrs,
                |_, _, offset, out| {
                    let end = offset.checked_add(out.len()).ok_or(Error::NoSpace)?;
                    out.copy_from_slice(data.get(offset..end).ok_or(Error::Corrupt)?);
                    Ok(())
                },
                &mut allocate,
            )
        })();
        self.accept(result)
    }

    /// Publishes dirty open attributes together with the unchanged file.
    /// CTZ contents are copied using the supplied allocator before publication.
    pub fn sync<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        mut allocate: impl BlockAllocator<D>,
    ) -> Result<()> {
        if self.failed {
            return Err(Error::Unsupported);
        }
        if !self.dirty {
            return Ok(());
        }
        let result = (|| {
            self.check_current(io, rcache, config, seed)?;
            let file = self.file;
            let directory = self.directory;
            file.rewrite(
                io,
                pcache,
                rcache,
                &directory,
                file.size() as usize,
                scratch,
                config,
                seed,
                self.attrs,
                |io, rcache, offset, out| {
                    if file.read_at(io, rcache, &directory, offset, out)? != out.len() {
                        return Err(Error::Corrupt);
                    }
                    Ok(())
                },
                &mut allocate,
            )
        })();
        self.accept(result)
    }

    fn accept(&mut self, result: Result<(Directory, File)>) -> Result<()> {
        match result {
            Ok((directory, file)) => {
                self.directory = directory;
                self.file = file;
                self.dirty = false;
                Ok(())
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }

    /// Syncs and consumes this handle. Dropping without calling close does not
    /// write anything.
    pub fn close<D: BlockDevice>(
        mut self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        scratch: &mut [u8],
        config: FileConfig,
        seed: u32,
        allocate: impl BlockAllocator<D>,
    ) -> Result<(Directory, File)> {
        self.sync(io, pcache, rcache, scratch, config, seed, allocate)?;
        Ok((self.directory, self.file))
    }
}

/// Sets an attribute. `attr_max` is the mounted filesystem's configured limit.
/// After success use the returned directory; after an error refetch the pair
/// and discard the program cache before further writes.
pub fn set<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    id: u16,
    kind: u8,
    data: &[u8],
    attr_max: usize,
    config: FileConfig,
    seed: u32,
) -> Result<Directory> {
    if attr_max > ATTR_MAX {
        return Err(Error::InvalidConfig);
    }
    if data.len() > attr_max {
        return Err(Error::NoSpace);
    }
    mutate(
        io,
        pcache,
        rcache,
        directory,
        global,
        id,
        kind,
        Some(data),
        config,
        seed,
    )
}

/// Removes an attribute, succeeding even if it is absent.
/// The same directory/cache recovery requirements as [`set`] apply.
pub fn remove<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    id: u16,
    kind: u8,
    config: FileConfig,
    seed: u32,
) -> Result<Directory> {
    mutate(
        io, pcache, rcache, directory, global, id, kind, None, config, seed,
    )
}

fn mutate<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    id: u16,
    kind: u8,
    data: Option<&[u8]>,
    config: FileConfig,
    seed: u32,
) -> Result<Directory> {
    mutate_signalling(
        io, pcache, rcache, directory, global, id, kind, data, config, seed, &mut false,
    )
}

pub(super) fn mutate_signalling<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
    global: Option<GlobalState>,
    id: u16,
    kind: u8,
    data: Option<&[u8]>,
    config: FileConfig,
    seed: u32,
    needs_relocation: &mut bool,
) -> Result<Directory> {
    validate_entry(io, rcache, directory, global, id)?;
    let required = 4 + data.map_or(0, |bytes| bytes.len());
    let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
    let mut current = *directory;
    if !current.erased
        || file::metadata_capacity(limit, current.offset, config.disk_version) < required
    {
        current = file::compact_directory(io, pcache, rcache, &current, global, config, seed)?;
    }
    if file::metadata_capacity(limit, current.offset, config.disk_version) < required {
        return Err(Error::NoSpace);
    }
    let size = data.map_or(0x3ff, |bytes| bytes.len() as u16);
    file::commit_metadata_attrs_signalling(
        io,
        pcache,
        rcache,
        &current,
        global,
        config,
        seed,
        &[(
            Tag::new(LFS_TYPE_USERATTR + u16::from(kind), id, size).0,
            Source::Memory(data.unwrap_or(&[])),
        )],
        needs_relocation,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c_port::commit::Commit;
    use crate::c_port::file_handle::{FileHandle, HandleTracker, OpenFlags};
    use crate::{MemoryBlockDevice, c_port::Geometry, types::Config};
    use alloc::vec;

    fn fixture(
        f: impl FnOnce(
            &mut BlockIo<'_, MemoryBlockDevice>,
            &mut Cache<'_>,
            &mut Cache<'_>,
            Directory,
            FileConfig,
        ),
    ) {
        fixture_with_block_size(512, f)
    }

    fn fixture_with_block_size(
        block_size: usize,
        f: impl FnOnce(
            &mut BlockIo<'_, MemoryBlockDevice>,
            &mut Cache<'_>,
            &mut Cache<'_>,
            Directory,
            FileConfig,
        ),
    ) {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size,
            block_count: 16,
        })
        .unwrap();
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rcache = Cache::new(&mut read);
        let mut pcache = Cache::new(&mut prog);
        let mut io = BlockIo::new(
            &mut device,
            Geometry {
                read_size: 16,
                prog_size: 16,
                cache_size: 128,
            },
        )
        .unwrap();
        let config = FileConfig {
            disk_version: 0x0002_0001,
            file_max: i32::MAX as u32,
            name_max: 255,
            inline_max: 64,
            metadata_max: None,
            block_cycles: -1,
        };
        Commit::new_block(&mut io, &mut pcache, &mut rcache, 0, 0, None)
            .unwrap()
            .finish(&mut io, &mut pcache, &mut rcache, config.disk_version)
            .unwrap();
        let mut seed = 0;
        let directory =
            metadata::fetch(&mut io, &mut rcache, [0, 1], config.disk_version, &mut seed).unwrap();
        let mut scratch = [0; 128];
        let (directory, _) = File::create(
            &mut io,
            &mut pcache,
            &mut rcache,
            &directory,
            b"a",
            b"data",
            &mut scratch,
            config,
            0,
            || Err(Error::NoSpace),
        )
        .unwrap();
        f(&mut io, &mut pcache, &mut rcache, directory, config);
    }

    #[test]
    fn get_set_remove_and_open_read() {
        fixture(|io, pcache, rcache, mut dir, config| {
            let mut out = [0xaa; 6];
            assert_eq!(
                get(io, rcache, &dir, None, 0, 42, ATTR_MAX, &mut out),
                Err(Error::NoAttribute)
            );
            assert_eq!(
                get(io, rcache, &dir, None, 1, 42, ATTR_MAX, &mut out),
                Err(Error::NotFound)
            );
            dir = set(
                io, pcache, rcache, &dir, None, 0, 42, b"abc", ATTR_MAX, config, 0,
            )
            .unwrap();
            assert_eq!(
                get(io, rcache, &dir, None, 0, 42, ATTR_MAX, &mut out),
                Ok(3)
            );
            assert_eq!(out, [b'a', b'b', b'c', 0, 0, 0]);
            out.fill(0xaa);
            assert_eq!(get(io, rcache, &dir, None, 0, 42, 2, &mut out), Ok(3));
            assert_eq!(out, [b'a', b'b', 0xaa, 0xaa, 0xaa, 0xaa]);
            assert_eq!(get(io, rcache, &dir, None, 0, 42, ATTR_MAX, &mut []), Ok(3));
            let mut small = [0; 2];
            let mut missing = [0x55; 3];
            let file = open_read(
                io,
                rcache,
                &dir,
                None,
                0,
                &mut [
                    OpenAttribute {
                        kind: 42,
                        buffer: &mut small,
                    },
                    OpenAttribute {
                        kind: 9,
                        buffer: &mut missing,
                    },
                ],
            )
            .unwrap();
            assert_eq!(file.size(), 4);
            assert_eq!(&small, b"ab");
            assert_eq!(missing, [0x55; 3]);
            assert_eq!(
                set(io, pcache, rcache, &dir, None, 0, 42, b"abc", 2, config, 0),
                Err(Error::NoSpace)
            );
            assert_eq!(
                set(
                    io,
                    pcache,
                    rcache,
                    &dir,
                    None,
                    0,
                    42,
                    b"",
                    ATTR_MAX + 1,
                    config,
                    0
                ),
                Err(Error::InvalidConfig)
            );
            dir = set(
                io, pcache, rcache, &dir, None, 0, 42, b"", ATTR_MAX, config, 0,
            )
            .unwrap();
            out.fill(0xaa);
            assert_eq!(
                get(io, rcache, &dir, None, 0, 42, ATTR_MAX, &mut out),
                Ok(0)
            );
            assert_eq!(out, [0; 6]);
            dir = remove(io, pcache, rcache, &dir, None, 0, 42, config, 0).unwrap();
            assert_eq!(
                get(io, rcache, &dir, None, 0, 42, ATTR_MAX, &mut out),
                Err(Error::NoAttribute)
            );
            dir = remove(io, pcache, rcache, &dir, None, 0, 42, config, 0).unwrap();
            assert_eq!(
                get(io, rcache, &dir, None, 0, 42, ATTR_MAX, &mut out),
                Err(Error::NoAttribute)
            );
            for value in 0..20u8 {
                dir = set(
                    io,
                    pcache,
                    rcache,
                    &dir,
                    None,
                    0,
                    7,
                    &[value; 12],
                    ATTR_MAX,
                    config,
                    0,
                )
                .unwrap();
            }
            assert_eq!(
                get(io, rcache, &dir, None, 0, 42, ATTR_MAX, &mut out),
                Err(Error::NoAttribute)
            );
        });
    }

    #[test]
    fn writable_open_sync_replace_and_close() {
        fixture(|io, pcache, rcache, mut dir, config| {
            dir = set(
                io, pcache, rcache, &dir, None, 0, 3, b"old", ATTR_MAX, config, 0,
            )
            .unwrap();
            let mut first = [0xaa; 5];
            let mut missing = [0x55; 2];
            let mut attrs = [
                OpenAttribute {
                    kind: 3,
                    buffer: &mut first,
                },
                OpenAttribute {
                    kind: 4,
                    buffer: &mut missing,
                },
            ];
            let mut handle =
                open_writable(io, rcache, &dir, None, 0, &mut attrs, ATTR_MAX, true).unwrap();
            assert_eq!(handle.buffer_mut(0).unwrap(), b"old\0\0");
            assert_eq!(handle.buffer_mut(1).unwrap(), &[0x55; 2]);
            handle.buffer_mut(0).unwrap().copy_from_slice(b"first");
            let mut scratch = [0; 128];
            handle
                .sync(io, pcache, rcache, &mut scratch, config, 0, || {
                    Err(Error::NoSpace)
                })
                .unwrap();
            let synced = handle.directory();
            handle.buffer_mut(0).unwrap().copy_from_slice(b"later");
            handle
                .sync(io, pcache, rcache, &mut scratch, config, 0, || {
                    Err(Error::NoSpace)
                })
                .unwrap();
            assert_eq!(handle.directory(), synced);
            let mut out = [0; 5];
            assert_eq!(
                get(io, rcache, &synced, None, 0, 3, ATTR_MAX, &mut out),
                Ok(5)
            );
            assert_eq!(&out, b"first");
            handle
                .replace(
                    io,
                    pcache,
                    rcache,
                    b"new data",
                    &mut scratch,
                    config,
                    0,
                    || Err(Error::NoSpace),
                )
                .unwrap();
            let (dir, file) = handle
                .close(io, pcache, rcache, &mut scratch, config, 0, || {
                    Err(Error::NoSpace)
                })
                .unwrap();
            assert_eq!(get(io, rcache, &dir, None, 0, 3, ATTR_MAX, &mut out), Ok(5));
            assert_eq!(&out, b"later");
            let mut data = [0; 8];
            assert_eq!(file.read_at(io, rcache, &dir, 0, &mut data), Ok(8));
            assert_eq!(&data, b"new data");

            let mut value = [9; 3];
            let mut attrs = [OpenAttribute {
                kind: 3,
                buffer: &mut value,
            }];
            let handle =
                open_writable(io, rcache, &dir, None, 0, &mut attrs, ATTR_MAX, false).unwrap();
            drop(handle);
            assert_eq!(attrs[0].buffer, &[9; 3]);
            assert_eq!(
                open_writable(io, rcache, &dir, None, 0, &mut attrs, 2, false).err(),
                Some(Error::NoSpace)
            );
        });
    }

    #[test]
    fn writable_open_rejects_stale_directory() {
        fixture(|io, pcache, rcache, dir, config| {
            let mut value = [1];
            let mut attrs = [OpenAttribute {
                kind: 7,
                buffer: &mut value,
            }];
            let mut handle =
                open_writable(io, rcache, &dir, None, 0, &mut attrs, ATTR_MAX, false).unwrap();
            let updated = set(
                io, pcache, rcache, &dir, None, 0, 8, b"other", ATTR_MAX, config, 0,
            )
            .unwrap();
            let mut scratch = [0; 128];
            assert_eq!(
                handle.sync(io, pcache, rcache, &mut scratch, config, 0, || Err(
                    Error::NoSpace
                )),
                Err(Error::Unsupported)
            );
            assert_eq!(
                handle.replace(io, pcache, rcache, b"bad", &mut scratch, config, 0, || Err(
                    Error::NoSpace
                )),
                Err(Error::Unsupported)
            );
            assert_eq!(
                get(io, rcache, &updated, None, 0, 7, ATTR_MAX, &mut []),
                Err(Error::NoAttribute)
            );
        });
    }

    #[test]
    fn writable_open_syncs_ctz_and_preserves_old_state_on_no_space() {
        fixture(|io, pcache, rcache, dir, config| {
            let file = File::open(io, rcache, &dir, None, 0).unwrap();
            let mut scratch = [0; 128];
            let mut next = 2;
            let (dir, _) = file
                .replace(
                    io,
                    pcache,
                    rcache,
                    &dir,
                    &[0x42; 300],
                    &mut scratch,
                    config,
                    0,
                    || {
                        let block = next;
                        next += 1;
                        Ok(block)
                    },
                )
                .unwrap();
            let mut value = *b"attr";
            let mut attrs = [OpenAttribute {
                kind: 2,
                buffer: &mut value,
            }];
            let mut handle =
                open_writable(io, rcache, &dir, None, 0, &mut attrs, ATTR_MAX, false).unwrap();
            handle
                .sync(io, pcache, rcache, &mut scratch, config, 0, || {
                    let block = next;
                    next += 1;
                    Ok(block)
                })
                .unwrap();
            let (dir, file) = handle
                .close(io, pcache, rcache, &mut scratch, config, 0, || {
                    Err(Error::NoSpace)
                })
                .unwrap();
            let mut data = [0; 300];
            assert_eq!(file.read_at(io, rcache, &dir, 0, &mut data), Ok(300));
            assert_eq!(data, [0x42; 300]);
            let mut out = [0; 4];
            assert_eq!(get(io, rcache, &dir, None, 0, 2, ATTR_MAX, &mut out), Ok(4));
            assert_eq!(&out, b"attr");

            let mut too_large = [1; 480];
            let mut attrs = [OpenAttribute {
                kind: 2,
                buffer: &mut too_large,
            }];
            let mut handle =
                open_writable(io, rcache, &dir, None, 0, &mut attrs, ATTR_MAX, false).unwrap();
            assert_eq!(
                handle.replace(io, pcache, rcache, b"x", &mut scratch, config, 0, || Err(
                    Error::NoSpace
                )),
                Err(Error::NoSpace)
            );
            rcache.drop_contents();
            let mut seed = 0;
            let refreshed =
                metadata::fetch(io, rcache, dir.pair, config.disk_version, &mut seed).unwrap();
            assert_eq!(
                get(io, rcache, &refreshed, None, 0, 2, ATTR_MAX, &mut out),
                Ok(4)
            );
            assert_eq!(&out, b"attr");
            let file = File::open(io, rcache, &refreshed, None, 0).unwrap();
            assert_eq!(file.read_at(io, rcache, &refreshed, 0, &mut data), Ok(300));
            assert_eq!(data, [0x42; 300]);
        });
    }

    struct CutDevice {
        inner: MemoryBlockDevice,
        cut: Option<usize>,
        operations: usize,
        torn: bool,
        tripped: bool,
        root_erased: bool,
    }

    impl CutDevice {
        fn cut(&mut self) -> bool {
            let cut = self.cut == Some(self.operations);
            self.operations += 1;
            self.tripped |= cut;
            cut
        }
    }

    impl BlockDevice for CutDevice {
        fn config(&self) -> Config {
            self.inner.config()
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
            if self.tripped {
                return Err(Error::Io);
            }
            self.inner.read(block, off, out)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()> {
            if self.cut() {
                if self.torn {
                    self.inner.prog(block, off, &data[..data.len() / 2])?;
                }
                return Err(Error::Io);
            }
            self.inner.prog(block, off, data)
        }
        fn erase(&mut self, block: u32) -> Result<()> {
            self.root_erased |= block < 2;
            if self.cut() {
                if self.torn {
                    let mut image = self.inner.as_bytes().to_vec();
                    let size = self.inner.config().block_size;
                    let start = block as usize * size;
                    image[start..start + size / 2].fill(0xff);
                    self.inner = MemoryBlockDevice::from_bytes(self.inner.config(), &image)?;
                }
                return Err(Error::Io);
            }
            self.inner.erase(block)
        }
        fn sync(&mut self) -> Result<()> {
            if self.cut() {
                return Err(Error::Io);
            }
            Ok(())
        }
    }

    #[test]
    fn stateful_attributes_create_load_and_resync() {
        fixture(|io, pcache, rcache, mut dir, config| {
            let mut tracker = HandleTracker::new();
            let mut scratch = [0; 128];
            let mut contents = [0; 256];
            {
                let mut value = *b"new";
                let mut attrs = [OpenAttribute {
                    kind: 7,
                    buffer: &mut value,
                }];
                let mut handle = FileHandle::open_with_attributes(
                    &mut tracker,
                    io,
                    pcache,
                    rcache,
                    &mut dir,
                    GlobalState::default(),
                    b"b",
                    OpenFlags::RDWR | OpenFlags::CREATE,
                    &mut contents,
                    &mut attrs,
                    ATTR_MAX,
                    &mut scratch,
                    config,
                    0,
                    || Err(Error::NoSpace),
                )
                .unwrap();
                assert_eq!(handle.attribute_buffer_mut(0).unwrap(), b"new");
                handle.write(b"hello").unwrap();
                handle
                    .sync(io, pcache, rcache, &mut scratch, 0, || Err(Error::NoSpace))
                    .unwrap();
                handle
                    .attribute_buffer_mut(0)
                    .unwrap()
                    .copy_from_slice(b"two");
                handle
                    .sync(io, pcache, rcache, &mut scratch, 0, || Err(Error::NoSpace))
                    .unwrap();
                let persisted =
                    metadata::fetch(io, rcache, [0, 1], config.disk_version, &mut 0).unwrap();
                let mut out = [0; 3];
                get(io, rcache, &persisted, None, 1, 7, ATTR_MAX, &mut out).unwrap();
                assert_eq!(&out, b"new");
                handle.write(b"!").unwrap();
                handle
                    .close(io, pcache, rcache, &mut scratch, 0, || Err(Error::NoSpace))
                    .unwrap();
                let mut handle = FileHandle::open_with_attributes(
                    &mut tracker,
                    io,
                    pcache,
                    rcache,
                    &mut dir,
                    GlobalState::default(),
                    b"b",
                    OpenFlags::RDWR,
                    &mut contents,
                    &mut attrs,
                    ATTR_MAX,
                    &mut scratch,
                    config,
                    0,
                    || Err(Error::NoSpace),
                )
                .unwrap();
                assert_eq!(handle.attribute_buffer_mut(0).unwrap(), b"two");
                handle
                    .close(io, pcache, rcache, &mut scratch, 0, || Err(Error::NoSpace))
                    .unwrap();
            }
            {
                let mut value = [0xff; 5];
                let mut missing = [9; 2];
                let mut attrs = [
                    OpenAttribute {
                        kind: 7,
                        buffer: &mut value,
                    },
                    OpenAttribute {
                        kind: 8,
                        buffer: &mut missing,
                    },
                ];
                let mut handle = FileHandle::open_with_attributes(
                    &mut tracker,
                    io,
                    pcache,
                    rcache,
                    &mut dir,
                    GlobalState::default(),
                    b"b",
                    OpenFlags::RDONLY,
                    &mut contents,
                    &mut attrs,
                    1,
                    &mut scratch,
                    config,
                    0,
                    || Err(Error::NoSpace),
                )
                .unwrap();
                assert_eq!(handle.attribute_buffer_mut(0).unwrap(), b"two\0\0");
                assert_eq!(handle.attribute_buffer_mut(1).unwrap(), &[9; 2]);
                let mut data = [0; 6];
                assert_eq!(handle.read(&mut data), Ok(6));
                assert_eq!(&data, b"hello!");
                handle
                    .close(io, pcache, rcache, &mut scratch, 0, || Err(Error::NoSpace))
                    .unwrap();
            }
            {
                let mut value = *b"xyz";
                let mut attrs = [OpenAttribute {
                    kind: 7,
                    buffer: &mut value,
                }];
                let mut handle = FileHandle::open_with_attributes(
                    &mut tracker,
                    io,
                    pcache,
                    rcache,
                    &mut dir,
                    GlobalState::default(),
                    b"b",
                    OpenFlags::WRONLY,
                    &mut contents,
                    &mut attrs,
                    ATTR_MAX,
                    &mut scratch,
                    config,
                    0,
                    || Err(Error::NoSpace),
                )
                .unwrap();
                assert_eq!(handle.attribute_buffer_mut(0).unwrap(), b"xyz");
                handle
                    .close(io, pcache, rcache, &mut scratch, 0, || Err(Error::NoSpace))
                    .unwrap();
            }
            let mut out = [0; 3];
            get(io, rcache, &dir, None, 1, 7, ATTR_MAX, &mut out).unwrap();
            assert_eq!(&out, b"xyz");
            assert!(!tracker.is_poisoned());
        });
    }

    #[test]
    fn stateful_attributes_failed_open_and_stale_directory_are_safe() {
        fixture(|io, pcache, rcache, mut dir, config| {
            let mut tracker = HandleTracker::new();
            let mut scratch = [0; 128];
            let mut contents = [0; 32];
            {
                let mut value = [1; 3];
                let mut attrs = [OpenAttribute {
                    kind: 7,
                    buffer: &mut value,
                }];
                assert!(matches!(
                    FileHandle::open_with_attributes(
                        &mut tracker,
                        io,
                        pcache,
                        rcache,
                        &mut dir,
                        GlobalState::default(),
                        b"b",
                        OpenFlags::WRONLY | OpenFlags::CREATE,
                        &mut contents,
                        &mut attrs,
                        2,
                        &mut scratch,
                        config,
                        0,
                        || Err(Error::NoSpace),
                    ),
                    Err(Error::NoSpace)
                ));
            }
            assert!(!tracker.is_poisoned());
            assert!(File::open(io, rcache, &dir, None, 1).is_ok());
            assert_eq!(
                get(io, rcache, &dir, None, 1, 7, ATTR_MAX, &mut [0; 3]),
                Err(Error::NoAttribute)
            );
            let snapshot = dir;
            {
                let mut value = [1; 3];
                let mut attrs = [OpenAttribute {
                    kind: 7,
                    buffer: &mut value,
                }];
                let mut handle = FileHandle::open_with_attributes(
                    &mut tracker,
                    io,
                    pcache,
                    rcache,
                    &mut dir,
                    GlobalState::default(),
                    b"b",
                    OpenFlags::WRONLY,
                    &mut contents,
                    &mut attrs,
                    ATTR_MAX,
                    &mut scratch,
                    config,
                    0,
                    || Err(Error::NoSpace),
                )
                .unwrap();
                set(
                    io, pcache, rcache, &snapshot, None, 0, 4, b"x", ATTR_MAX, config, 0,
                )
                .unwrap();
                assert_eq!(
                    handle.sync(io, pcache, rcache, &mut scratch, 0, || Err(Error::NoSpace)),
                    Err(Error::Unsupported)
                );
            }
            assert!(tracker.is_poisoned());
        });
    }

    #[test]
    fn writable_open_interrupted_commit_never_mixes_data_and_attributes() {
        for (compact, stateful) in [(false, false), (true, false), (false, true), (true, true)] {
            fixture(|io, pcache, rcache, dir, config| {
                let mut dir = set(
                    io, pcache, rcache, &dir, None, 0, 9, b"old", ATTR_MAX, config, 0,
                )
                .unwrap();
                dir = set(
                    io, pcache, rcache, &dir, None, 0, 10, b"pre", ATTR_MAX, config, 0,
                )
                .unwrap();
                if compact {
                    while file::metadata_capacity(
                        io.device.config().block_size,
                        dir.offset,
                        config.disk_version,
                    ) >= 26
                    {
                        dir = set(
                            io, pcache, rcache, &dir, None, 0, 8, &[7; 12], ATTR_MAX, config, 0,
                        )
                        .unwrap();
                    }
                }
                let image = io.device.as_bytes().to_vec();
                let device_config = io.device.config();
                let run = |cut, torn| {
                    let mut device = CutDevice {
                        inner: MemoryBlockDevice::from_bytes(device_config, &image).unwrap(),
                        cut,
                        operations: 0,
                        torn,
                        tripped: false,
                        root_erased: false,
                    };
                    {
                        let mut rb = [0; 128];
                        let mut pb = [0; 128];
                        let mut r = Cache::new(&mut rb);
                        let mut p = Cache::new(&mut pb);
                        let mut io = BlockIo::new(
                            &mut device,
                            Geometry {
                                read_size: 16,
                                prog_size: 16,
                                cache_size: 128,
                            },
                        )
                        .unwrap();
                        let mut value = *b"new";
                        let mut second = *b"two";
                        let mut attrs = [
                            OpenAttribute {
                                kind: 9,
                                buffer: &mut value,
                            },
                            OpenAttribute {
                                kind: 10,
                                buffer: &mut second,
                            },
                        ];
                        let mut scratch = [0; 128];
                        let mut next = 2;
                        let result = if stateful {
                            let mut tracker = HandleTracker::new();
                            let mut directory = dir;
                            let mut contents = [0; 300];
                            let mut handle = FileHandle::open_with_attributes(
                                &mut tracker,
                                &mut io,
                                &mut p,
                                &mut r,
                                &mut directory,
                                GlobalState::default(),
                                b"a",
                                OpenFlags::WRONLY | OpenFlags::TRUNC,
                                &mut contents,
                                &mut attrs,
                                ATTR_MAX,
                                &mut scratch,
                                config,
                                0,
                                || Err(Error::NoSpace),
                            )
                            .unwrap();
                            handle.write(&[42; 300]).unwrap();
                            let result =
                                handle.sync(&mut io, &mut p, &mut r, &mut scratch, 0, || {
                                    let block = next;
                                    next += 1;
                                    Ok(block)
                                });
                            if result.is_err() {
                                assert_eq!(
                                    handle.sync(&mut io, &mut p, &mut r, &mut scratch, 0, || Err(
                                        Error::NoSpace
                                    ),),
                                    Err(Error::Unsupported)
                                );
                            }
                            drop(handle);
                            assert_eq!(tracker.is_poisoned(), result.is_err());
                            result
                        } else {
                            let mut handle = open_writable(
                                &mut io, &mut r, &dir, None, 0, &mut attrs, ATTR_MAX, false,
                            )
                            .unwrap();
                            let result = handle.replace(
                                &mut io,
                                &mut p,
                                &mut r,
                                &[42; 300],
                                &mut scratch,
                                config,
                                0,
                                || {
                                    let block = next;
                                    next += 1;
                                    Ok(block)
                                },
                            );
                            if result.is_err() {
                                assert_eq!(
                                    handle.sync(
                                        &mut io,
                                        &mut p,
                                        &mut r,
                                        &mut scratch,
                                        config,
                                        0,
                                        || Err(Error::NoSpace)
                                    ),
                                    Err(Error::Unsupported)
                                );
                            }
                            result
                        };
                        if cut.is_some() {
                            assert_eq!(result, Err(Error::Io));
                        } else {
                            result.unwrap();
                        }
                    }
                    device
                };
                let complete = run(None, false);
                assert_eq!(complete.root_erased, compact);
                for torn in [false, true] {
                    for cut in 0..complete.operations {
                        let mut device = run(Some(cut), torn);
                        assert!(device.tripped);
                        let mut rb = [0; 128];
                        let mut r = Cache::new(&mut rb);
                        let mut io = BlockIo::new(
                            &mut device.inner,
                            Geometry {
                                read_size: 16,
                                prog_size: 16,
                                cache_size: 128,
                            },
                        )
                        .unwrap();
                        let mut seed = 0;
                        let dir = metadata::fetch(
                            &mut io,
                            &mut r,
                            [0, 1],
                            config.disk_version,
                            &mut seed,
                        )
                        .unwrap();
                        let file = File::open(&mut io, &mut r, &dir, None, 0).unwrap();
                        let mut attr = [0; 3];
                        get(&mut io, &mut r, &dir, None, 0, 9, ATTR_MAX, &mut attr).unwrap();
                        let mut second = [0; 3];
                        get(&mut io, &mut r, &dir, None, 0, 10, ATTR_MAX, &mut second).unwrap();
                        let mut data = vec![0; file.size() as usize];
                        file.read_at(&mut io, &mut r, &dir, 0, &mut data).unwrap();
                        assert!(
                            (data == b"data" && attr == *b"old" && second == *b"pre")
                                || (data == [42; 300] && attr == *b"new" && second == *b"two"),
                            "cut {cut}, torn {torn}"
                        );
                    }
                }
            });
        }
    }

    #[test]
    fn compaction_and_file_mutations_preserve_attributes() {
        fixture(|io, pcache, rcache, mut dir, config| {
            dir = set(
                io, pcache, rcache, &dir, None, 0, 255, b"keep", ATTR_MAX, config, 0,
            )
            .unwrap();
            let original_revision = dir.revision;
            for i in 0..20u8 {
                dir = set(
                    io, pcache, rcache, &dir, None, 0, 1, &[i; 12], ATTR_MAX, config, 0,
                )
                .unwrap();
            }
            assert_ne!(dir.revision, original_revision);
            let mut out = [0; 12];
            assert_eq!(
                get(io, rcache, &dir, None, 0, 255, ATTR_MAX, &mut out),
                Ok(4)
            );
            assert_eq!(&out[..4], b"keep");
            assert_eq!(
                get(io, rcache, &dir, None, 0, 1, ATTR_MAX, &mut out),
                Ok(12)
            );
            assert_eq!(out, [19; 12]);
            let file = File::open(io, rcache, &dir, None, 0).unwrap();
            let mut scratch = [0; 128];
            let (next, _) = file
                .replace(
                    io,
                    pcache,
                    rcache,
                    &dir,
                    b"new",
                    &mut scratch,
                    config,
                    0,
                    || Err(Error::NoSpace),
                )
                .unwrap();
            dir = next;
            assert_eq!(
                get(io, rcache, &dir, None, 0, 255, ATTR_MAX, &mut out),
                Ok(4)
            );
            assert_eq!(&out[..4], b"keep");
            let mut seed = 0;
            let fetched =
                metadata::fetch(io, rcache, dir.pair, config.disk_version, &mut seed).unwrap();
            assert_eq!(
                get(io, rcache, &fetched, None, 0, 1, ATTR_MAX, &mut out),
                Ok(12)
            );
            assert_eq!(out, [19; 12]);
        });
    }

    #[test]
    fn no_space_preserves_old_value_after_refetch() {
        fixture(|io, pcache, rcache, dir, config| {
            let dir = set(
                io, pcache, rcache, &dir, None, 0, 7, b"old", ATTR_MAX, config, 0,
            )
            .unwrap();
            assert_eq!(
                set(
                    io, pcache, rcache, &dir, None, 0, 7, &[3; 500], ATTR_MAX, config, 0
                ),
                Err(Error::NoSpace)
            );
            pcache.zero();
            let mut seed = 0;
            let dir =
                metadata::fetch(io, rcache, dir.pair, config.disk_version, &mut seed).unwrap();
            let mut out = [0; 3];
            assert_eq!(get(io, rcache, &dir, None, 0, 7, ATTR_MAX, &mut out), Ok(3));
            assert_eq!(&out, b"old");
        });
    }

    #[test]
    fn maximum_size_and_configured_limit() {
        fixture_with_block_size(4096, |io, pcache, rcache, dir, config| {
            let data = [0x5a; ATTR_MAX];
            let dir = set(
                io, pcache, rcache, &dir, None, 0, 0, &data, ATTR_MAX, config, 0,
            )
            .unwrap();
            let mut out = [0; ATTR_MAX];
            assert_eq!(
                get(io, rcache, &dir, None, 0, 0, ATTR_MAX, &mut out),
                Ok(ATTR_MAX)
            );
            assert_eq!(out, data);
            assert_eq!(
                set(
                    io,
                    pcache,
                    rcache,
                    &dir,
                    None,
                    0,
                    1,
                    &[0; ATTR_MAX + 1],
                    ATTR_MAX,
                    config,
                    0
                ),
                Err(Error::NoSpace)
            );
        });
    }

    #[test]
    fn directory_attribute_follows_id_splice_and_compaction() {
        use crate::format::{LFS_TYPE_CREATE, LFS_TYPE_DIRSTRUCT};
        fixture(|io, pcache, rcache, dir, config| {
            let mut commit = Commit::append(io, pcache, &dir, None).unwrap();
            for (tag, payload) in [
                (Tag::new(LFS_TYPE_CREATE, 1, 0), &b""[..]),
                (Tag::new(LFS_TYPE_DIR, 1, 1), &b"b"[..]),
                (
                    Tag::new(LFS_TYPE_DIRSTRUCT, 1, 8),
                    &[2, 0, 0, 0, 3, 0, 0, 0][..],
                ),
            ] {
                commit
                    .attr(io, pcache, rcache, tag.0, Source::Memory(payload))
                    .unwrap();
            }
            commit
                .finish(io, pcache, rcache, config.disk_version)
                .unwrap();
            let mut seed = 0;
            let dir =
                metadata::fetch(io, rcache, dir.pair, config.disk_version, &mut seed).unwrap();
            let dir = set(
                io, pcache, rcache, &dir, None, 1, 5, b"dir", ATTR_MAX, config, 0,
            )
            .unwrap();
            let file = File::open(io, rcache, &dir, None, 0).unwrap();
            let mut dir = file
                .remove(io, pcache, rcache, &dir, config, 0, || Err(Error::NoSpace))
                .unwrap();
            let mut out = [0; 3];
            assert_eq!(get(io, rcache, &dir, None, 0, 5, ATTR_MAX, &mut out), Ok(3));
            assert_eq!(&out, b"dir");
            let revision = dir.revision;
            for i in 0..20u8 {
                dir = set(
                    io, pcache, rcache, &dir, None, 0, 6, &[i; 12], ATTR_MAX, config, 0,
                )
                .unwrap();
            }
            assert_ne!(dir.revision, revision);
            assert_eq!(get(io, rcache, &dir, None, 0, 5, ATTR_MAX, &mut out), Ok(3));
            assert_eq!(&out, b"dir");
            assert_eq!(
                open_read(io, rcache, &dir, None, 0, &mut []),
                Err(Error::IsDir)
            );
        });
    }

    #[test]
    fn root_superblock_attributes_survive_compaction() {
        use crate::format::LFS_TYPE_INLINESTRUCT;
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 8,
        })
        .unwrap();
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rcache = Cache::new(&mut read);
        let mut pcache = Cache::new(&mut prog);
        let mut io = BlockIo::new(
            &mut device,
            Geometry {
                read_size: 16,
                prog_size: 16,
                cache_size: 128,
            },
        )
        .unwrap();
        let config = FileConfig {
            disk_version: 0x0002_0001,
            file_max: i32::MAX as u32,
            name_max: 255,
            inline_max: 64,
            metadata_max: None,
            block_cycles: -1,
        };
        let mut commit = Commit::new_block(&mut io, &mut pcache, &mut rcache, 0, 0, None).unwrap();
        commit
            .attr(
                &mut io,
                &mut pcache,
                &mut rcache,
                Tag::new(LFS_TYPE_SUPERBLOCK, 0, 8).0,
                Source::Memory(b"littlefs"),
            )
            .unwrap();
        commit
            .attr(
                &mut io,
                &mut pcache,
                &mut rcache,
                Tag::new(LFS_TYPE_INLINESTRUCT, 0, 0).0,
                Source::Memory(&[]),
            )
            .unwrap();
        commit
            .finish(&mut io, &mut pcache, &mut rcache, config.disk_version)
            .unwrap();
        let mut seed = 0;
        let mut dir =
            metadata::fetch(&mut io, &mut rcache, [0, 1], config.disk_version, &mut seed).unwrap();
        dir = set(
            &mut io,
            &mut pcache,
            &mut rcache,
            &dir,
            None,
            0,
            8,
            b"root",
            ATTR_MAX,
            config,
            0,
        )
        .unwrap();
        for i in 0..20u8 {
            dir = set(
                &mut io,
                &mut pcache,
                &mut rcache,
                &dir,
                None,
                0,
                9,
                &[i; 12],
                ATTR_MAX,
                config,
                0,
            )
            .unwrap();
        }
        let mut out = [0; 4];
        assert_eq!(
            get(&mut io, &mut rcache, &dir, None, 0, 8, ATTR_MAX, &mut out),
            Ok(4)
        );
        assert_eq!(&out, b"root");
    }
}
