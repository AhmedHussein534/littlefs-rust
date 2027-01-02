// Derived from littlefs lfs.c namespace mutations.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause

//! Restricted, caller-coordinated path mutations. This is not a writable mount.

use super::{
    BlockIo, Cache,
    allocator::BlockAllocator,
    commit::{Commit, Source},
    file::{self, File, FileConfig},
    metadata::{self, Directory, GlobalState, LocatedTag, Query},
    namespace::{self, Namespace},
    open_files::{Identity, MetadataChange, Registry, TrackedMutation},
};
use crate::{
    BlockDevice,
    format::{
        LFS_TYPE_CREATE, LFS_TYPE_DELETE, LFS_TYPE_DIR, LFS_TYPE_DIRSTRUCT, LFS_TYPE_MOVESTATE,
        LFS_TYPE_REG, LFS_TYPE_SOFTTAIL, LFS_TYPE_USERATTR, Tag,
    },
    types::{Error, Result},
};
use alloc::vec::Vec;

pub(super) fn check(ns: &Namespace, config: FileConfig) -> Result<()> {
    if !(0x0002_0000..=0x0002_0001).contains(&ns.disk_version)
        || config.disk_version != ns.disk_version
    {
        return Err(Error::Unsupported);
    }
    ns.global
        .ok_or(Error::Unsupported)?
        .require_no_pending_state()
}

pub(super) fn parent<'a, D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    path: &'a [u8],
    seed: &mut u32,
) -> Result<(Directory, &'a [u8])> {
    if path.contains(&0) {
        return Err(Error::InvalidPath);
    }
    let start = path.iter().rposition(|b| *b == b'/').map_or(0, |p| p + 1);
    let name = &path[start..];
    if name.is_empty() || name == b"." || name == b".." {
        return Err(Error::Unsupported);
    }
    let entry = ns.resolve(io, cache, &path[..start], seed)?;
    let pair = ns.entry_pair(io, cache, &entry)?;
    let dir = ns.fetch(io, cache, pair, seed)?;
    Ok((dir, name))
}

fn same_pair(a: [u32; 2], b: [u32; 2]) -> bool {
    a == b || a == [b[1], b[0]]
}

fn predecessor<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    child: [u32; 2],
    config: FileConfig,
    seed: &mut u32,
) -> Result<Directory> {
    let mut current = metadata::fetch(io, cache, [0, 1], config.disk_version, seed)?;
    let mut visited = Vec::new();
    loop {
        if visited.len() >= io.device.config().block_count
            || visited
                .iter()
                .any(|pair: &[u32; 2]| pair.iter().any(|b| current.pair.contains(b)))
        {
            return Err(Error::Corrupt);
        }
        visited.push(current.pair);
        if same_pair(current.tail, child) {
            return Ok(current);
        }
        current = metadata::fetch(io, cache, current.tail, config.disk_version, seed)?;
    }
}

fn validate_name(name: &[u8], config: FileConfig) -> Result<()> {
    if name.len() > config.name_max as usize || name.len() > 0x3fe {
        return Err(Error::NameTooLong);
    }
    Ok(())
}

/// Create a new regular file, failing if the name already exists.
///
/// The caller must serialize all access, supply a complete normalized mount
/// state, a current v2.0 or v2.1 superblock, and an allocator excluding every live
/// and in-flight block. A failure requires discarding caches and remounting.
/// Open descriptors and cursors must be discarded after mutations.
pub fn create<D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    path: &[u8],
    data: &[u8],
    scratch: &mut [u8],
    config: FileConfig,
    seed: &mut u32,
    allocator: impl BlockAllocator<D>,
) -> Result<(Directory, File)> {
    check(ns, config)?;
    let (dir, name) = parent(ns, io, rcache, path, seed)?;
    File::create_in_chain(
        io,
        pcache,
        rcache,
        &dir,
        ns.global.unwrap(),
        name,
        data,
        scratch,
        config,
        *seed,
        allocator,
    )
}

/// Create an empty path entry with registered allocation, automatic splitting,
/// and reference-discovered wear relocation when compaction is due.
///
/// The mount, lookahead and registry must be serialized, all live files and
/// unpublished allocations registered, and traversal scratch complete. Any
/// error after a topology commit poisons the registry and requires remount.
pub fn create_automatically<const N: usize, D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    path: &[u8],
    config: FileConfig,
    seed: &mut u32,
    lookahead: &mut super::allocator::Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut super::allocator::RegisteredTraversalScratch<'_>,
) -> Result<(Directory, File)> {
    check(ns, config)?;
    let global = ns.global.unwrap();
    let (head, name) = parent(ns, io, rcache, path, seed)?;
    file::validate_name(name, config.name_max)?;
    let found = metadata::lookup_name_chain(
        io,
        rcache,
        &head,
        Some(global),
        name,
        config.disk_version,
        seed,
    )?;
    if found.entry_type.is_some() {
        return Err(Error::AlreadyExists);
    }
    let directory = found.directory;
    let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
    let needed = 12usize.checked_add(name.len()).ok_or(Error::NoSpace)?;
    let needs_compaction = !directory.erased
        || directory.count >= 0x3ff
        || needed > file::metadata_capacity(limit, directory.offset, config.disk_version);
    let expand = needs_compaction
        && same_pair(directory.pair, ns.root)
        && super::allocator::root_expansion_due::<N, D>(
            io, rcache, &directory, config, registry, scratch,
        )?;
    let relocate = needs_compaction && config.metadata_relocation_due(&directory)?;
    let mut active_ns = *ns;
    if expand {
        let expanded = super::allocator::expand_root_registered::<N, D>(
            io, pcache, rcache, &directory, global, config, *seed, lookahead, registry, scratch,
        )?;
        active_ns.root = expanded.value.1.pair;
    } else if relocate {
        let (_, _, root) = super::allocator::compact_directory_discovering_with_root::<N, D>(
            io, pcache, rcache, &directory, global, config, *seed, lookahead, registry, scratch,
        )?;
        active_ns.root = root.pair;
    }
    let mut finish = |registry: &mut Registry<'_, '_>| {
        let (head, name) = if relocate || expand {
            parent(&active_ns, io, rcache, path, seed)?
        } else {
            (head, name)
        };
        super::allocator::create_file_with_split::<N, D>(
            io, pcache, rcache, &head, global, name, config, *seed, lookahead, registry, scratch,
        )
        .map(|result| result.value)
    };
    if relocate || expand {
        registry.after_metadata_commit(finish)
    } else {
        finish(registry)
    }
}

fn prepare_rename_segment<const N: usize, D: BlockDevice>(
    ns: &mut Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    cache: &mut Cache<'_>,
    directory: &Directory,
    id: u16,
    required: usize,
    config: FileConfig,
    seed: u32,
    lookahead: &mut super::allocator::Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut super::allocator::RegisteredTraversalScratch<'_>,
) -> Result<bool> {
    let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
    if directory.erased
        && directory.count < 0x3ff
        && file::metadata_capacity(limit, directory.offset, config.disk_version) >= required
    {
        return Ok(false);
    }
    let global = ns.global.unwrap();
    if same_pair(directory.pair, ns.root)
        && super::allocator::root_expansion_due::<N, D>(
            io, cache, directory, config, registry, scratch,
        )?
    {
        let result = super::allocator::expand_root_registered::<N, D>(
            io, pcache, cache, directory, global, config, seed, lookahead, registry, scratch,
        )?;
        ns.root = result.value.1.pair;
        return Ok(true);
    }
    if config.metadata_relocation_due(directory)? {
        let (_, _, root) = super::allocator::compact_directory_discovering_with_root::<N, D>(
            io, pcache, cache, directory, global, config, seed, lookahead, registry, scratch,
        )?;
        ns.root = root.pair;
        return Ok(true);
    }
    if let Some(at) =
        file::split_point_for_insert(io, pcache, cache, directory, id, required, config)?
    {
        super::allocator::split_segment_registered::<N, D>(
            io, pcache, cache, directory, global, at, config, seed, lookahead, registry, scratch,
        )?;
        return Ok(true);
    }
    Ok(false)
}

