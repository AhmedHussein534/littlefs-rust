// Derived from littlefs lfs.c directory and path operations.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// See LICENSE-littlefs for the full license.

//! Read-only namespace operations on an already mounted littlefs image.
//!
//! The caller supplies the mounted root, disk version and recovered global
//! move state, and must not mutate metadata while using a directory cursor.

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
use alloc::vec::Vec;

use super::{
    BlockIo, Cache,
    metadata::{self, Directory, GlobalState, LocatedTag, Query},
};
use crate::{
    block_device::BlockDevice,
    format::{
        LFS_TYPE_CTZSTRUCT, LFS_TYPE_DIR, LFS_TYPE_DIRSTRUCT, LFS_TYPE_INLINESTRUCT, LFS_TYPE_REG,
        Tag,
    },
    types::{Error, Result},
};

const ROOT_ID: u16 = 0x3ff;
const NAME_MASK: u32 = (0x780 << 20) | (0x3ff << 10);
const STRUCT_MASK: u32 = (0x700 << 20) | (0x3ff << 10);

pub(super) fn next_path_component(path: &[u8], pos: &mut usize) -> Option<(usize, usize)> {
    loop {
        while *pos < path.len() && path[*pos] == b'/' {
            *pos += 1;
        }
        let start = *pos;
        while *pos < path.len() && path[*pos] != b'/' {
            *pos += 1;
        }
        let name = &path[start..*pos];
        if name.is_empty() {
            return None;
        }
        if name == b"." || name == b".." {
            continue;
        }
        // Match lfs_dir_find: even a dot increases suffix depth.
        let mut suffix = *pos;
        let mut depth = 1usize;
        let mut cancelled = false;
        while suffix < path.len() {
            while suffix < path.len() && path[suffix] == b'/' {
                suffix += 1;
            }
            let begin = suffix;
            while suffix < path.len() && path[suffix] != b'/' {
                suffix += 1;
            }
            if begin == suffix {
                break;
            }
            if &path[begin..suffix] == b".." {
                depth -= 1;
                if depth == 0 {
                    *pos = suffix;
                    cancelled = true;
                    break;
                }
            } else {
                depth += 1;
            }
        }
        if !cancelled {
            return Some((start, *pos));
        }
    }
}

/// Mount state required by namespace lookups.
#[derive(Debug, Clone, Copy)]
pub struct Namespace {
    pub root: [u32; 2],
    pub disk_version: u32,
    pub global: Option<GlobalState>,
}

/// A resolved entry and its containing metadata pair. Root has no parent.
#[derive(Debug, Clone, Copy)]
pub struct Entry {
    pub parent: Option<Directory>,
    pub id: u16,
    pub kind: EntryKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Directory,
}

/// Names are raw littlefs bytes, not necessarily UTF-8.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub struct Info {
    pub name: Vec<u8>,
    pub kind: EntryKind,
    pub size: u32,
}

/// Entry information whose name borrows the caller's buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfoRef<'a> {
    pub name: &'a [u8],
    pub kind: EntryKind,
    pub size: u32,
}

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
fn name_buffer() -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(1023)
        .map_err(|_| Error::NoMemory)?;
    buffer.resize(1023, 0);
    Ok(buffer)
}

fn lookup<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    dir: &Directory,
    global: Option<GlobalState>,
    mask: u32,
    tag: Tag,
) -> Result<LocatedTag> {
    metadata::find_tag(
        io,
        cache,
        dir,
        global,
        Query {
            mask,
            tag: tag.0,
            offset: 0,
        },
    )
}

fn read_payload<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    tag: LocatedTag,
    out: &mut [u8],
) -> Result<()> {
    if out.len() != tag.size {
        return Err(Error::Corrupt);
    }
    io.read(None, cache, out.len(), tag.block, tag.offset, out)
}

