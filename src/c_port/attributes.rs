// Derived from littlefs lfs.c's user-attribute operations.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// See LICENSE-littlefs for the full license.

//! User attributes on entries in an already-fetched metadata pair.
//!
//! The caller resolves paths, including the root entry, and supplies its ID
//! and current global move state. IDs and directories must be refreshed after
//! mutations. This module does not manage open-file lifetimes.

use super::{
    BlockIo, Cache,
    commit::{Commit, Source},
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

fn read_attribute<D: BlockDevice>(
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
/// Missing attributes leave their buffers unchanged. This does not implement
/// writable open attributes or their atomic sync/close lifecycle.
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
    let mut commit = Commit::append(io, pcache, &current, config.metadata_max)?;
    let size = data.map_or(0x3ff, |bytes| bytes.len() as u16);
    commit.attr(
        io,
        pcache,
        rcache,
        Tag::new(LFS_TYPE_USERATTR + u16::from(kind), id, size).0,
        Source::Memory(data.unwrap_or(&[])),
    )?;
    commit.finish(io, pcache, rcache, config.disk_version)?;
    file::refresh_directory(io, rcache, &current, config.disk_version, seed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MemoryBlockDevice, c_port::Geometry, types::Config};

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