/// Rename through registered split, expansion and wear-relocation transactions.
/// Unsupported predecessor commits and ambiguous topologies fail closed.
pub fn rename_automatically<const N: usize, D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    cache: &mut Cache<'_>,
    old: &[u8],
    new: &[u8],
    config: FileConfig,
    seed: &mut u32,
    lookahead: &mut super::allocator::Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut super::allocator::RegisteredTraversalScratch<'_>,
) -> Result<Directory> {
    check(ns, config)?;
    let source = tracked_lookup(ns, io, cache, old, config, *seed)?;
    let kind = source.entry_type.ok_or(Error::NotFound)?;
    let (_, name) = parent(ns, io, cache, new, seed)?;
    validate_name(name, config)?;
    let destination = tracked_lookup(ns, io, cache, new, config, *seed)?;
    if same_pair(source.directory.pair, destination.directory.pair)
        && source.id == destination.id
        && destination.entry_type.is_some()
    {
        return Ok(source.directory);
    }
    if let Some(dest_kind) = destination.entry_type {
        if dest_kind != kind {
            return Err(if dest_kind == LFS_TYPE_DIR {
                Error::IsDir
            } else {
                Error::NotDir
            });
        }
    }
    if kind == LFS_TYPE_DIR && !same_pair(source.directory.pair, destination.directory.pair) {
        validate_directory_move(ns, io, cache, old, new, seed)?;
    }
    let mut active_ns = *ns;
    registry.after_metadata_commit(|registry| {
        for _ in 0..io.device.config().block_count {
            let source = tracked_lookup(&active_ns, io, cache, old, config, *seed)?;
            let kind = source.entry_type.ok_or(Error::NotFound)?;
            let destination = tracked_lookup(&active_ns, io, cache, new, config, *seed)?;
            let (_, name) = parent(&active_ns, io, cache, new, seed)?;
            let attrs = attributes(io, cache, &source.directory, source.id)?;
            let attrs_size = attrs
                .iter()
                .try_fold(0usize, |total, attr| {
                    total.checked_add(4)?.checked_add(attr.size)
                })
                .ok_or(Error::NoSpace)?;
            let same = same_pair(source.directory.pair, destination.directory.pair);
            let required = 8usize
                .checked_add(name.len())
                .and_then(|n| n.checked_add(attrs_size))
                .and_then(|n| {
                    n.checked_add(if destination.entry_type.is_some() {
                        4
                    } else {
                        0
                    })
                })
                .and_then(|n| n.checked_add(if same { 4 } else { 16 }))
                .and_then(|n| {
                    n.checked_add(
                        if kind == LFS_TYPE_DIR && destination.entry_type.is_some() {
                            28
                        } else {
                            0
                        },
                    )
                })
                .ok_or(Error::NoSpace)?;
            let source_required = if same { required } else { 20 };
            if prepare_rename_segment::<N, D>(
                &mut active_ns,
                io,
                pcache,
                cache,
                &source.directory,
                source.id,
                source_required,
                config,
                *seed,
                lookahead,
                registry,
                scratch,
            )? {
                continue;
            }
            if !same
                && prepare_rename_segment::<N, D>(
                    &mut active_ns,
                    io,
                    pcache,
                    cache,
                    &destination.directory,
                    destination.id,
                    required,
                    config,
                    *seed,
                    lookahead,
                    registry,
                    scratch,
                )?
            {
                continue;
            }
            let change = MetadataChange::Rename {
                source: Identity {
                    pair: source.directory.pair,
                    id: source.id,
                },
                destination: Identity {
                    pair: destination.directory.pair,
                    id: destination.id,
                },
                replace: destination.entry_type.is_some(),
            };
            let attempt = super::allocator::rename_path_registered::<N, D>(
                &active_ns, io, pcache, cache, old, new, config, seed, lookahead, registry,
                scratch, change,
            )?;
            if let Some(directory) = attempt {
                return Ok(directory);
            }
            let old_after = tracked_lookup(&active_ns, io, cache, old, config, *seed)?;
            let new_after = tracked_lookup(&active_ns, io, cache, new, config, *seed)?;
            match (old_after.entry_type, new_after.entry_type) {
                (None, Some(after_kind)) if after_kind == kind => {
                    return registry.metadata_transaction(&[change], |_| Ok(new_after.directory));
                }
                (Some(before_kind), None) if before_kind == kind => {
                    let (_, _, root) =
                        super::allocator::compact_directory_discovering_with_root::<N, D>(
                            io,
                            pcache,
                            cache,
                            &old_after.directory,
                            ns.global.unwrap(),
                            config,
                            *seed,
                            lookahead,
                            registry,
                            scratch,
                        )?;
                    active_ns.root = root.pair;
                }
                _ => return Err(Error::Corrupt),
            }
        }
        Err(Error::Unsupported)
    })
}

fn attribute_location<D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    path: &[u8],
    seed: &mut u32,
) -> Result<(Directory, u16)> {
    let entry = ns.resolve(io, cache, path, seed)?;
    match entry.parent {
        Some(parent) => Ok((parent, entry.id)),
        None => Ok((ns.fetch(io, cache, ns.root, seed)?, 0)),
    }
}