fn entry_info<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    dir: &Directory,
    global: Option<GlobalState>,
    id: u16,
    buffer: &mut [u8],
) -> Result<(usize, EntryKind, u32)> {
    let name = lookup(io, cache, dir, global, NAME_MASK, Tag::new(0, id, 0))?;
    let kind = match Tag(name.tag).type3() {
        LFS_TYPE_REG => EntryKind::File,
        LFS_TYPE_DIR => EntryKind::Directory,
        _ => return Err(Error::Corrupt),
    };
    if buffer.len() < name.size {
        return Err(Error::NoMemory);
    }
    let structure = lookup(
        io,
        cache,
        dir,
        global,
        STRUCT_MASK,
        Tag::new(LFS_TYPE_DIRSTRUCT, id, 0),
    )?;
    let size = match (kind, Tag(structure.tag).type3()) {
        (EntryKind::File, LFS_TYPE_INLINESTRUCT) => structure.size as u32,
        (EntryKind::File, LFS_TYPE_CTZSTRUCT) => {
            let mut payload = [0; 8];
            read_payload(io, cache, structure, &mut payload)?;
            u32::from_le_bytes(payload[4..8].try_into().unwrap())
        }
        (EntryKind::Directory, LFS_TYPE_DIRSTRUCT) if structure.size == 8 => 0,
        _ => return Err(Error::Corrupt),
    };
    read_payload(io, cache, name, &mut buffer[..name.size])?;
    Ok((name.size, kind, size))
}

impl Namespace {
    pub(super) fn fetch<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        cache: &mut Cache<'_>,
        pair: [u32; 2],
        seed: &mut u32,
    ) -> Result<Directory> {
        if pair[0] == pair[1] {
            return Err(Error::Corrupt);
        }
        let dir = metadata::fetch(io, cache, pair, self.disk_version, seed)?;
        if dir.count > ROOT_ID {
            return Err(Error::Corrupt);
        }
        Ok(dir)
    }

    pub(super) fn entry_pair<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        cache: &mut Cache<'_>,
        entry: &Entry,
    ) -> Result<[u32; 2]> {
        if entry.kind != EntryKind::Directory {
            return Err(Error::NotDir);
        }
        let Some(parent) = entry.parent else {
            return Ok(self.root);
        };
        let tag = lookup(
            io,
            cache,
            &parent,
            self.global,
            STRUCT_MASK,
            Tag::new(LFS_TYPE_DIRSTRUCT, entry.id, 0),
        )?;
        if Tag(tag.tag).type3() != LFS_TYPE_DIRSTRUCT {
            return Err(Error::Corrupt);
        }
        let mut bytes = [0; 8];
        read_payload(io, cache, tag, &mut bytes)?;
        Ok([
            u32::from_le_bytes(bytes[..4].try_into().unwrap()),
            u32::from_le_bytes(bytes[4..].try_into().unwrap()),
        ])
    }

    /// Resolve a byte path using littlefs's slash, dot and dot-dot rules.
    /// `seed` is updated as metadata pairs are fetched, like the C implementation.
    pub fn resolve<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        cache: &mut Cache<'_>,
        path: &[u8],
        seed: &mut u32,
    ) -> Result<Entry> {
        if path.contains(&0) {
            return Err(Error::InvalidPath);
        }
        let mut entry = Entry {
            parent: None,
            id: ROOT_ID,
            kind: EntryKind::Directory,
        };
        let mut pos = 0;
        while let Some((start, end)) = next_path_component(path, &mut pos) {
            let name = &path[start..end];

            let mut pair = self.entry_pair(io, cache, &entry)?;
            let mut visited = 0usize;
            loop {
                visited += 1;
                if visited > io.device.config().block_count {
                    return Err(Error::Corrupt);
                }
                let dir = self.fetch(io, cache, pair, seed)?;
                let mut found = None;
                for id in 0..dir.count {
                    let tag =
                        match lookup(io, cache, &dir, self.global, NAME_MASK, Tag::new(0, id, 0)) {
                            Ok(tag) => tag,
                            Err(Error::NotFound) => continue,
                            Err(err) => return Err(err),
                        };
                    if tag.size == name.len()
                        && io.compare(None, cache, tag.size, tag.block, tag.offset, name)?
                            == core::cmp::Ordering::Equal
                    {
                        let kind = match Tag(tag.tag).type3() {
                            LFS_TYPE_REG => EntryKind::File,
                            LFS_TYPE_DIR => EntryKind::Directory,
                            _ => return Err(Error::Corrupt),
                        };
                        found = Some(Entry {
                            parent: Some(dir),
                            id,
                            kind,
                        });
                        break;
                    }
                }
                if let Some(result) = found {
                    entry = result;
                    break;
                }
                if !dir.split {
                    return Err(Error::NotFound);
                }
                pair = dir.tail;
            }
        }
        Ok(entry)
    }

    /// Stat into caller storage. An undersized name buffer returns `NoMemory`.
    pub fn stat_into<'a, D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        cache: &mut Cache<'_>,
        path: &[u8],
        seed: &mut u32,
        buffer: &'a mut [u8],
    ) -> Result<InfoRef<'a>> {
        let entry = self.resolve(io, cache, path, seed)?;
        match entry.parent {
            Some(parent) => {
                let (len, kind, size) =
                    entry_info(io, cache, &parent, self.global, entry.id, buffer)?;
                Ok(InfoRef {
                    name: &buffer[..len],
                    kind,
                    size,
                })
            }
            None => {
                if buffer.is_empty() {
                    return Err(Error::NoMemory);
                }
                buffer[0] = b'/';
                Ok(InfoRef {
                    name: &buffer[..1],
                    kind: EntryKind::Directory,
                    size: 0,
                })
            }
        }
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn stat<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        cache: &mut Cache<'_>,
        path: &[u8],
        seed: &mut u32,
    ) -> Result<Info> {
        let mut buffer = name_buffer()?;
        let info = self.stat_into(io, cache, path, seed, &mut buffer)?;
        let (len, kind, size) = (info.name.len(), info.kind, info.size);
        buffer.truncate(len);
        Ok(Info {
            name: buffer,
            kind,
            size,
        })
    }

    pub fn open_dir<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        cache: &mut Cache<'_>,
        path: &[u8],
        seed: &mut u32,
    ) -> Result<DirCursor> {
        let entry = self.resolve(io, cache, path, seed)?;
        let pair = self.entry_pair(io, cache, &entry)?;
        let dir = self.fetch(io, cache, pair, seed)?;
        Ok(DirCursor {
            namespace: *self,
            head: dir.pair,
            dir,
            id: 0,
            pos: 0,
            pairs_seen: 1,
            detached: false,
            refresh: false,
        })
    }
}