/// Set or remove an attribute with registered split and relocation fixups.
/// `None` removes the attribute. Errors after a topology commit poison the registry.
pub fn attribute_automatically<const N: usize, D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    path: &[u8],
    kind: u8,
    data: Option<&[u8]>,
    attr_max: usize,
    config: FileConfig,
    seed: &mut u32,
    lookahead: &mut super::allocator::Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut super::allocator::RegisteredTraversalScratch<'_>,
) -> Result<Directory> {
    check(ns, config)?;
    if attr_max > super::attributes::ATTR_MAX {
        return Err(Error::InvalidConfig);
    }
    if data.is_some_and(|value| value.len() > attr_max) {
        return Err(Error::NoSpace);
    }
    let (directory, _) = attribute_location(ns, io, rcache, path, seed)?;
    let required = 4usize
        .checked_add(data.map_or(0, |value| value.len()))
        .ok_or(Error::NoSpace)?;
    let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
    let compact = !directory.erased
        || file::metadata_capacity(limit, directory.offset, config.disk_version) < required;
    let expand = compact
        && same_pair(directory.pair, ns.root)
        && super::allocator::root_expansion_due::<N, D>(
            io, rcache, &directory, config, registry, scratch,
        )?;
    let relocate = compact && config.metadata_relocation_due(&directory)?;
    let mut active_ns = *ns;
    let global = ns.global.unwrap();
    if expand {
        let expanded = super::allocator::expand_root_registered::<N, D>(
            io, pcache, rcache, &directory, global, config, *seed, lookahead, registry, scratch,
        )?;
        active_ns.root = expanded.value.1.pair;
    } else if relocate {
        let (_, _, root) = super::allocator::compact_directory_discovering_with_root::<N, D>(
            io, pcache, rcache, &directory, global, config, *seed, lookahead, registry, scratch,
        )?;
        active_ns.root = root.pair;
    }
    let mut finish = |registry: &mut Registry<'_, '_>| {
        let (dir, id) = attribute_location(&active_ns, io, rcache, path, seed)?;
        let split = if dir.erased
            && file::metadata_capacity(limit, dir.offset, config.disk_version) >= required
        {
            None
        } else {
            file::split_point_for_insert(io, pcache, rcache, &dir, id, required, config)?
        };
        if let Some(at) = split {
            super::allocator::split_segment_registered::<N, D>(
                io, pcache, rcache, &dir, global, at, config, *seed, lookahead, registry, scratch,
            )?;
        }
        let mut write = |registry: &mut Registry<'_, '_>| {
            let (dir, id) = attribute_location(&active_ns, io, rcache, path, seed)?;
            let (attempt, _) = registry.metadata_reported_transaction(|_| {
                let mut needs_relocation = false;
                let result = super::attributes::mutate_signalling(
                    io,
                    pcache,
                    rcache,
                    &dir,
                    Some(global),
                    id,
                    kind,
                    data,
                    config,
                    *seed,
                    &mut needs_relocation,
                );
                if needs_relocation {
                    Ok((None, [] as [MetadataChange; 0]))
                } else {
                    Ok((Some(result?), [] as [MetadataChange; 0]))
                }
            })?;
            if let Some(directory) = attempt {
                return Ok(directory);
            }
            registry.after_metadata_commit(|registry| {
                let (fresh, _) = attribute_location(&active_ns, io, rcache, path, seed)?;
                let (_, _, root) = super::allocator::compact_directory_discovering_with_root::<N, D>(
                    io, pcache, rcache, &fresh, global, config, *seed, lookahead, registry, scratch,
                )?;
                active_ns.root = root.pair;
                let (dir, id) = attribute_location(&active_ns, io, rcache, path, seed)?;
                registry.metadata_transaction(&[], |_| match data {
                    Some(value) => super::attributes::set(io, pcache, rcache, &dir, Some(global), id,
                        kind, value, attr_max, config, *seed),
                    None => super::attributes::remove(io, pcache, rcache, &dir, Some(global), id,
                        kind, config, *seed),
                })
            })
        };
        if split.is_some() {
            registry.after_metadata_commit(write)
        } else {
            write(registry)
        }
    };
    if expand || relocate {
        registry.after_metadata_commit(finish)
    } else {
        finish(registry)
    }
}

/// Create a directory with registered split and wear-relocation fixups.
/// Unsupported predecessor commits fail closed and require recovery after an
/// uncertain metadata transaction.
pub fn mkdir_automatically<const N: usize, D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    path: &[u8],
    config: FileConfig,
    seed: &mut u32,
    lookahead: &mut super::allocator::Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut super::allocator::RegisteredTraversalScratch<'_>,
) -> Result<Directory> {
    check(ns, config)?;
    let (head, name) = parent(ns, io, rcache, path, seed)?;
    validate_name(name, config)?;
    let found = metadata::lookup_name_chain(
        io,
        rcache,
        &head,
        ns.global,
        name,
        config.disk_version,
        seed,
    )?;
    if found.entry_type.is_some() {
        return Err(Error::AlreadyExists);
    }
    let directory = found.directory;
    let required = 36usize.checked_add(name.len()).ok_or(Error::NoSpace)?;
    let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
    let needs_compaction = !directory.erased
        || directory.count >= 0x3ff
        || file::metadata_capacity(limit, directory.offset, config.disk_version) < required;
    let expand = needs_compaction
        && same_pair(directory.pair, ns.root)
        && super::allocator::root_expansion_due::<N, D>(
            io, rcache, &directory, config, registry, scratch,
        )?;
    let relocate = needs_compaction && config.metadata_relocation_due(&directory)?;
    let mut active_ns = *ns;
    let global = ns.global.unwrap();
    if expand {
        let expanded = super::allocator::expand_root_registered::<N, D>(
            io, pcache, rcache, &directory, global, config, *seed, lookahead, registry, scratch,
        )?;
        active_ns.root = expanded.value.1.pair;
    } else if relocate {
        let (_, _, root) = super::allocator::compact_directory_discovering_with_root::<N, D>(
            io, pcache, rcache, &directory, global, config, *seed, lookahead, registry, scratch,
        )?;
        active_ns.root = root.pair;
    }
    let mut finish = |registry: &mut Registry<'_, '_>| {
        let current = tracked_lookup(&active_ns, io, rcache, path, config, *seed)?;
        if current.entry_type.is_some() {
            return Err(Error::AlreadyExists);
        }
        let dir = current.directory;
        let split = if dir.erased
            && dir.count < 0x3ff
            && file::metadata_capacity(limit, dir.offset, config.disk_version) >= required
        {
            None
        } else {
            file::split_point_for_insert(io, pcache, rcache, &dir, current.id, required, config)?
        };
        if let Some(at) = split {
            super::allocator::split_segment_registered::<N, D>(
                io, pcache, rcache, &dir, global, at, config, *seed, lookahead, registry, scratch,
            )?;
        }
        let mut create = |registry: &mut Registry<'_, '_>| {
            let current = tracked_lookup(&active_ns, io, rcache, path, config, *seed)?;
            if current.entry_type.is_some() {
                return Err(Error::AlreadyExists);
            }
            let change = MetadataChange::Insert {
                pair: current.directory.pair,
                id: current.id,
            };
            let original_tail = current.directory.tail;
            let attempt = super::allocator::mkdir_path_registered::<N, D>(
                &active_ns, io, pcache, rcache, path, config, seed, lookahead, registry, scratch,
                change,
            )?;
            match attempt {
                super::allocator::MkdirAttempt::Published(directory) => Ok(directory),
                super::allocator::MkdirAttempt::Relocate(child_pair) => registry
                    .after_metadata_commit(|registry| {
                        let found = tracked_lookup(&active_ns, io, rcache, path, config, *seed)?;
                        if found.entry_type.is_some() {
                            let entry = active_ns.resolve(io, rcache, path, seed)?;
                            let actual_pair = active_ns.entry_pair(io, rcache, &entry)?;
                            let child = metadata::fetch(
                                io,
                                rcache,
                                actual_pair,
                                config.disk_version,
                                seed,
                            )?;
                            if found.entry_type != Some(LFS_TYPE_DIR)
                                || !same_pair(child_pair, actual_pair)
                                || found.directory.split
                                || !same_pair(found.directory.tail, child_pair)
                                || child.split
                                || child.count != 0
                                || !same_pair(child.tail, original_tail)
                            {
                                return Err(Error::Corrupt);
                            }
                            super::allocator::commit_lookahead(lookahead);
                            return registry
                                .metadata_transaction(&[change], |_| Ok(found.directory));
                        }
                        super::allocator::commit_lookahead(lookahead);
                        let (_, _, root) =
                            super::allocator::compact_directory_discovering_with_root::<N, D>(
                                io,
                                pcache,
                                rcache,
                                &found.directory,
                                global,
                                config,
                                *seed,
                                lookahead,
                                registry,
                                scratch,
                            )?;
                        active_ns.root = root.pair;
                        let current = tracked_lookup(&active_ns, io, rcache, path, config, *seed)?;
                        if current.entry_type.is_some() {
                            return Err(Error::Corrupt);
                        }
                        let change = MetadataChange::Insert {
                            pair: current.directory.pair,
                            id: current.id,
                        };
                        match super::allocator::mkdir_path_registered::<N, D>(
                            &active_ns, io, pcache, rcache, path, config, seed, lookahead,
                            registry, scratch, change,
                        )? {
                            super::allocator::MkdirAttempt::Published(directory) => Ok(directory),
                            super::allocator::MkdirAttempt::Relocate(_) => Err(Error::Unsupported),
                        }
                    }),
            }
        };
        if split.is_some() {
            registry.after_metadata_commit(create)
        } else {
            create(registry)
        }
    };
    if expand || relocate {
        registry.after_metadata_commit(finish)
    } else {
        finish(registry)
    }
}

struct OptionalRemove(Option<MetadataChange>);

impl AsRef<[MetadataChange]> for OptionalRemove {
    fn as_ref(&self) -> &[MetadataChange] {
        self.0.as_slice()
    }
}

fn remove_regular_automatically<const N: usize, D: BlockDevice>(
    ns: &mut Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    path: &[u8],
    directory: &Directory,
    id: u16,
    config: FileConfig,
    seed: &mut u32,
    lookahead: &mut super::allocator::Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut super::allocator::RegisteredTraversalScratch<'_>,
) -> Result<Directory> {
    let global = ns.global.unwrap();
    File::open(io, rcache, directory, Some(global), id)?;
    let change = MetadataChange::Remove {
        pair: directory.pair,
        id,
    };
    let (result, _) = registry.metadata_reported_transaction(|_| {
        let mut needs_relocation = false;
        let result = file::commit_metadata_attrs_signalling(
            io,
            pcache,
            rcache,
            directory,
            Some(global),
            config,
            *seed,
            &[(Tag::new(LFS_TYPE_DELETE, id, 0).0, Source::Memory(&[]))],
            &mut needs_relocation,
        );
        if needs_relocation {
            Ok((None, OptionalRemove(None)))
        } else {
            Ok((Some(result?), OptionalRemove(Some(change))))
        }
    })?;
    if let Some(directory) = result {
        return Ok(directory);
    }
    registry.after_metadata_commit(|registry| {
        let current = tracked_lookup(ns, io, rcache, path, config, *seed)?;
        if current.entry_type.is_none() {
            let fresh = metadata::fetch(io, rcache, directory.pair, config.disk_version, seed)?;
            return registry.metadata_transaction(&[change], |_| Ok(fresh));
        }
        if current.entry_type != Some(LFS_TYPE_REG) {
            return Err(Error::Corrupt);
        }
        let (_, _, root) = super::allocator::compact_directory_discovering_with_root::<N, D>(
            io,
            pcache,
            rcache,
            &current.directory,
            global,
            config,
            *seed,
            lookahead,
            registry,
            scratch,
        )?;
        ns.root = root.pair;
        let current = tracked_lookup(ns, io, rcache, path, config, *seed)?;
        if current.entry_type != Some(LFS_TYPE_REG) {
            return Err(Error::Corrupt);
        }
        File::open(io, rcache, &current.directory, Some(global), current.id)?;
        let change = MetadataChange::Remove {
            pair: current.directory.pair,
            id: current.id,
        };
        registry.metadata_transaction(&[change], |_| {
            file::commit_metadata_attrs(
                io,
                pcache,
                rcache,
                &current.directory,
                Some(global),
                config,
                *seed,
                &[(
                    Tag::new(LFS_TYPE_DELETE, current.id, 0).0,
                    Source::Memory(&[]),
                )],
            )
        })
    })
}

/// Remove a path with registered identity fixups and discovered wear relocation.
/// Unsupported predecessor commits remain fail-closed. All writers and open
/// files must be represented by the supplied registry and lookahead snapshot.
pub fn remove_automatically<const N: usize, D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    path: &[u8],
    config: FileConfig,
    seed: &mut u32,
    lookahead: &mut super::allocator::Lookahead<'_>,
    registry: &mut Registry<'_, '_>,
    scratch: &mut super::allocator::RegisteredTraversalScratch<'_>,
) -> Result<Directory> {
    check(ns, config)?;
    let found = tracked_lookup(ns, io, rcache, path, config, *seed)?;
    if found.entry_type.is_none() {
        return Err(Error::NotFound);
    }
    let mut active_ns = *ns;
    registry.after_metadata_commit(|registry| {
        for _ in 0..io.device.config().block_count {
            let found = tracked_lookup(&active_ns, io, rcache, path, config, *seed)?;
            let kind = found.entry_type.ok_or(Error::NotFound)?;
            let required = if kind == LFS_TYPE_DIR { 32 } else { 4 };
            if prepare_rename_segment::<N, D>(
                &mut active_ns,
                io,
                pcache,
                rcache,
                &found.directory,
                found.id,
                required,
                config,
                *seed,
                lookahead,
                registry,
                scratch,
            )? {
                continue;
            }
            if kind == LFS_TYPE_REG {
                let (head, _) = parent(&active_ns, io, rcache, path, seed)?;
                if found.directory.count > 1 || same_pair(head.pair, found.directory.pair) {
                    return remove_regular_automatically::<N, D>(
                        &mut active_ns,
                        io,
                        pcache,
                        rcache,
                        path,
                        &found.directory,
                        found.id,
                        config,
                        seed,
                        lookahead,
                        registry,
                        scratch,
                    );
                }
            }
            let change = MetadataChange::Remove {
                pair: found.directory.pair,
                id: found.id,
            };
            if kind == LFS_TYPE_DIR && !found.directory.split {
                let (head, _) = parent(&active_ns, io, rcache, path, seed)?;
                if found.directory.count > 1 || same_pair(head.pair, found.directory.pair) {
                    let entry = active_ns.resolve(io, rcache, path, seed)?;
                    let child_pair = active_ns.entry_pair(io, rcache, &entry)?;
                    let child = active_ns.fetch(io, rcache, child_pair, seed)?;
                    if child.count != 0 || child.split {
                        return Err(Error::NotEmpty);
                    }
                    if same_pair(found.directory.tail, child.pair) {
                        if child.pair.iter().any(|b| found.directory.pair.contains(b))
                            || child
                                .tail
                                .iter()
                                .any(|b| child.pair.contains(b) || found.directory.pair.contains(b))
                        {
                            return Err(Error::Unsupported);
                        }
                        let mut share = GlobalState::default();
                        metadata::xor_global_state(io, rcache, &child, &mut share)?;
                        let mut expected_share = GlobalState::default();
                        metadata::xor_global_state(
                            io,
                            rcache,
                            &found.directory,
                            &mut expected_share,
                        )?;
                        expected_share.xor(share);
                        let (attempt, _) = registry.metadata_reported_transaction(|_| {
                            let mut needs_relocation = false;
                            let result = file::commit_tail_and_state_signalling(
                                io,
                                pcache,
                                rcache,
                                &found.directory,
                                Some((child.tail, false)),
                                Some(found.id),
                                share,
                                config,
                                *seed,
                                true,
                                &mut needs_relocation,
                            );
                            if needs_relocation {
                                Ok((None, OptionalRemove(None)))
                            } else {
                                Ok((Some(result?), OptionalRemove(Some(change))))
                            }
                        })?;
                        if let Some(directory) = attempt {
                            return Ok(directory);
                        }
                        let after = tracked_lookup(&active_ns, io, rcache, path, config, *seed)?;
                        if after.entry_type.is_none() {
                            let fresh = metadata::fetch(
                                io,
                                rcache,
                                found.directory.pair,
                                config.disk_version,
                                seed,
                            )?;
                            let mut actual_share = GlobalState::default();
                            metadata::xor_global_state(io, rcache, &fresh, &mut actual_share)?;
                            if fresh.split
                                || !same_pair(fresh.tail, child.tail)
                                || actual_share != expected_share
                            {
                                return Err(Error::Corrupt);
                            }
                            return registry.metadata_transaction(&[change], |_| Ok(fresh));
                        }
                        if after.entry_type != Some(LFS_TYPE_DIR)
                            || !same_pair(after.directory.pair, found.directory.pair)
                        {
                            return Err(Error::Corrupt);
                        }
                        let entry = active_ns.resolve(io, rcache, path, seed)?;
                        if !same_pair(active_ns.entry_pair(io, rcache, &entry)?, child_pair) {
                            return Err(Error::Corrupt);
                        }
                        let (_, _, root) =
                            super::allocator::compact_directory_discovering_with_root::<N, D>(
                                io,
                                pcache,
                                rcache,
                                &after.directory,
                                active_ns.global.unwrap(),
                                config,
                                *seed,
                                lookahead,
                                registry,
                                scratch,
                            )?;
                        active_ns.root = root.pair;
                        continue;
                    }
                }
            }
            return super::allocator::remove_path_registered::<N, D>(
                &active_ns, io, pcache, rcache, path, config, seed, lookahead, registry, scratch,
                change,
            );
        }
        Err(Error::Unsupported)
    })
}