/// Directory positions are littlefs entry offsets, including `.` and `..`.
#[derive(Clone, Copy)]
pub struct DirCursor {
    namespace: Namespace,
    head: [u32; 2],
    dir: Directory,
    id: u16,
    pos: u32,
    pairs_seen: usize,
    detached: bool,
    refresh: bool,
}

impl DirCursor {
    pub(crate) fn validate_for_mount<D: BlockDevice>(
        &self,
        io: &mut BlockIo<'_, D>,
        cache: &mut Cache<'_>,
        namespace: Namespace,
        seed: &mut u32,
    ) -> Result<()> {
        if self.namespace.root != namespace.root
            || self.namespace.disk_version != namespace.disk_version
            || self.namespace.global != namespace.global
            || self.detached
            || self.refresh
        {
            return Err(Error::Unsupported);
        }
        if namespace.fetch(io, cache, self.dir.pair, seed)? != self.dir {
            return Err(Error::Unsupported);
        }
        namespace.fetch(io, cache, self.head, seed)?;
        Ok(())
    }

    pub(crate) fn pinned_pairs(&self) -> [[u32; 2]; 2] {
        [self.head, self.dir.pair]
    }

    pub(crate) fn set_namespace(&mut self, namespace: Namespace) {
        self.namespace = namespace;
    }