/// Remove a file or an empty directory, using an orphan marker when its
/// predecessor differs from its parent. Empty non-head split segments are
/// unlinked after deletion; a split head remains linked when it becomes empty.
pub fn remove<D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    path: &[u8],
    config: FileConfig,
    seed: &mut u32,
    mut allocator: impl BlockAllocator<D>,
) -> Result<Directory> {
    check(ns, config)?;
    let (head, name) = parent(ns, io, rcache, path, seed)?;
    let found = metadata::lookup_name_chain(
        io,
        rcache,
        &head,
        ns.global,
        name,
        config.disk_version,
        seed,
    )?;
    let dir = found.directory;
    let split_predecessor =
        if found.entry_type.is_some() && dir.count <= 1 && !same_pair(head.pair, dir.pair) {
            let pred = predecessor(io, rcache, dir.pair, config, seed)?;
            if !pred.split {
                return Err(Error::Unsupported);
            }
            Some(pred)
        } else {
            None
        };
    match found.entry_type {
        None => Err(Error::NotFound),
        Some(LFS_TYPE_DIR) => {
            let entry = ns.resolve(io, rcache, path, seed)?;
            let pair = ns.entry_pair(io, rcache, &entry)?;
            let child = ns.fetch(io, rcache, pair, seed)?;
            if child.count != 0 || child.split {
                return Err(Error::NotEmpty);
            }
            let mut share = GlobalState::default();
            metadata::xor_global_state(io, rcache, &child, &mut share)?;
            if child.pair.iter().any(|b| dir.pair.contains(b))
                || child
                    .tail
                    .iter()
                    .any(|b| child.pair.contains(b) || dir.pair.contains(b))
            {
                return Err(Error::Unsupported);
            }
            if !same_pair(dir.tail, child.pair) {
                let predecessor = predecessor(io, rcache, child.pair, config, seed)?;
                if predecessor.split
                    || predecessor.pair.iter().any(|b| {
                        dir.pair.contains(b) || child.pair.contains(b) || child.tail.contains(b)
                    })
                {
                    return Err(Error::Unsupported);
                }
                allocator.begin()?;
                let result = (|| {
                    let delta = GlobalState {
                        tag: 0x8000_0000,
                        pair: [0, 0],
                    };
                    file::commit_tail_and_state(
                        io,
                        pcache,
                        rcache,
                        &predecessor,
                        None,
                        None,
                        GlobalState::default(),
                        config,
                        *seed,
                    )?;
                    let updated = file::commit_tail_and_state(
                        io,
                        pcache,
                        rcache,
                        &dir,
                        None,
                        Some(found.id),
                        delta,
                        config,
                        *seed,
                    )?;
                    let mut unlink_delta = delta;
                    unlink_delta.xor(share);
                    file::commit_tail_and_state(
                        io,
                        pcache,
                        rcache,
                        &predecessor,
                        Some((child.tail, false)),
                        None,
                        unlink_delta,
                        config,
                        *seed,
                    )?;
                    let updated = if let Some(pred) = split_predecessor {
                        let pred =
                            metadata::fetch(io, rcache, pred.pair, config.disk_version, seed)?;
                        file::drop_empty_segment(
                            io,
                            pcache,
                            rcache,
                            &pred,
                            GlobalState::default(),
                            config,
                            *seed,
                        )?
                    } else {
                        updated
                    };
                    allocator.committed();
                    Ok(updated)
                })();
                if result.is_err() {
                    allocator.failed();
                }
                return result;
            }
            if dir.split {
                return Err(Error::Unsupported);
            }
            allocator.begin()?;
            let result = (|| {
                let updated = file::commit_tail_and_state(
                    io,
                    pcache,
                    rcache,
                    &dir,
                    Some((child.tail, false)),
                    Some(found.id),
                    share,
                    config,
                    *seed,
                )?;
                if let Some(pred) = split_predecessor {
                    let pred = metadata::fetch(io, rcache, pred.pair, config.disk_version, seed)?;
                    file::drop_empty_segment(
                        io,
                        pcache,
                        rcache,
                        &pred,
                        GlobalState::default(),
                        config,
                        *seed,
                    )
                } else {
                    Ok(updated)
                }
            })();
            if result.is_ok() {
                allocator.committed();
            } else {
                allocator.failed();
            }
            result
        }
        Some(LFS_TYPE_REG) => {
            if let Some(pred) = split_predecessor {
                allocator.begin()?;
                let result = (|| {
                    file::commit_tail_and_state(
                        io,
                        pcache,
                        rcache,
                        &dir,
                        None,
                        Some(found.id),
                        GlobalState::default(),
                        config,
                        *seed,
                    )?;
                    let pred = metadata::fetch(io, rcache, pred.pair, config.disk_version, seed)?;
                    let updated = file::drop_empty_segment(
                        io,
                        pcache,
                        rcache,
                        &pred,
                        GlobalState::default(),
                        config,
                        *seed,
                    )?;
                    allocator.committed();
                    Ok(updated)
                })();
                if result.is_err() {
                    allocator.failed();
                }
                result
            } else {
                File::open(io, rcache, &dir, ns.global, found.id)?
                    .remove(io, pcache, rcache, &dir, config, *seed, allocator)
            }
        }
        Some(_) => Err(Error::Corrupt),
    }
}

/// Create a directory in an existing parent segment, using an orphan marker
/// when the containing segment is not the tail predecessor. Relocation and
/// automatic splitting are not implemented. Corrupt
/// freshly allocated child blocks, including the initial child commit, are
/// retried only when the allocator guarantees transaction-long reservations.
/// Sync errors and errors after publication are never retried.
pub fn mkdir<D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    path: &[u8],
    config: FileConfig,
    seed: &mut u32,
    allocator: impl BlockAllocator<D>,
) -> Result<Directory> {
    mkdir_signalling(
        ns, io, pcache, rcache, path, config, seed, allocator, false, &mut false, &mut None,
    )
}