    pub(crate) fn apply_metadata_changes(
        &mut self,
        changes: &[super::open_files::MetadataChange],
    ) -> Result<()> {
        use super::open_files::MetadataChange;
        fn same(a: [u32; 2], b: [u32; 2]) -> bool {
            a == b || a == [b[1], b[0]]
        }
        fn splice(cursor: &mut DirCursor, pair: [u32; 2], id: u16, insert: bool) -> Result<()> {
            if cursor.detached || !same(cursor.dir.pair, pair) {
                return Ok(());
            }
            if insert && cursor.id >= id {
                cursor.id = cursor.id.checked_add(1).ok_or(Error::Invalid)?;
                cursor.pos = cursor.pos.checked_add(1).ok_or(Error::Invalid)?;
            } else if !insert && cursor.id == id {
                cursor.detached = true;
            } else if !insert && cursor.id > id {
                cursor.id -= 1;
                cursor.pos = cursor.pos.checked_sub(1).ok_or(Error::Invalid)?;
            }
            Ok(())
        }
        for &change in changes {
            match change {
                MetadataChange::Insert { pair, id } => splice(self, pair, id, true)?,
                MetadataChange::Remove { pair, id } => splice(self, pair, id, false)?,
                MetadataChange::Split { pair, tail, at } => {
                    if !self.detached && same(self.dir.pair, pair) && self.id >= at {
                        self.dir.pair = tail;
                        self.id -= at;
                    }
                }
                MetadataChange::Relocate { from, to } => {
                    if same(self.head, from) {
                        self.head = to;
                    }
                    if !self.detached && same(self.dir.pair, from) {
                        self.dir.pair = to;
                    }
                }
                MetadataChange::Rename {
                    source,
                    destination,
                    replace,
                } => {
                    let same_dir = same(source.pair, destination.pair);
                    if same_dir && source.id == destination.id && replace {
                        continue;
                    }
                    if replace {
                        splice(self, destination.pair, destination.id, false)?;
                    }
                    splice(self, destination.pair, destination.id, true)?;
                    let old_id =
                        source.id + u16::from(same_dir && !replace && destination.id <= source.id);
                    splice(self, source.pair, old_id, false)?;
                }
            }
        }
        self.refresh = true;
        Ok(())
    }