pub(super) fn mkdir_signalling<D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    path: &[u8],
    config: FileConfig,
    seed: &mut u32,
    mut allocator: impl BlockAllocator<D>,
    retry_enabled: bool,
    needs_relocation: &mut bool,
    created_pair: &mut Option<[u32; 2]>,
) -> Result<Directory> {
    check(ns, config)?;
    let (head, name) = parent(ns, io, rcache, path, seed)?;
    validate_name(name, config)?;
    let found = metadata::lookup_name_chain(
        io,
        rcache,
        &head,
        ns.global,
        name,
        config.disk_version,
        seed,
    )?;
    if found.entry_type.is_some() {
        return Err(Error::AlreadyExists);
    }
    let mut dir = found.directory;
    if dir.count >= 0x3ff {
        return Err(Error::NoSpace);
    }
    allocator.begin()?;
    let result = (|| {
        let required = 4 + 4 + name.len() + 12 + if dir.split { 16 } else { 12 };
        let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
        if !dir.erased || file::metadata_capacity(limit, dir.offset, config.disk_version) < required
        {
            dir = file::compact_directory(io, pcache, rcache, &dir, ns.global, config, *seed)?;
        }
        if file::metadata_capacity(limit, dir.offset, config.disk_version) < required {
            return Err(Error::NoSpace);
        }
        let mut predecessor = dir;
        let mut visited = Vec::new();
        while predecessor.split {
            if visited.len() >= io.device.config().block_count {
                return Err(Error::Corrupt);
            }
            visited.push(predecessor.pair);
            predecessor = metadata::fetch(io, rcache, predecessor.tail, config.disk_version, seed)?;
            if visited
                .iter()
                .any(|pair: &[u32; 2]| pair.iter().any(|block| predecessor.pair.contains(block)))
            {
                return Err(Error::Corrupt);
            }
        }
        let orphan_delta = GlobalState {
            tag: 0x8000_0000,
            pair: [0, 0],
        };
        let mut parent_share = GlobalState::default();
        if dir.split {
            metadata::xor_global_state(io, rcache, &dir, &mut parent_share)?;
            parent_share.xor(orphan_delta);
        }
        let conflicts = |block| {
            predecessor.pair.contains(&block)
                || predecessor.tail.contains(&block)
                || visited.iter().any(|pair| pair.contains(&block))
        };
        let mut a = allocator.allocate(io, rcache, &dir)?;
        let mut b = allocator.allocate(io, rcache, &dir)?;
        if a == b
            || conflicts(a)
            || conflicts(b)
            || a as usize >= io.device.config().block_count
            || b as usize >= io.device.config().block_count
        {
            return Err(Error::InvalidConfig);
        }
        let mut old_tail = [0; 8];
        old_tail[..4].copy_from_slice(&predecessor.tail[0].to_le_bytes());
        old_tail[4..].copy_from_slice(&predecessor.tail[1].to_le_bytes());
        let mut retries = 0usize;
        loop {
            match io.erase_validate(rcache, b) {
                Ok(()) => break,
                Err(Error::Corrupt)
                    if retries < io.device.config().block_count && allocator.retry_bad_block(b) =>
                {
                    retries += 1;
                    rcache.drop_contents();
                    b = allocator.allocate(io, rcache, &dir)?;
                    if a == b || conflicts(b) || b as usize >= io.device.config().block_count {
                        return Err(Error::InvalidConfig);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        loop {
            let mut attempt = super::allocator::MetadataAttempt::new(&mut *io.device, [a, a]);
            let outcome = {
                let mut traced = BlockIo::new(&mut attempt, io.geometry)?;
                (|| {
                    let mut child =
                        Commit::new_block(&mut traced, pcache, rcache, a, 1, config.metadata_max)?;
                    child.attr(
                        &mut traced,
                        pcache,
                        rcache,
                        Tag::new(LFS_TYPE_SOFTTAIL, 0x3ff, 8).0,
                        Source::Memory(&old_tail),
                    )?;
                    child.finish(&mut traced, pcache, rcache, config.disk_version)
                })()
            };
            match outcome {
                Ok(_) => break,
                Err(Error::Corrupt)
                    if attempt.can_retry()
                        && retries < io.device.config().block_count
                        && allocator.retry_bad_block(a) =>
                {
                    retries += 1;
                    pcache.zero();
                    rcache.drop_contents();
                    a = allocator.allocate(io, rcache, &dir)?;
                    if a == b || conflicts(a) || a as usize >= io.device.config().block_count {
                        return Err(Error::InvalidConfig);
                    }
                }
                Err(error) => return Err(error),
            }
        }

        let mut pair = [0; 8];
        pair[..4].copy_from_slice(&a.to_le_bytes());
        pair[4..].copy_from_slice(&b.to_le_bytes());
        if dir.split {
            file::commit_tail_and_state(
                io,
                pcache,
                rcache,
                &predecessor,
                Some(([a, b], false)),
                None,
                orphan_delta,
                config,
                *seed,
            )?;
        }
        let share_bytes = parent_share.to_le_bytes();
        let (extra_tag, extra_data): (Tag, &[u8]) = if dir.split {
            (Tag::new(LFS_TYPE_MOVESTATE, 0x3ff, 12), &share_bytes)
        } else {
            (Tag::new(LFS_TYPE_SOFTTAIL, 0x3ff, 8), &pair)
        };
        let attrs = [
            (
                Tag::new(LFS_TYPE_CREATE, found.id, 0).0,
                Source::Memory(&[]),
            ),
            (
                Tag::new(LFS_TYPE_DIR, found.id, name.len() as u16).0,
                Source::Memory(name),
            ),
            (
                Tag::new(LFS_TYPE_DIRSTRUCT, found.id, 8).0,
                Source::Memory(&pair),
            ),
            (extra_tag.0, Source::Memory(extra_data)),
        ];
        let updated = if dir.split || !retry_enabled {
            file::commit_metadata_attrs(io, pcache, rcache, &dir, ns.global, config, *seed, &attrs)
        } else {
            let result = file::commit_metadata_attrs_signalling(
                io,
                pcache,
                rcache,
                &dir,
                ns.global,
                config,
                *seed,
                &attrs,
                needs_relocation,
            );
            if *needs_relocation {
                *created_pair = Some([a, b]);
            }
            result
        }?;
        allocator.committed();
        Ok(updated)
    })();
    if result.is_err() && !*needs_relocation {
        allocator.failed();
    }
    result
}

fn attributes<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    dir: &Directory,
    id: u16,
) -> Result<Vec<LocatedTag>> {
    let structure = metadata::find_tag(
        io,
        cache,
        dir,
        None,
        Query {
            mask: (0x700 << 20) | (0x3ff << 10),
            tag: Tag::new(LFS_TYPE_DIRSTRUCT, id, 0).0,
            offset: 0,
        },
    )?;
    let mut result = Vec::new();
    result.push(structure);
    if metadata::has_user_attributes(io, cache, dir)? {
        for typ in 0..=u8::MAX {
            match metadata::find_tag(
                io,
                cache,
                dir,
                None,
                Query {
                    mask: (0x7ff << 20) | (0x3ff << 10),
                    tag: Tag::new(LFS_TYPE_USERATTR + u16::from(typ), id, 0).0,
                    offset: 0,
                },
            ) {
                Ok(attr) => result.push(attr),
                Err(Error::NotFound) => {}
                Err(err) => return Err(err),
            }
        }
    }
    Ok(result)
}

fn validate_directory_move<D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    old: &[u8],
    new: &[u8],
    seed: &mut u32,
) -> Result<()> {
    let entry = ns.resolve(io, cache, old, seed)?;
    let moved = ns.entry_pair(io, cache, &entry)?;
    if moved.iter().any(|block| ns.root.contains(block)) {
        return Err(Error::Unsupported);
    }
    let end = new
        .iter()
        .rposition(|byte| *byte == b'/')
        .map_or(0, |index| index + 1);
    let parent = &new[..end];
    let mut pos = 0;
    while let Some((_, end)) = namespace::next_path_component(parent, &mut pos) {
        let ancestor =
            ns.resolve(io, cache, &parent[..end], seed)
                .map_err(|error| match error {
                    Error::NotFound | Error::NotDir => Error::Unsupported,
                    other => other,
                })?;
        let pair = ns
            .entry_pair(io, cache, &ancestor)
            .map_err(|error| match error {
                Error::NotDir => Error::Unsupported,
                other => other,
            })?;
        if moved.iter().any(|block| pair.contains(block)) {
            return Err(Error::Unsupported);
        }
    }
    Ok(())
}

/// Rename entries using littlefs move state for cross-pair moves.
/// Directory replacement uses orphan-marked predecessor updates when needed.
/// Cross-pair directory moves reject destinations within the moved subtree.
pub fn rename<D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    cache: &mut Cache<'_>,
    old: &[u8],
    new: &[u8],
    config: FileConfig,
    seed: &mut u32,
    allocator: impl BlockAllocator<D>,
) -> Result<Directory> {
    rename_signalling(
        ns, io, pcache, cache, old, new, config, seed, allocator, false, &mut false,
    )
}

pub(super) fn rename_signalling<D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    cache: &mut Cache<'_>,
    old: &[u8],
    new: &[u8],
    config: FileConfig,
    seed: &mut u32,
    mut allocator: impl BlockAllocator<D>,
    retry_enabled: bool,
    needs_relocation: &mut bool,
) -> Result<Directory> {
    check(ns, config)?;
    let (head, name) = parent(ns, io, cache, old, seed)?;
    let found =
        metadata::lookup_name_chain(io, cache, &head, ns.global, name, config.disk_version, seed)?;
    let mut dir = found.directory;
    let kind = found.entry_type.ok_or(Error::NotFound)?;
    let (target_head, new_name) = parent(ns, io, cache, new, seed)?;
    let destination = metadata::lookup_name_chain(
        io,
        cache,
        &target_head,
        ns.global,
        new_name,
        config.disk_version,
        seed,
    )?;
    let mut target = destination.directory;
    let same = same_pair(dir.pair, target.pair);
    if !same && dir.pair.iter().any(|b| target.pair.contains(b)) {
        return Err(Error::Unsupported);
    }
    let mut replacement_tail = None;
    let mut replacement = None;
    if let Some(dest_kind) = destination.entry_type {
        if same && destination.id == found.id {
            return Ok(dir);
        }
        if dest_kind != kind {
            return Err(if dest_kind == LFS_TYPE_DIR {
                Error::IsDir
            } else {
                Error::NotDir
            });
        }
        if dest_kind == LFS_TYPE_DIR {
            let entry = ns.resolve(io, cache, new, seed)?;
            let pair = ns.entry_pair(io, cache, &entry)?;
            let child = ns.fetch(io, cache, pair, seed)?;
            if child.count != 0 || child.split {
                return Err(Error::NotEmpty);
            }
            let source = ns.resolve(io, cache, old, seed)?;
            let source_pair = ns.entry_pair(io, cache, &source)?;
            let mut share = GlobalState::default();
            metadata::xor_global_state(io, cache, &child, &mut share)?;
            if child.pair.iter().any(|block| source_pair.contains(block))
                || child
                    .pair
                    .iter()
                    .any(|block| target.pair.contains(block) || dir.pair.contains(block))
                || source_pair.iter().any(|block| target.pair.contains(block))
                || child
                    .tail
                    .iter()
                    .any(|block| child.pair.contains(block) || target.pair.contains(block))
            {
                return Err(Error::Unsupported);
            }
            if same
                && !target.split
                && same_pair(target.tail, child.pair)
                && share == GlobalState::default()
            {
                replacement_tail = Some(child.tail);
            } else {
                let pred = predecessor(io, cache, child.pair, config, seed)?;
                if pred.split
                    || pred
                        .pair
                        .iter()
                        .any(|block| child.pair.contains(block) || child.tail.contains(block))
                    || (pred.pair.iter().any(|b| target.pair.contains(b))
                        && !same_pair(pred.pair, target.pair))
                    || (pred.pair.iter().any(|b| dir.pair.contains(b))
                        && !same_pair(pred.pair, dir.pair))
                {
                    return Err(Error::Unsupported);
                }
                replacement = Some((pred, child, share));
            }
        }
    }
    if !same && kind == LFS_TYPE_DIR {
        validate_directory_move(ns, io, cache, old, new, seed)?;
    }
    let split_predecessor = if !same && dir.count <= 1 && !same_pair(head.pair, dir.pair) {
        let pred = predecessor(io, cache, dir.pair, config, seed)?;
        if !pred.split {
            return Err(Error::Unsupported);
        }
        Some(pred)
    } else {
        None
    };
    validate_name(new_name, config)?;
    if destination.entry_type.is_none() && target.count >= 0x3ff {
        return Err(Error::NoSpace);
    }
    allocator.begin()?;
    let result = (|| {
        let mut attrs = attributes(io, cache, &dir, found.id)?;
        let required = 8
            + new_name.len()
            + attrs.iter().map(|a| 4 + a.size).sum::<usize>()
            + if destination.entry_type.is_some() {
                4
            } else {
                0
            }
            + if same { 4 } else { 16 }
            + if replacement_tail.is_some() { 12 } else { 0 }
            + if same && replacement.is_some() { 16 } else { 0 };
        let limit = config.metadata_max.unwrap_or(io.device.config().block_size);
        let source_required = if same { required } else { 20 };
        if !dir.erased
            || file::metadata_capacity(limit, dir.offset, config.disk_version) < source_required
        {
            dir = file::compact_directory(io, pcache, cache, &dir, ns.global, config, *seed)?;
            attrs = attributes(io, cache, &dir, found.id)?;
        }
        if file::metadata_capacity(limit, dir.offset, config.disk_version) < source_required {
            return Err(Error::NoSpace);
        }
        if same {
            target = dir;
        } else if !target.erased
            || file::metadata_capacity(limit, target.offset, config.disk_version) < required
        {
            target = file::compact_directory(io, pcache, cache, &target, ns.global, config, *seed)?;
        }
        if file::metadata_capacity(limit, target.offset, config.disk_version) < required {
            return Err(Error::NoSpace);
        }
        let move_state = GlobalState {
            tag: Tag::new(LFS_TYPE_DELETE, found.id, 0).0,
            pair: dir.pair,
        };
        let orphan_delta = GlobalState {
            tag: 0x8000_0000,
            pair: [0, 0],
        };
        let mut dest_share = GlobalState::default();
        if !same || replacement.is_some() {
            metadata::xor_global_state(io, cache, &target, &mut dest_share)?;
            if !same {
                dest_share.xor(move_state);
            }
            if replacement.is_some() {
                dest_share.xor(orphan_delta);
            }
        }
        if let Some((pred, _, _)) = replacement {
            let pred = metadata::fetch(io, cache, pred.pair, config.disk_version, seed)?;
            file::commit_tail_and_state(
                io,
                pcache,
                cache,
                &pred,
                None,
                None,
                GlobalState::default(),
                config,
                *seed,
            )?;
        }
        let share_bytes = dest_share.to_le_bytes();
        let mut tail_bytes = [0; 8];
        if let Some(tail) = replacement_tail {
            tail_bytes[..4].copy_from_slice(&tail[0].to_le_bytes());
            tail_bytes[4..].copy_from_slice(&tail[1].to_le_bytes());
        }
        let mut updates = Vec::new();
        updates
            .try_reserve_exact(attrs.len().checked_add(7).ok_or(Error::NoMemory)?)
            .map_err(|_| Error::NoMemory)?;
        if destination.entry_type.is_some() {
            updates.push((
                Tag::new(LFS_TYPE_DELETE, destination.id, 0).0,
                Source::Memory(&[]),
            ));
        }
        updates.push((
            Tag::new(LFS_TYPE_CREATE, destination.id, 0).0,
            Source::Memory(&[]),
        ));
        updates.push((
            Tag::new(kind, destination.id, new_name.len() as u16).0,
            Source::Memory(new_name),
        ));
        for attr in attrs {
            updates.push((
                Tag::new(Tag(attr.tag).type3(), destination.id, attr.size as u16).0,
                Source::Disk {
                    block: attr.block,
                    offset: attr.offset,
                },
            ));
        }
        if same {
            let old_id = found.id
                + u16::from(destination.entry_type.is_none() && destination.id <= found.id);
            updates.push((Tag::new(LFS_TYPE_DELETE, old_id, 0).0, Source::Memory(&[])));
            if replacement.is_some() {
                updates.push((
                    Tag::new(LFS_TYPE_MOVESTATE, 0x3ff, 12).0,
                    Source::Memory(&share_bytes),
                ));
            }
            if replacement_tail.is_some() {
                updates.push((
                    Tag::new(LFS_TYPE_SOFTTAIL, 0x3ff, 8).0,
                    Source::Memory(&tail_bytes),
                ));
            }
        } else {
            updates.push((
                Tag::new(LFS_TYPE_MOVESTATE, 0x3ff, 12).0,
                Source::Memory(&share_bytes),
            ));
        }
        let mut updated = if retry_enabled && same && destination.entry_type.is_none() {
            file::commit_metadata_attrs_signalling(
                io,
                pcache,
                cache,
                &target,
                ns.global,
                config,
                *seed,
                &updates,
                needs_relocation,
            )
        } else {
            file::commit_metadata_attrs(
                io, pcache, cache, &target, ns.global, config, *seed, &updates,
            )
        }?;
        if !same {
            file::commit_tail_and_state(
                io,
                pcache,
                cache,
                &dir,
                None,
                Some(found.id),
                move_state,
                config,
                *seed,
            )?;
        }
        if let Some((pred, child, mut share)) = replacement {
            let pred = metadata::fetch(io, cache, pred.pair, config.disk_version, seed)?;
            share.xor(orphan_delta);
            let repaired = file::commit_tail_and_state(
                io,
                pcache,
                cache,
                &pred,
                Some((child.tail, false)),
                None,
                share,
                config,
                *seed,
            )?;
            if same_pair(pred.pair, updated.pair) {
                updated = repaired;
            }
        }
        if let Some(pred) = split_predecessor {
            let pred = metadata::fetch(io, cache, pred.pair, config.disk_version, seed)?;
            let repaired = file::drop_empty_segment(
                io,
                pcache,
                cache,
                &pred,
                GlobalState::default(),
                config,
                *seed,
            )?;
            if same_pair(pred.pair, updated.pair) {
                updated = repaired;
            }
        }
        allocator.committed();
        Ok(updated)
    })();
    if result.is_err() && !*needs_relocation {
        allocator.failed();
    }
    result
}

fn tracked_lookup<D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    path: &[u8],
    config: FileConfig,
    seed: u32,
) -> Result<metadata::NameLookup> {
    check(ns, config)?;
    let mut probe = seed;
    let (head, name) = parent(ns, io, cache, path, &mut probe)?;
    metadata::lookup_name_chain(
        io,
        cache,
        &head,
        ns.global,
        name,
        config.disk_version,
        &mut probe,
    )
}

/// Create and automatically apply the insertion fixup. Registered file
/// handles must satisfy [`Registry::metadata_transaction`]'s snapshot and
/// identity requirements. No directory cursors, unregistered handles or
/// other writers may exist. Allocator and serialization rules remain in force.
pub fn create_tracked<D: BlockDevice>(
    registry: &mut Registry<'_, '_>,
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    cache: &mut Cache<'_>,
    path: &[u8],
    data: &[u8],
    scratch: &mut [u8],
    config: FileConfig,
    seed: &mut u32,
    allocator: impl BlockAllocator<D>,
) -> Result<TrackedMutation<(Directory, File)>> {
    let lookup = tracked_lookup(ns, io, cache, path, config, *seed)?;
    if lookup.entry_type.is_some() {
        return Err(Error::AlreadyExists);
    }
    let change = MetadataChange::Insert {
        pair: lookup.directory.pair,
        id: lookup.id,
    };
    let value = registry.metadata_transaction(&[change], |_| {
        create(
            ns, io, pcache, cache, path, data, scratch, config, seed, allocator,
        )
    })?;
    Ok(TrackedMutation { value, change })
}