    pub(crate) fn refresh<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        cache: &mut Cache<'_>,
        seed: &mut u32,
    ) -> Result<()> {
        if self.detached {
            return if self.pos < 2 {
                Ok(())
            } else {
                Err(Error::Unsupported)
            };
        }
        if self.refresh {
            self.dir = self.namespace.fetch(io, cache, self.dir.pair, seed)?;
            self.refresh = false;
        }
        Ok(())
    }

    pub fn tell(&self) -> u32 {
        self.pos
    }

    pub fn rewind<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        cache: &mut Cache<'_>,
        seed: &mut u32,
    ) -> Result<()> {
        self.dir = self.namespace.fetch(io, cache, self.head, seed)?;
        self.id = 0;
        self.pos = 0;
        self.pairs_seen = 1;
        self.detached = false;
        self.refresh = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        MemoryBlockDevice,
        c_port::{
            Geometry,
            commit::{Commit, Source},
        },
        format::{LFS_TYPE_HARDTAIL, LFS_TYPE_SUPERBLOCK},
        types::Config,
    };

    fn image(cycle: bool) -> MemoryBlockDevice {
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 8,
        })
        .unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rcache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(
            &mut device,
            Geometry {
                read_size: 16,
                prog_size: 16,
                cache_size: 128,
            },
        )
        .unwrap();
        let mut commit = Commit::new_block(&mut io, &mut pcache, &mut rcache, 0, 0, None).unwrap();
        for (tag, data) in [
            (Tag::new(LFS_TYPE_SUPERBLOCK, 0, 8), &b"littlefs"[..]),
            (Tag::new(LFS_TYPE_DIR, 1, 3), &b"dir"[..]),
            (
                Tag::new(LFS_TYPE_DIRSTRUCT, 1, 8),
                &[2, 0, 0, 0, 3, 0, 0, 0][..],
            ),
            (
                Tag::new(LFS_TYPE_HARDTAIL, ROOT_ID, 8),
                &[4, 0, 0, 0, 5, 0, 0, 0][..],
            ),
        ] {
            commit
                .attr(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    tag.0,
                    Source::Memory(data),
                )
                .unwrap();
        }
        commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        let mut commit = Commit::new_block(&mut io, &mut pcache, &mut rcache, 2, 0, None).unwrap();
        for (tag, data) in [
            (Tag::new(LFS_TYPE_REG, 0, 4), &b"file"[..]),
            (Tag::new(LFS_TYPE_INLINESTRUCT, 0, 3), &b"abc"[..]),
        ] {
            commit
                .attr(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    tag.0,
                    Source::Memory(data),
                )
                .unwrap();
        }
        commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        let mut commit = Commit::new_block(&mut io, &mut pcache, &mut rcache, 4, 0, None).unwrap();
        for (tag, data) in [
            (Tag::new(LFS_TYPE_REG, 0, 4), &b"zeta"[..]),
            (
                Tag::new(LFS_TYPE_CTZSTRUCT, 0, 8),
                &[6, 0, 0, 0, 0x34, 0x12, 0, 0][..],
            ),
        ] {
            commit
                .attr(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    tag.0,
                    Source::Memory(data),
                )
                .unwrap();
        }
        if cycle {
            commit
                .attr(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    Tag::new(LFS_TYPE_HARDTAIL, ROOT_ID, 8).0,
                    Source::Memory(&[0, 0, 0, 0, 1, 0, 0, 0]),
                )
                .unwrap();
        }
        commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        drop(io);
        device
    }

    fn geometry() -> Geometry {
        Geometry {
            read_size: 16,
            prog_size: 16,
            cache_size: 128,
        }
    }

    fn namespace() -> Namespace {
        Namespace {
            root: [0, 1],
            disk_version: 0x0002_0001,
            global: None,
        }
    }

    #[test]
    fn caller_buffers_allow_retry_and_match_owned_results() {
        let mut device = image(false);
        let mut rb = [0; 128];
        let mut cache = Cache::new(&mut rb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let ns = namespace();
        let mut seed = 0;
        let mut name = [0; 4];
        assert_eq!(
            ns.stat_into(&mut io, &mut cache, b"/", &mut seed, &mut []),
            Err(Error::NoMemory)
        );
        let info = ns
            .stat_into(&mut io, &mut cache, b"/dir/file", &mut seed, &mut name)
            .unwrap();
        assert_eq!(
            (info.name, info.kind, info.size),
            (&b"file"[..], EntryKind::File, 3)
        );
        let mut dir = ns
            .open_dir(&mut io, &mut cache, b"/dir", &mut seed)
            .unwrap();
        assert_eq!(
            dir.read_into(&mut io, &mut cache, &mut seed, &mut []),
            Err(Error::NoMemory)
        );
        assert_eq!(dir.tell(), 0);
        assert_eq!(
            dir.read_into(&mut io, &mut cache, &mut seed, &mut name)
                .unwrap()
                .unwrap()
                .name,
            b"."
        );
        assert_eq!(
            dir.read_into(&mut io, &mut cache, &mut seed, &mut name)
                .unwrap()
                .unwrap()
                .name,
            b".."
        );
        assert_eq!(
            dir.read_into(&mut io, &mut cache, &mut seed, &mut name[..3]),
            Err(Error::NoMemory)
        );
        assert_eq!(dir.tell(), 2);
        assert_eq!(
            dir.read_into(&mut io, &mut cache, &mut seed, &mut name)
                .unwrap()
                .unwrap()
                .name,
            b"file"
        );
        assert_eq!(
            dir.read_into(&mut io, &mut cache, &mut seed, &mut name),
            Ok(None)
        );
    }

    #[test]
    fn resolves_and_stats_paths_across_pairs() {
        let mut device = image(false);
        let mut rb = [0; 128];
        let mut cache = Cache::new(&mut rb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let ns = namespace();
        let mut seed = 0;
        assert_eq!(
            ns.stat(&mut io, &mut cache, b"///./..", &mut seed)
                .unwrap()
                .name,
            b"/"
        );
        let info = ns
            .stat(&mut io, &mut cache, b"//dir///file", &mut seed)
            .unwrap();
        assert_eq!(
            (info.name, info.kind, info.size),
            (b"file".to_vec(), EntryKind::File, 3)
        );
        let info = ns
            .stat(&mut io, &mut cache, b"missing/../zeta", &mut seed)
            .unwrap();
        assert_eq!((info.name, info.size), (b"zeta".to_vec(), 0x1234));
        assert!(matches!(
            ns.resolve(&mut io, &mut cache, b"dir/file/child", &mut seed),
            Err(Error::NotDir)
        ));
        assert!(matches!(
            ns.resolve(&mut io, &mut cache, b"dir/no", &mut seed),
            Err(Error::NotFound)
        ));
        assert!(matches!(
            ns.resolve(&mut io, &mut cache, b"a\0b", &mut seed),
            Err(Error::InvalidPath)
        ));
        assert!(matches!(
            ns.open_dir(&mut io, &mut cache, b"zeta", &mut seed),
            Err(Error::NotDir)
        ));
    }

    #[test]
    fn iterates_split_directory_and_seeks() {
        let mut device = image(false);
        let mut rb = [0; 128];
        let mut cache = Cache::new(&mut rb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut seed = 0;
        let mut dir = namespace()
            .open_dir(&mut io, &mut cache, b"/", &mut seed)
            .unwrap();
        for name in [&b"."[..], &b".."[..], &b"dir"[..], &b"zeta"[..]] {
            assert_eq!(
                dir.read(&mut io, &mut cache, &mut seed)
                    .unwrap()
                    .unwrap()
                    .name,
                name
            );
        }
        assert_eq!(dir.tell(), 4);
        assert_eq!(dir.read(&mut io, &mut cache, &mut seed), Ok(None));
        dir.seek(&mut io, &mut cache, 3, &mut seed).unwrap();
        assert_eq!(dir.tell(), 3);
        assert_eq!(
            dir.read(&mut io, &mut cache, &mut seed)
                .unwrap()
                .unwrap()
                .name,
            b"zeta"
        );
        dir.seek(&mut io, &mut cache, 0, &mut seed).unwrap();
        assert_eq!(
            dir.read(&mut io, &mut cache, &mut seed)
                .unwrap()
                .unwrap()
                .name,
            b"."
        );
        assert_eq!(
            dir.seek(&mut io, &mut cache, 5, &mut seed),
            Err(Error::OutOfBounds)
        );
    }

    #[test]
    fn honors_pending_move_and_rejects_split_cycles() {
        let mut device = image(false);
        let mut rb = [0; 128];
        let mut cache = Cache::new(&mut rb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut seed = 0;
        let mut ns = namespace();
        ns.global = Some(GlobalState {
            tag: Tag::new(0x401, 1, 0).0,
            pair: [0, 1],
        });
        assert!(matches!(
            ns.resolve(&mut io, &mut cache, b"dir", &mut seed),
            Err(Error::NotFound)
        ));
        let mut dir = ns.open_dir(&mut io, &mut cache, b"/", &mut seed).unwrap();
        dir.read(&mut io, &mut cache, &mut seed).unwrap();
        dir.read(&mut io, &mut cache, &mut seed).unwrap();
        assert_eq!(
            dir.read(&mut io, &mut cache, &mut seed)
                .unwrap()
                .unwrap()
                .name,
            b"zeta"
        );

        let mut device = image(true);
        let mut rb = [0; 128];
        let mut cache = Cache::new(&mut rb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut seed = 0;
        assert!(matches!(
            ns.resolve(&mut io, &mut cache, b"unknown", &mut seed),
            Err(Error::Corrupt)
        ));
    }

    #[test]
    fn skips_empty_split_pairs() {
        let mut device = image(false);
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut cache = Cache::new(&mut rb);
        let mut pcache = Cache::new(&mut pb);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut commit = Commit::new_block(&mut io, &mut pcache, &mut cache, 4, 1, None).unwrap();
        commit
            .attr(
                &mut io,
                &mut pcache,
                &mut cache,
                Tag::new(LFS_TYPE_HARDTAIL, ROOT_ID, 8).0,
                Source::Memory(&[6, 0, 0, 0, 7, 0, 0, 0]),
            )
            .unwrap();
        commit
            .finish(&mut io, &mut pcache, &mut cache, 0x0002_0001)
            .unwrap();
        let mut commit = Commit::new_block(&mut io, &mut pcache, &mut cache, 6, 0, None).unwrap();
        commit
            .attr(
                &mut io,
                &mut pcache,
                &mut cache,
                Tag::new(LFS_TYPE_REG, 0, 4).0,
                Source::Memory(b"zeta"),
            )
            .unwrap();
        commit
            .attr(
                &mut io,
                &mut pcache,
                &mut cache,
                Tag::new(LFS_TYPE_INLINESTRUCT, 0, 0).0,
                Source::Memory(&[]),
            )
            .unwrap();
        commit
            .finish(&mut io, &mut pcache, &mut cache, 0x0002_0001)
            .unwrap();
        let mut seed = 0;
        let mut dir = namespace()
            .open_dir(&mut io, &mut cache, b"/", &mut seed)
            .unwrap();
        for expected in [&b"."[..], &b".."[..], &b"dir"[..], &b"zeta"[..]] {
            assert_eq!(
                dir.read(&mut io, &mut cache, &mut seed)
                    .unwrap()
                    .unwrap()
                    .name,
                expected
            );
        }
        dir.seek(&mut io, &mut cache, 3, &mut seed).unwrap();
        assert_eq!(
            dir.read(&mut io, &mut cache, &mut seed)
                .unwrap()
                .unwrap()
                .name,
            b"zeta"
        );
    }
}

impl DirCursor {
    fn next_pair<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        cache: &mut Cache<'_>,
        seed: &mut u32,
    ) -> Result<bool> {
        if !self.dir.split {
            return Ok(false);
        }
        if self.pairs_seen >= io.device.config().block_count {
            return Err(Error::Corrupt);
        }
        self.dir = self.namespace.fetch(io, cache, self.dir.tail, seed)?;
        self.pairs_seen += 1;
        self.id = 0;
        Ok(true)
    }

    /// Read into caller storage. A short buffer returns `NoMemory` without
    /// consuming the entry, so the caller may retry with a larger buffer.
    pub fn read_into<'a, D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        cache: &mut Cache<'_>,
        seed: &mut u32,
        buffer: &'a mut [u8],
    ) -> Result<Option<InfoRef<'a>>> {
        if self.pos < 2 {
            let len = self.pos as usize + 1;
            if buffer.len() < len {
                return Err(Error::NoMemory);
            }
            buffer[..len].fill(b'.');
            self.pos += 1;
            return Ok(Some(InfoRef {
                name: &buffer[..len],
                kind: EntryKind::Directory,
                size: 0,
            }));
        }
        loop {
            if self.id == self.dir.count {
                if !self.next_pair(io, cache, seed)? {
                    return Ok(None);
                }
                continue;
            }
            let info = entry_info(io, cache, &self.dir, self.namespace.global, self.id, buffer);
            match info {
                Ok((len, kind, size)) => {
                    self.id += 1;
                    self.pos += 1;
                    return Ok(Some(InfoRef {
                        name: &buffer[..len],
                        kind,
                        size,
                    }));
                }
                Err(Error::NotFound) => self.id += 1,
                Err(err) => return Err(err),
            }
        }
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub fn read<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        cache: &mut Cache<'_>,
        seed: &mut u32,
    ) -> Result<Option<Info>> {
        let mut buffer = name_buffer()?;
        let Some(info) = self.read_into(io, cache, seed, &mut buffer)? else {
            return Ok(None);
        };
        let (len, kind, size) = (info.name.len(), info.kind, info.size);
        buffer.truncate(len);
        Ok(Some(Info {
            name: buffer,
            kind,
            size,
        }))
    }

    /// Seek using the C v2.9 directory-offset convention. As in C, seeking
    /// assumes normal root superblock layout and no pending move in the
    /// traversed directory.
    pub fn seek<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        cache: &mut Cache<'_>,
        offset: u32,
        seed: &mut u32,
    ) -> Result<()> {
        self.rewind(io, cache, seed)?;
        self.pos = offset.min(2);
        let mut remaining = offset - self.pos;
        if remaining > 0 && self.head.iter().any(|b| self.namespace.root.contains(b)) {
            self.id = 1;
        }
        while remaining > 0 {
            if self.id >= self.dir.count {
                if self.id > self.dir.count || !self.next_pair(io, cache, seed)? {
                    return Err(Error::OutOfBounds);
                }
            }
            let count = u32::from(self.dir.count - self.id).min(remaining);
            self.id += count as u16;
            self.pos += count;
            remaining -= count;
        }
        Ok(())
    }
}