/// Create a directory and automatically apply the insertion fixup. Existing
/// mutation safety requirements remain in force.
pub fn mkdir_tracked<D: BlockDevice>(
    registry: &mut Registry<'_, '_>,
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    cache: &mut Cache<'_>,
    path: &[u8],
    config: FileConfig,
    seed: &mut u32,
    allocator: impl BlockAllocator<D>,
) -> Result<TrackedMutation<Directory>> {
    let lookup = tracked_lookup(ns, io, cache, path, config, *seed)?;
    if lookup.entry_type.is_some() {
        return Err(Error::AlreadyExists);
    }
    let change = MetadataChange::Insert {
        pair: lookup.directory.pair,
        id: lookup.id,
    };
    let value = registry.metadata_transaction(&[change], |_| {
        mkdir(ns, io, pcache, cache, path, config, seed, allocator)
    })?;
    Ok(TrackedMutation { value, change })
}

/// Remove and automatically apply the deletion fixup. Registered file
/// handles must satisfy [`Registry::metadata_transaction`]'s snapshot and
/// identity requirements. No directory cursors, unregistered handles or
/// other writers may exist. Detached files retain reservations; other mutation
/// safety requirements remain in force.
pub fn remove_tracked<D: BlockDevice>(
    registry: &mut Registry<'_, '_>,
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    cache: &mut Cache<'_>,
    path: &[u8],
    config: FileConfig,
    seed: &mut u32,
    allocator: impl BlockAllocator<D>,
) -> Result<TrackedMutation<Directory>> {
    let lookup = tracked_lookup(ns, io, cache, path, config, *seed)?;
    if lookup.entry_type.is_none() {
        return Err(Error::NotFound);
    }
    let change = MetadataChange::Remove {
        pair: lookup.directory.pair,
        id: lookup.id,
    };
    let value = registry.metadata_transaction(&[change], |_| {
        remove(ns, io, pcache, cache, path, config, seed, allocator)
    })?;
    Ok(TrackedMutation { value, change })
}

/// Rename and automatically apply source, replacement and splice fixups,
/// including cross-pair moves. A failed operation poisons the registry because
/// either metadata commit may have become durable. Registered file handles must
/// satisfy [`Registry::metadata_transaction`]'s snapshot and identity
/// requirements. No directory cursors, unregistered handles or other writers
/// may exist; other mutation safety requirements remain in force.
pub fn rename_tracked<D: BlockDevice>(
    registry: &mut Registry<'_, '_>,
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    cache: &mut Cache<'_>,
    old: &[u8],
    new: &[u8],
    config: FileConfig,
    seed: &mut u32,
    allocator: impl BlockAllocator<D>,
) -> Result<TrackedMutation<Directory>> {
    let source = tracked_lookup(ns, io, cache, old, config, *seed)?;
    if source.entry_type.is_none() {
        return Err(Error::NotFound);
    }
    let destination = tracked_lookup(ns, io, cache, new, config, *seed)?;
    let change = MetadataChange::Rename {
        source: Identity {
            pair: source.directory.pair,
            id: source.id,
        },
        destination: Identity {
            pair: destination.directory.pair,
            id: destination.id,
        },
        replace: destination.entry_type.is_some(),
    };
    let value = registry.metadata_transaction(&[change], |_| {
        rename(ns, io, pcache, cache, old, new, config, seed, allocator)
    })?;
    Ok(TrackedMutation { value, change })
}
