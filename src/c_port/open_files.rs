// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause

//! Caller-buffered bookkeeping for open files, not a writable mount.
//!
//! A registry is scoped to one mount. Its owner must serialize operations,
//! keep every file and allocation registered, and invalidate allocator windows
//! when [`Registry::revision`] changes. A snapshot is only valid until the
//! next mutation. These records do not establish that the filesystem is
//! recovered, that identities are current, or that concurrent writes are safe.

use super::{Cache, allocator::InFlightChain};
use crate::types::{Error, Result};
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
use alloc::vec::Vec;

/// An opaque, generation-checked identifier, scoped to one registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId {
    incarnation: u64,
    sequence: u64,
}

/// Location of an open file in its current metadata pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    pub pair: [u32; 2],
    pub id: u16,
}

/// Ordered identity effects of a metadata transaction. Pairs are unordered.
/// IDs are those in effect immediately before each change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataChange {
    Insert {
        pair: [u32; 2],
        id: u16,
    },
    Remove {
        pair: [u32; 2],
        id: u16,
    },
    Split {
        pair: [u32; 2],
        tail: [u32; 2],
        at: u16,
    },
    Relocate {
        from: [u32; 2],
        to: [u32; 2],
    },
    /// Atomic rename, with destination ID before the mutation.
    Rename {
        source: Identity,
        destination: Identity,
        replace: bool,
    },
}

fn same_pair(a: [u32; 2], b: [u32; 2]) -> bool {
    a == b || a == [b[1], b[0]]
}

fn overlaps(a: [u32; 2], b: [u32; 2]) -> bool {
    a.iter().any(|block| b.contains(block))
}

fn valid_pair(pair: [u32; 2], block_count: u32) -> bool {
    pair[0] < block_count && pair[1] < block_count && pair[0] != pair[1]
}

fn validate_metadata_changes(changes: &[MetadataChange], block_count: u32) -> Result<()> {
    for &change in changes {
        let valid = match change {
            MetadataChange::Insert { pair, id } | MetadataChange::Remove { pair, id } => {
                valid_pair(pair, block_count) && id < 0x3ff
            }
            MetadataChange::Split { pair, tail, at } => {
                valid_pair(pair, block_count)
                    && valid_pair(tail, block_count)
                    && !overlaps(pair, tail)
                    && (at > 0 || same_pair(pair, [0, 1]))
                    && at < 0x3ff
            }
            MetadataChange::Relocate { from, to } => {
                valid_pair(from, block_count)
                    && valid_pair(to, block_count)
                    && overlaps(from, to)
                    && !same_pair(from, to)
            }
            MetadataChange::Rename {
                source,
                destination,
                ..
            } => {
                valid_pair(source.pair, block_count)
                    && source.id < 0x3ff
                    && valid_pair(destination.pair, block_count)
                    && destination.id < 0x3ff
                    && (!overlaps(source.pair, destination.pair)
                        || same_pair(source.pair, destination.pair))
            }
        };
        if !valid {
            return Err(Error::Invalid);
        }
    }
    Ok(())
}

fn apply_metadata_changes(
    mut identity: Option<Identity>,
    changes: &[MetadataChange],
) -> Result<Option<Identity>> {
    for &change in changes {
        let Some(mut current) = identity else { break };
        if let MetadataChange::Rename {
            source,
            destination,
            replace,
        } = change
        {
            let is_source_pair = same_pair(current.pair, source.pair);
            let is_destination_pair = same_pair(current.pair, destination.pair);
            if (overlaps(current.pair, source.pair) && !is_source_pair)
                || (overlaps(current.pair, destination.pair) && !is_destination_pair)
            {
                return Err(Error::Unsupported);
            }
            let same = same_pair(source.pair, destination.pair);
            if same && source.id == destination.id && replace {
                continue;
            }
            let final_id = destination.id - u16::from(same && source.id < destination.id);
            if is_source_pair && current.id == source.id {
                identity = Some(Identity {
                    pair: destination.pair,
                    id: final_id,
                });
                continue;
            }
            if replace && is_destination_pair && current.id == destination.id {
                identity = None;
                continue;
            }
            if is_source_pair && current.id > source.id {
                current.id -= 1;
            }
            if replace
                && is_destination_pair
                && current.id > destination.id - u16::from(same && source.id < destination.id)
            {
                current.id -= 1;
            }
            if is_destination_pair && current.id >= final_id {
                current.id = current
                    .id
                    .checked_add(1)
                    .filter(|id| *id < 0x3ff)
                    .ok_or(Error::Invalid)?;
            }
            identity = Some(current);
            continue;
        }
        let (source, target) = match change {
            MetadataChange::Insert { pair, .. } | MetadataChange::Remove { pair, .. } => {
                (pair, None)
            }
            MetadataChange::Split { pair, tail, .. } => (pair, Some(tail)),
            MetadataChange::Relocate { from, to } => (from, Some(to)),
            MetadataChange::Rename { .. } => unreachable!(),
        };
        if overlaps(current.pair, source) && !same_pair(current.pair, source) {
            return Err(Error::Unsupported);
        }
        if !same_pair(current.pair, source) {
            if target.is_some_and(|pair| overlaps(current.pair, pair)) {
                return Err(Error::Unsupported);
            }
            continue;
        }
        match change {
            MetadataChange::Insert { id, .. } if current.id >= id => {
                current.id = current
                    .id
                    .checked_add(1)
                    .filter(|id| *id < 0x3ff)
                    .ok_or(Error::Invalid)?;
            }
            MetadataChange::Remove { id, .. } if current.id == id => {
                identity = None;
                continue;
            }
            MetadataChange::Remove { id, .. } if current.id > id => current.id -= 1,
            MetadataChange::Split { tail, at, .. } if current.id >= at => {
                current.pair = tail;
                current.id -= at;
            }
            MetadataChange::Relocate { to, .. } => current.pair = to,
            _ => {}
        }
        identity = Some(current);
    }
    Ok(identity)
}

/// A mutation result together with its automatically derived identity change.
#[derive(Debug)]
pub struct TrackedMutation<T> {
    pub value: T,
    pub change: MetadataChange,
}

/// One or two ordered identity changes produced by a metadata mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutomaticChanges {
    One([MetadataChange; 1]),
    Two([MetadataChange; 2]),
}

impl AsRef<[MetadataChange]> for AutomaticChanges {
    fn as_ref(&self) -> &[MetadataChange] {
        match self {
            Self::One(changes) => changes,
            Self::Two(changes) => changes,
        }
    }
}

/// A mutation result and its ordered automatically derived identity changes.
#[derive(Debug)]
pub struct TrackedMutations<T> {
    pub value: T,
    pub changes: AutomaticChanges,
}

/// A non-inline CTZ chain. Empty or inline files have no chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chain {
    pub head: u32,
    pub size: u32,
}

/// Caller-owned slot; its contents are managed exclusively by the registry.
pub struct FileSlot<'cache> {
    file: Option<TrackedFile<'cache>>,
}

impl FileSlot<'_> {
    pub const fn empty() -> Self {
        Self { file: None }
    }
}

struct TrackedFile<'cache> {
    id: FileId,
    identity: Option<Identity>,
    dirty: Option<Chain>,
    writing: Option<Chain>,
    inline_unpublished: bool,
    cache: Cache<'cache>,
}

/// Opaque identifier for a mounted directory cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectoryId(FileId);

/// Caller-owned storage for one tracked directory cursor.
pub struct DirectorySlot<'cursor> {
    cursor: Option<(DirectoryId, DirectoryStorage<'cursor>)>,
}

enum DirectoryStorage<'cursor> {
    Owned(super::namespace::DirCursor),
    Borrowed(&'cursor mut super::namespace::DirCursor),
}

impl core::ops::Deref for DirectoryStorage<'_> {
    type Target = super::namespace::DirCursor;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Owned(cursor) => cursor,
            Self::Borrowed(cursor) => cursor,
        }
    }
}

impl core::ops::DerefMut for DirectoryStorage<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Owned(cursor) => cursor,
            Self::Borrowed(cursor) => cursor,
        }
    }
}

impl DirectorySlot<'_> {
    pub const fn empty() -> Self {
        Self { cursor: None }
    }
}

/// Caller-owned reservation slot.
pub struct ReservationSlot {
    reservation: Option<(FileId, u32)>,
}

impl ReservationSlot {
    pub const fn empty() -> Self {
        Self { reservation: None }
    }
}

/// A snapshot for the existing allocator traversal interfaces.
pub struct Snapshot<'scratch, 'files> {
    pub revision: u64,
    pub chains: &'scratch [InFlightChain<'files>],
    pub reserved: &'scratch [u32],
}

/// Tracks file cache overlays, both C dirty/writing chains, and reservations.
///
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
#[derive(Clone, Copy)]
pub(super) enum AppendProgress {
    Data(u32),
    BeforeData,
}

/// The storage and cache buffers must remain owned by this mount. On uncertain
/// writes call [`Self::poison`]; create a new registry only after remount and
/// recovery, never by resetting this one. The owner must use a distinct,
/// nonzero incarnation for every registry, including after remount.
pub struct Registry<'slots, 'cache> {
    files: &'slots mut [FileSlot<'cache>],
    reservations: &'slots mut [ReservationSlot],
    directories: &'slots mut [DirectorySlot<'slots>],
    block_count: u32,
    revision: u64,
    incarnation: u64,
    next_id: u64,
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    append_progress: Option<AppendProgress>,
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    metadata_journal: Option<Vec<MetadataChange>>,
    poisoned: bool,
    metadata_active: bool,
}

impl<'slots, 'cache> Registry<'slots, 'cache> {
    /// `incarnation` must never be reused by this filesystem's mount owner.
    pub fn new(
        files: &'slots mut [FileSlot<'cache>],
        reservations: &'slots mut [ReservationSlot],
        block_count: u32,
        incarnation: u64,
    ) -> Result<Self> {
        if block_count == 0
            || incarnation == 0
            || files.iter().any(|slot| slot.file.is_some())
            || reservations.iter().any(|slot| slot.reservation.is_some())
        {
            return Err(Error::InvalidConfig);
        }
        Ok(Self {
            files,
            reservations,
            directories: &mut [],
            block_count,
            revision: 0,
            incarnation,
            next_id: 1,
            #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
            append_progress: None,
            #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
            metadata_journal: None,
            poisoned: false,
            metadata_active: false,
        })
    }

    /// Attach caller-owned slots before opening tracked directory cursors.
    pub fn attach_directory_slots(
        &mut self,
        slots: &'slots mut [DirectorySlot<'slots>],
    ) -> Result<()> {
        self.check()?;
        if self.metadata_active
            || !self.directories.is_empty()
            || slots.iter().any(|slot| slot.cursor.is_some())
        {
            return Err(Error::Invalid);
        }
        self.directories = slots;
        Ok(())
    }

    pub(crate) fn register_directory(
        &mut self,
        cursor: super::namespace::DirCursor,
    ) -> Result<DirectoryId> {
        self.register_directory_storage(DirectoryStorage::Owned(cursor))
    }

    pub(crate) fn register_borrowed_directory(
        &mut self,
        cursor: &'slots mut super::namespace::DirCursor,
    ) -> Result<DirectoryId> {
        self.register_directory_storage(DirectoryStorage::Borrowed(cursor))
    }

    fn register_directory_storage(
        &mut self,
        cursor: DirectoryStorage<'slots>,
    ) -> Result<DirectoryId> {
        self.check()?;
        if self.metadata_active {
            return Err(Error::Unsupported);
        }
        let index = self
            .directories
            .iter()
            .position(|slot| slot.cursor.is_none())
            .ok_or(Error::NoMemory)?;
        let next = self.next_id.checked_add(1).ok_or(Error::Unsupported)?;
        self.bump()?;
        let id = DirectoryId(FileId {
            incarnation: self.incarnation,
            sequence: self.next_id,
        });
        self.next_id = next;
        self.directories[index].cursor = Some((id, cursor));
        Ok(id)
    }

    pub(crate) fn directory_mut(
        &mut self,
        id: DirectoryId,
    ) -> Result<&mut super::namespace::DirCursor> {
        self.check()?;
        self.directories
            .iter_mut()
            .filter_map(|slot| slot.cursor.as_mut())
            .find(|(key, _)| *key == id)
            .map(|(_, cursor)| &mut **cursor)
            .ok_or(Error::BadFile)
    }

    pub(crate) fn unregister_directory(&mut self, id: DirectoryId) -> Result<()> {
        self.check()?;
        if self.metadata_active {
            return Err(Error::Unsupported);
        }
        let index = self
            .directories
            .iter()
            .position(|slot| slot.cursor.as_ref().is_some_and(|(key, _)| *key == id))
            .ok_or(Error::BadFile)?;
        self.bump()?;
        self.directories[index].cursor = None;
        Ok(())
    }

    pub(crate) fn directory_pairs(&self) -> impl Iterator<Item = [u32; 2]> + '_ {
        self.directories
            .iter()
            .filter_map(|slot| slot.cursor.as_ref())
            .flat_map(|(_, cursor)| cursor.pinned_pairs())
    }

    pub(crate) fn has_open_directories(&self) -> bool {
        self.directories.iter().any(|slot| slot.cursor.is_some())
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn set_append_progress(&mut self, progress: Option<AppendProgress>) {
        self.append_progress = progress;
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn take_append_progress(&mut self) -> Option<AppendProgress> {
        self.append_progress.take()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn block_count(&self) -> u32 {
        self.block_count
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// An uncertain device write, sync, metadata commit, or failed fixup
    /// requires recovery. Existing records remain retained but unusable.
    pub fn poison(&mut self) {
        if !self.poisoned {
            if let Some(revision) = self.revision.checked_add(1) {
                self.revision = revision;
            }
        }
        self.poisoned = true;
    }

    fn check(&self) -> Result<()> {
        if self.poisoned {
            Err(Error::Unsupported)
        } else {
            Ok(())
        }
    }

    fn bump(&mut self) -> Result<()> {
        self.check()?;
        match self.revision.checked_add(1) {
            Some(revision) => {
                self.revision = revision;
                Ok(())
            }
            None => {
                self.poison();
                Err(Error::Unsupported)
            }
        }
    }

    fn index(&self, id: FileId) -> Result<usize> {
        self.files
            .iter()
            .position(|slot| slot.file.as_ref().is_some_and(|file| file.id == id))
            .ok_or(Error::BadFile)
    }

    /// Validate ownership without making a poisoned registry usable again.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn contains_file(&self, id: FileId) -> bool {
        self.index(id).is_ok()
    }

    // Only identity-preserving mounted recovery paths may call this, after
    // verifying the remount and all retained identities.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn resume_unchanged_identities(&mut self, id: FileId) -> Result<()> {
        if !self.poisoned || self.metadata_active {
            return Err(Error::Unsupported);
        }
        let index = self.index(id)?;
        let revision = self.revision.checked_add(1).ok_or(Error::Unsupported)?;
        self.files[index].file.as_mut().unwrap().cache.zero();
        self.revision = revision;
        self.poisoned = false;
        Ok(())
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn recovery_identities(&self) -> impl Iterator<Item = Identity> + '_ {
        self.files
            .iter()
            .filter_map(|slot| slot.file.as_ref().and_then(|file| file.identity))
    }

    fn valid_identity(&self, identity: Identity) -> bool {
        identity.pair[0] < self.block_count
            && identity.pair[1] < self.block_count
            && identity.pair[0] != identity.pair[1]
            && identity.id < 0x3ff
    }

    fn valid_chain(&self, chain: Chain) -> bool {
        chain.head < self.block_count && chain.size != 0
    }

    pub fn register(&mut self, identity: Identity, cache: Cache<'cache>) -> Result<FileId> {
        self.check()?;
        if self.metadata_active {
            return Err(Error::Unsupported);
        }
        if !self.valid_identity(identity) {
            return Err(Error::Invalid);
        }
        let index = self
            .files
            .iter()
            .position(|slot| slot.file.is_none())
            .ok_or(Error::NoMemory)?;
        let next = match self.next_id.checked_add(1) {
            Some(next) => next,
            None => {
                self.poison();
                return Err(Error::Unsupported);
            }
        };
        self.bump()?;
        let id = FileId {
            incarnation: self.incarnation,
            sequence: self.next_id,
        };
        self.next_id = next;
        self.files[index].file = Some(TrackedFile {
            id,
            identity: Some(identity),
            dirty: None,
            writing: None,
            inline_unpublished: false,
            cache,
        });
        Ok(id)
    }

    pub fn identity(&self, id: FileId) -> Result<Option<Identity>> {
        self.check()?;
        Ok(self.files[self.index(id)?].file.as_ref().unwrap().identity)
    }

    /// Enumerate open-file identities so metadata code can calculate fixups.
    pub fn identities(&self) -> Result<impl Iterator<Item = (FileId, Option<Identity>)> + '_> {
        self.check()?;
        Ok(self
            .files
            .iter()
            .filter_map(|slot| slot.file.as_ref().map(|file| (file.id, file.identity))))
    }

    /// Atomically apply caller-computed metadata fixups. `None` detaches a
    /// removed file; its chains and reservations remain tracked. The metadata
    /// layer must compute all affected IDs, including splits and relocations.
    /// A failed or incomplete fixup after a commit requires poisoning.
    pub fn fixup(&mut self, updates: &[(FileId, Option<Identity>)]) -> Result<()> {
        self.check()?;
        if self.metadata_active || self.has_open_directories() {
            return Err(Error::Unsupported);
        }
        for (i, (id, identity)) in updates.iter().enumerate() {
            self.index(*id)?;
            if identity.is_some_and(|identity| !self.valid_identity(identity))
                || updates[..i].iter().any(|(other, _)| other == id)
            {
                return Err(Error::Invalid);
            }
        }
        if !updates.is_empty() {
            self.bump()?;
            for (id, identity) in updates {
                let index = self.index(*id)?;
                self.files[index].file.as_mut().unwrap().identity = *identity;
            }
        }
        Ok(())
    }

    // Guard a second operation after an earlier commit has changed topology.
    pub(super) fn after_metadata_commit<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        struct Guard<'a, 'slots, 'cache> {
            registry: &'a mut Registry<'slots, 'cache>,
            complete: bool,
        }
        impl Drop for Guard<'_, '_, '_> {
            fn drop(&mut self) {
                if !self.complete {
                    self.registry.poison();
                }
            }
        }
        self.check()?;
        let mut guard = Guard {
            registry: self,
            complete: false,
        };
        let value = operation(guard.registry)?;
        guard.complete = true;
        Ok(value)
    }

    /// Execute a metadata transaction and atomically apply its identity effects.
    ///
    /// `changes` must describe every splice, split and relocation in commit
    /// order, including all changes hidden inside the callback. The callback
    /// may reserve allocations but must not register, detach, or directly
    /// change file identities. This method does not derive events from
    /// mutations. Existing mutation safety requirements remain in force.
    /// Open files must re-resolve metadata through their registry identities,
    /// and either be independently buffered or have flushed CTZ snapshots
    /// whose source chains and all unpublished blocks are registered. No
    /// unregistered handles, directory cursors or external writers may exist.
    ///
    /// Invalid plans fail before the callback. Once the callback starts, any
    /// error, panic, or failed fixup poisons the registry; discard it after
    /// remount and recovery. No scratch allocation is required. A successful
    /// transaction invalidates registry snapshots even if no identity changed.
    pub fn metadata_transaction<T>(
        &mut self,
        changes: &[MetadataChange],
        commit: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        self.check()?;
        if self.metadata_active {
            return Err(Error::Unsupported);
        }
        validate_metadata_changes(changes, self.block_count)?;
        for file in self.files.iter().filter_map(|slot| slot.file.as_ref()) {
            apply_metadata_changes(file.identity, changes)?;
        }
        for (_, cursor) in self
            .directories
            .iter()
            .filter_map(|slot| slot.cursor.as_ref())
        {
            let mut cursor = **cursor;
            cursor.apply_metadata_changes(changes)?;
        }
        self.metadata_reported_transaction(|registry| {
            commit(registry).map(|result| (result, changes))
        })
        .map(|(result, _)| result)
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn begin_metadata_journal(&mut self) -> Result<()> {
        self.check()?;
        if self.metadata_active || self.metadata_journal.is_some() {
            return Err(Error::Unsupported);
        }
        self.metadata_journal = Some(Vec::new());
        Ok(())
    }

    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn finish_metadata_journal(&mut self) -> Vec<MetadataChange> {
        self.metadata_journal.take().unwrap_or_default()
    }

    // The changes may only become known after allocation. If reporting or
    // preflight fails after the callback, the guard poisons the registry.
    pub(crate) fn metadata_reported_transaction<T, S: AsRef<[MetadataChange]>>(
        &mut self,
        commit: impl FnOnce(&mut Self) -> Result<(T, S)>,
    ) -> Result<(T, S)> {
        self.check()?;
        if self.metadata_active {
            return Err(Error::Unsupported);
        }
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if let Some(journal) = &mut self.metadata_journal {
            journal.try_reserve(2).map_err(|_| Error::NoMemory)?;
        }
        struct Guard<'a, 'slots, 'cache> {
            registry: &'a mut Registry<'slots, 'cache>,
            completed: bool,
        }
        impl Drop for Guard<'_, '_, '_> {
            fn drop(&mut self) {
                self.registry.metadata_active = false;
                if !self.completed {
                    self.registry.poison();
                }
            }
        }
        self.metadata_active = true;
        let mut guard = Guard {
            registry: self,
            completed: false,
        };
        let (result, changes) = commit(guard.registry)?;
        let changes_slice = changes.as_ref();
        validate_metadata_changes(changes_slice, guard.registry.block_count)?;
        guard.registry.check()?;
        for file in guard
            .registry
            .files
            .iter()
            .filter_map(|slot| slot.file.as_ref())
        {
            apply_metadata_changes(file.identity, changes_slice)?;
        }
        for (_, cursor) in guard
            .registry
            .directories
            .iter()
            .filter_map(|slot| slot.cursor.as_ref())
        {
            let mut cursor = **cursor;
            cursor.apply_metadata_changes(changes_slice)?;
        }
        guard.registry.bump()?;
        for (_, cursor) in guard
            .registry
            .directories
            .iter_mut()
            .filter_map(|slot| slot.cursor.as_mut())
        {
            cursor.apply_metadata_changes(changes_slice)?;
        }
        for slot in guard.registry.files.iter_mut() {
            if let Some(file) = &mut slot.file {
                file.identity = apply_metadata_changes(file.identity, changes_slice)?;
            }
        }
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        if let Some(journal) = &mut guard.registry.metadata_journal {
            journal
                .try_reserve(changes_slice.len())
                .map_err(|_| Error::NoMemory)?;
            journal.extend_from_slice(changes_slice);
        }
        guard.completed = true;
        Ok((result, changes))
    }

    /// Update the dirty and writing CTZ roots. The caller must retain every
    /// unpublished live block in these chains or reservations throughout the
    /// transition. Clearing unpublished chains before verified publication is
    /// not permitted. This method does not validate CTZ reachability.
    pub fn set_chains(
        &mut self,
        id: FileId,
        dirty: Option<Chain>,
        writing: Option<Chain>,
    ) -> Result<()> {
        self.check()?;
        let index = self.index(id)?;
        if dirty.is_some_and(|chain| !self.valid_chain(chain))
            || writing.is_some_and(|chain| !self.valid_chain(chain))
        {
            return Err(Error::Invalid);
        }
        let file = self.files[index].file.as_ref().unwrap();
        if (file.dirty.is_some() && dirty.is_none() && file.dirty != writing)
            || (file.writing.is_some() && writing.is_none() && file.writing != dirty)
        {
            return Err(Error::Unsupported);
        }
        self.bump()?;
        let file = self.files[index].file.as_mut().unwrap();
        file.dirty = dirty;
        file.writing = writing;
        Ok(())
    }

    /// Retain an inline file with unpublished data until verified publication.
    /// Inline data does not contribute a CTZ chain to allocator snapshots.
    pub fn mark_inline_unpublished(&mut self, id: FileId) -> Result<()> {
        self.check()?;
        let index = self.index(id)?;
        self.bump()?;
        self.files[index].file.as_mut().unwrap().inline_unpublished = true;
        Ok(())
    }

    /// The file's cache, readable even after the registry is poisoned.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn cache(&self, id: FileId) -> Result<&Cache<'cache>> {
        let index = self.index(id)?;
        Ok(&self.files[index].file.as_ref().unwrap().cache)
    }

    /// Drop buffered bytes that the caller has saved or abandoned.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn discard_cache(&mut self, id: FileId) -> Result<()> {
        let index = self.index(id)?;
        self.files[index].file.as_mut().unwrap().cache.zero();
        Ok(())
    }

    /// Mutable cache access invalidates allocator snapshots even if unchanged.
    /// Drop this borrow before taking a snapshot or allocating.
    pub fn cache_mut(&mut self, id: FileId) -> Result<&mut Cache<'cache>> {
        self.check()?;
        let index = self.index(id)?;
        self.bump()?;
        Ok(&mut self.files[index].file.as_mut().unwrap().cache)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        block_device::MemoryBlockDevice,
        c_port::{
            BlockIo, Geometry,
            allocator::{BlockAllocator, FilesystemTraversal, Lookahead, LookaheadAllocator},
            commit::Commit,
            ctz, metadata,
        },
        format::LFS_NULL,
        types::Config,
    };
    use alloc::vec::Vec;

    fn identity(id: u16) -> Identity {
        Identity { pair: [0, 1], id }
    }

    fn empty_chain<'a>() -> InFlightChain<'a> {
        InFlightChain {
            head: LFS_NULL,
            size: 0,
            pcache: None,
        }
    }

    #[test]
    fn metadata_transaction_applies_ordered_identity_changes() {
        let mut files = [const { FileSlot::empty() }; 6];
        let mut reservations = [ReservationSlot::empty()];
        let mut buffers = [[0; 16]; 6];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 1).unwrap();
        let [a, b, duplicate, removed, shifted, outside] = buffers
            .each_mut()
            .map(|buffer| registry.register(identity(0), Cache::new(buffer)).unwrap());
        registry
            .fixup(&[
                (
                    a,
                    Some(Identity {
                        pair: [1, 0],
                        id: 0,
                    }),
                ),
                (b, Some(identity(1))),
                (duplicate, Some(identity(1))),
                (removed, Some(identity(2))),
                (shifted, Some(identity(3))),
                (
                    outside,
                    Some(Identity {
                        pair: [8, 9],
                        id: 4,
                    }),
                ),
            ])
            .unwrap();
        let previous = registry.revision();
        let changes = [
            MetadataChange::Insert {
                pair: [0, 1],
                id: 1,
            },
            MetadataChange::Split {
                pair: [1, 0],
                tail: [2, 3],
                at: 2,
            },
            MetadataChange::Relocate {
                from: [3, 2],
                to: [4, 2],
            },
            MetadataChange::Remove {
                pair: [2, 4],
                id: 1,
            },
        ];
        let result = registry.metadata_transaction(&changes, |registry| {
            assert_eq!(registry.fixup(&[(a, None)]), Err(Error::Unsupported));
            assert!(matches!(registry.unregister(a), Err(Error::Unsupported)));
            assert_eq!(
                registry.metadata_transaction(&[], |_| Ok(())),
                Err(Error::Unsupported)
            );
            registry.reserve(a, 10)?;
            Ok(7)
        });
        assert_eq!(result, Ok(7));
        assert_eq!(registry.revision(), previous + 2); // reservation and transaction
        assert_eq!(
            registry.identity(a),
            Ok(Some(Identity {
                pair: [1, 0],
                id: 0
            }))
        );
        for id in [b, duplicate] {
            assert_eq!(
                registry.identity(id),
                Ok(Some(Identity {
                    pair: [4, 2],
                    id: 0
                }))
            );
        }
        assert_eq!(registry.identity(removed), Ok(None));
        assert_eq!(
            registry.identity(shifted),
            Ok(Some(Identity {
                pair: [4, 2],
                id: 1
            }))
        );
        assert_eq!(
            registry.identity(outside),
            Ok(Some(Identity {
                pair: [8, 9],
                id: 4
            }))
        );
        assert!(!registry.is_poisoned());
    }

    #[test]
    fn rename_identity_mapping_matches_sequence_for_every_small_position() {
        for same in [false, true] {
            for replace in [false, true] {
                for src in 0..4u16 {
                    for dest in 0..if replace { 4u16 } else { 5u16 } {
                        let source = Identity {
                            pair: [0, 1],
                            id: src,
                        };
                        let destination = Identity {
                            pair: if same { [1, 0] } else { [2, 3] },
                            id: dest,
                        };
                        let change = MetadataChange::Rename {
                            source,
                            destination,
                            replace,
                        };
                        let mut a: Vec<usize> = (0..4).collect();
                        let mut b: Vec<usize> = (100..104).collect();
                        if !(same && replace && src == dest) {
                            let item = a.remove(src as usize);
                            let final_id = dest as usize - usize::from(same && src < dest);
                            let target = if same { &mut a } else { &mut b };
                            if replace {
                                target.remove(final_id);
                            }
                            target.insert(final_id, item);
                        }
                        for (pair, base) in [([0, 1], 0), ([2, 3], 100)] {
                            if same && base == 100 {
                                continue;
                            }
                            for id in 0..4u16 {
                                let label = base + id as usize;
                                let expected = a
                                    .iter()
                                    .position(|&x| x == label)
                                    .map(|i| Identity {
                                        pair: [0, 1],
                                        id: i as u16,
                                    })
                                    .or_else(|| {
                                        b.iter().position(|&x| x == label).map(|i| Identity {
                                            pair: [2, 3],
                                            id: i as u16,
                                        })
                                    });
                                let actual =
                                    apply_metadata_changes(Some(Identity { pair, id }), &[change])
                                        .unwrap();
                                match (actual, expected) {
                                    (Some(actual), Some(expected)) => {
                                        assert!(
                                            same_pair(actual.pair, expected.pair),
                                            "{same} {replace} {src} {dest} {label}"
                                        );
                                        assert_eq!(
                                            actual.id, expected.id,
                                            "{same} {replace} {src} {dest} {label}"
                                        );
                                    }
                                    (None, None) => {}
                                    other => {
                                        panic!("{same} {replace} {src} {dest} {label}: {other:?}")
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn metadata_transaction_preflights_and_poisons_uncertain_commits() {
        let mut files = [FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty()];
        let mut buffer = [0; 16];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 1).unwrap();
        let id = registry
            .register(identity(0x3fe), Cache::new(&mut buffer))
            .unwrap();
        let mut invoked = false;
        let overflow = [MetadataChange::Insert {
            pair: [0, 1],
            id: 1,
        }];
        assert_eq!(
            registry.metadata_transaction(&overflow, |_| {
                invoked = true;
                Ok(())
            }),
            Err(Error::Invalid)
        );
        assert!(!invoked);
        assert!(!registry.is_poisoned());
        let overlap = [MetadataChange::Remove {
            pair: [1, 2],
            id: 0,
        }];
        assert_eq!(
            registry.metadata_transaction(&overlap, |_| {
                invoked = true;
                Ok(())
            }),
            Err(Error::Unsupported)
        );
        assert!(!invoked);
        assert_eq!(registry.identity(id), Ok(Some(identity(0x3fe))));
        let valid = [MetadataChange::Remove {
            pair: [0, 1],
            id: 0,
        }];
        assert_eq!(
            registry.metadata_transaction(&valid, |_| Err::<(), _>(Error::Io)),
            Err(Error::Io)
        );
        assert!(registry.is_poisoned());
        assert_eq!(registry.identity(id), Err(Error::Unsupported));
    }

    #[test]
    fn reported_transaction_poisoned_when_postcommit_preflight_fails() {
        for (change, error) in [
            (
                MetadataChange::Insert {
                    pair: [0, 1],
                    id: 0x3ff,
                },
                Error::Invalid,
            ),
            (
                MetadataChange::Remove {
                    pair: [1, 2],
                    id: 0,
                },
                Error::Unsupported,
            ),
        ] {
            let mut files = [FileSlot::empty()];
            let mut reservations = [ReservationSlot::empty()];
            let mut buffer = [0; 16];
            let mut registry = Registry::new(&mut files, &mut reservations, 16, 1).unwrap();
            let handle = registry
                .register(identity(1), Cache::new(&mut buffer))
                .unwrap();
            let mut committed = false;
            assert_eq!(
                registry.metadata_reported_transaction(|_| {
                    committed = true;
                    Ok(((), [change]))
                }),
                Err(error)
            );
            assert!(committed);
            assert!(registry.is_poisoned());
            assert_eq!(registry.identity(handle), Err(Error::Unsupported));
        }
    }

    #[cfg(feature = "std")]
    #[test]
    fn metadata_transaction_poisoned_on_unwind() {
        let mut files = [FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty()];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 1).unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: Result<()> = registry.metadata_transaction(&[], |_| panic!("interrupted"));
        }));
        assert!(outcome.is_err());
        assert!(registry.is_poisoned());
    }

    #[test]
    fn snapshot_traverses_both_chains_and_per_file_cache_overlays() {
        let mut files = [FileSlot::empty(), FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty(), ReservationSlot::empty()];
        let mut first = [0; 128];
        let mut second = [0; 128];
        let mut read = [0; 128];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 1).unwrap();
        let a = registry
            .register(identity(1), Cache::new(&mut first))
            .unwrap();
        let b = registry
            .register(identity(2), Cache::new(&mut second))
            .unwrap();
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let mut io = BlockIo::new(
            &mut device,
            Geometry {
                read_size: 16,
                prog_size: 16,
                cache_size: 128,
            },
        )
        .unwrap();
        let mut rcache = Cache::new(&mut read);
        io.prog(
            registry.cache_mut(a).unwrap(),
            &mut rcache,
            false,
            11,
            0,
            &12u32.to_le_bytes(),
        )
        .unwrap();
        io.prog(
            registry.cache_mut(b).unwrap(),
            &mut rcache,
            false,
            9,
            0,
            &8u32.to_le_bytes(),
        )
        .unwrap();
        registry
            .set_chains(
                a,
                Some(Chain { head: 7, size: 1 }),
                Some(Chain {
                    head: 11,
                    size: 600,
                }),
            )
            .unwrap();
        registry
            .set_chains(b, Some(Chain { head: 9, size: 600 }), None)
            .unwrap();
        registry.reserve(a, 13).unwrap();
        registry.reserve(b, 14).unwrap();
        let mut chains = [empty_chain(), empty_chain(), empty_chain()];
        let mut reserved = [0; 2];
        let snapshot = registry.snapshot(&mut chains, &mut reserved).unwrap();
        assert_eq!(snapshot.revision, registry.revision());
        assert_eq!(snapshot.reserved, &[13, 14]);
        let mut visited = Vec::new();
        for chain in snapshot.chains {
            ctz::traverse(
                &mut io,
                chain.pcache,
                &mut rcache,
                chain.head,
                chain.size,
                &mut |block| {
                    visited.push(block);
                    Ok(())
                },
            )
            .unwrap();
        }
        visited.sort_unstable();
        assert_eq!(visited, [7, 8, 9, 11, 12]);
    }

    #[test]
    fn snapshot_excludes_unpublished_blocks_from_allocator() {
        let mut files = [FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty()];
        let mut file_cache = [0; 128];
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 1).unwrap();
        let id = registry
            .register(identity(0), Cache::new(&mut file_cache))
            .unwrap();
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let geometry = Geometry {
            read_size: 16,
            prog_size: 16,
            cache_size: 128,
        };
        let mut io = BlockIo::new(&mut device, geometry).unwrap();
        let mut rcache = Cache::new(&mut read);
        let mut pcache = Cache::new(&mut program);
        let commit = Commit::new_block(&mut io, &mut pcache, &mut rcache, 0, 0, None).unwrap();
        commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        let directory = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        io.prog(
            registry.cache_mut(id).unwrap(),
            &mut rcache,
            false,
            11,
            0,
            &12u32.to_le_bytes(),
        )
        .unwrap();
        registry
            .set_chains(
                id,
                Some(Chain { head: 7, size: 1 }),
                Some(Chain {
                    head: 11,
                    size: 600,
                }),
            )
            .unwrap();
        registry.reserve(id, 13).unwrap();
        let mut chains = [empty_chain(), empty_chain()];
        let mut reserved = [0];
        let snapshot = registry.snapshot(&mut chains, &mut reserved).unwrap();
        let traversal = FilesystemTraversal {
            disk_version: 0x0002_0001,
            in_flight: snapshot.chains,
            reserved: snapshot.reserved,
        };
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut bitmap).unwrap();
        let mut allocator = LookaheadAllocator::new(&mut lookahead, traversal);
        let mut allocated = Vec::new();
        for _ in 0..10 {
            allocated.push(
                allocator
                    .allocate(&mut io, &mut rcache, &directory)
                    .unwrap(),
            );
        }
        allocated.sort_unstable();
        assert_eq!(allocated, [2, 3, 4, 5, 6, 8, 9, 10, 14, 15]);
        assert_eq!(
            allocator.allocate(&mut io, &mut rcache, &directory),
            Err(Error::NoSpace)
        );
    }

    #[test]
    fn snapshot_scratch_can_be_reused_after_reserving_allocations() {
        let mut files = [FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty(), ReservationSlot::empty()];
        let mut file_cache = [0; 128];
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 1).unwrap();
        let id = registry
            .register(identity(0), Cache::new(&mut file_cache))
            .unwrap();
        let mut device = MemoryBlockDevice::new_erased(Config {
            block_size: 512,
            block_count: 16,
        })
        .unwrap();
        let geometry = Geometry {
            read_size: 16,
            prog_size: 16,
            cache_size: 128,
        };
        let mut io = BlockIo::new(&mut device, geometry).unwrap();
        let mut rcache = Cache::new(&mut read);
        let mut pcache = Cache::new(&mut program);
        let commit = Commit::new_block(&mut io, &mut pcache, &mut rcache, 0, 0, None).unwrap();
        commit
            .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
            .unwrap();
        let directory = metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0).unwrap();
        io.prog(
            registry.cache_mut(id).unwrap(),
            &mut rcache,
            false,
            11,
            0,
            &12u32.to_le_bytes(),
        )
        .unwrap();
        registry
            .set_chains(
                id,
                None,
                Some(Chain {
                    head: 11,
                    size: 600,
                }),
            )
            .unwrap();
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(16, 0, &mut bitmap).unwrap();
        let mut reserved = [0; 2];
        for expected in [2, 3] {
            let block = registry
                .with_snapshot::<1, _>(&mut reserved, |snapshot| {
                    let traversal = FilesystemTraversal {
                        disk_version: 0x0002_0001,
                        in_flight: snapshot.chains,
                        reserved: snapshot.reserved,
                    };
                    LookaheadAllocator::new(&mut lookahead, traversal).allocate(
                        &mut io,
                        &mut rcache,
                        &directory,
                    )
                })
                .unwrap();
            assert_eq!(block, expected);
            registry.reserve(id, block).unwrap();
        }
    }

    #[test]
    fn scoped_snapshot_capacity_and_callback_errors_do_not_modify_registry() {
        let mut files = [FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty()];
        let mut cache = [0; 128];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 1).unwrap();
        let id = registry
            .register(identity(0), Cache::new(&mut cache))
            .unwrap();
        registry
            .set_chains(id, Some(Chain { head: 4, size: 1 }), None)
            .unwrap();
        registry.reserve(id, 5).unwrap();
        let revision = registry.revision();
        let mut called = false;
        let mut reserved = [77];
        assert_eq!(
            registry.with_snapshot::<0, _>(&mut reserved, |_| {
                called = true;
                Ok(())
            }),
            Err(Error::NoMemory)
        );
        assert!(!called);
        assert_eq!(reserved, [77]);
        assert_eq!(
            registry.with_snapshot::<1, _>(&mut [], |_| {
                called = true;
                Ok(())
            }),
            Err(Error::NoMemory)
        );
        assert!(!called);
        assert_eq!(
            registry.with_snapshot::<1, ()>(&mut reserved, |_| Err(Error::Io)),
            Err(Error::Io)
        );
        assert_eq!(registry.revision(), revision);
        assert!(!registry.is_poisoned());
        assert_eq!(registry.identity(id), Ok(Some(identity(0))));
        assert_eq!(
            registry.with_snapshot::<1, _>(&mut reserved, |snapshot| {
                assert_eq!(snapshot.chains[0].head, 4);
                assert_eq!(snapshot.reserved, &[5]);
                Ok(())
            }),
            Ok(())
        );
    }

    #[test]
    fn capacity_fixups_publication_and_stale_ids_fail_closed() {
        let mut files = [FileSlot::empty(), FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty()];
        let mut first = [0; 128];
        let mut second = [0; 128];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 42).unwrap();
        let a = registry
            .register(identity(1), Cache::new(&mut first))
            .unwrap();
        let b = registry
            .register(identity(2), Cache::new(&mut second))
            .unwrap();
        registry.mark_inline_unpublished(b).unwrap();
        assert!(matches!(registry.unregister(b), Err(Error::Unsupported)));
        registry
            .set_chains(
                a,
                Some(Chain { head: 4, size: 1 }),
                Some(Chain { head: 5, size: 1 }),
            )
            .unwrap();
        registry.reserve(a, 6).unwrap();
        assert_eq!(registry.available_reservations(), Ok(0));
        assert!(matches!(registry.unregister(a), Err(Error::Unsupported)));
        assert_eq!(registry.set_chains(a, None, None), Err(Error::Unsupported));
        let mut chains = [empty_chain()];
        let mut reserved = [99];
        assert!(matches!(
            registry.snapshot(&mut chains, &mut reserved),
            Err(Error::NoMemory)
        ));
        assert_eq!(chains[0].head, LFS_NULL);
        assert_eq!(reserved, [99]);
        let revision = registry.revision();
        assert_eq!(
            registry.fixup(&[(a, None), (b, Some(identity(0x3ff)))]),
            Err(Error::Invalid)
        );
        assert_eq!(registry.identity(a), Ok(Some(identity(1))));
        assert_eq!(registry.revision(), revision);
        registry
            .fixup(&[
                (a, None),
                (
                    b,
                    Some(Identity {
                        pair: [3, 2],
                        id: 8,
                    }),
                ),
            ])
            .unwrap();
        assert_eq!(registry.identity(a), Ok(None));
        registry.published(a).unwrap();
        let _cache = registry.unregister(a).unwrap();
        assert_eq!(registry.identity(a), Err(Error::BadFile));
        assert_eq!(
            registry.identity(b),
            Ok(Some(Identity {
                pair: [3, 2],
                id: 8
            }))
        );
        registry.published(b).unwrap();
        assert!(registry.unregister(b).is_ok());
    }

    #[test]
    fn poison_and_revision_exhaustion_require_remount() {
        let mut files = [FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty()];
        let mut cache = [0; 128];
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 1).unwrap();
        let id = registry
            .register(identity(0), Cache::new(&mut cache))
            .unwrap();
        registry.reserve(id, 4).unwrap();
        assert_eq!(registry.reserve(id, 5), Err(Error::NoMemory));
        assert!(registry.is_poisoned());
        assert_eq!(registry.published(id), Err(Error::Unsupported));
        let mut chains = [];
        let mut reserved = [0];
        assert!(matches!(
            registry.snapshot(&mut chains, &mut reserved),
            Err(Error::Unsupported)
        ));
        registry.release_after_remount();
        let mut registry = Registry::new(&mut files, &mut reservations, 16, 2).unwrap();
        let mut other = [0; 128];
        let next = registry
            .register(identity(0), Cache::new(&mut other))
            .unwrap();
        assert_ne!(id, next);
        assert_eq!(registry.identity(id), Err(Error::BadFile));
        registry.revision = u64::MAX;
        assert!(matches!(registry.cache_mut(next), Err(Error::Unsupported)));
        assert!(registry.is_poisoned());
    }
}

impl<'slots, 'cache> Registry<'slots, 'cache> {
    /// Available slots, to check before allocating a block.
    pub fn available_reservations(&self) -> Result<usize> {
        self.check()?;
        Ok(self
            .reservations
            .iter()
            .filter(|slot| slot.reservation.is_none())
            .count())
    }

    /// Check that a block is reserved by this open file.
    pub fn is_reserved(&self, id: FileId, block: u32) -> Result<bool> {
        self.check()?;
        self.index(id)?;
        Ok(self.reservations.iter().any(|slot| {
            slot.reservation
                .is_some_and(|(owner, reserved)| owner == id && reserved == block)
        }))
    }

    /// Record a fresh allocation before it can become visible to any rescan.
    /// A failed reservation poisons the registry because the block may already
    /// have been allocated and cannot safely be forgotten.
    pub fn reserve(&mut self, id: FileId, block: u32) -> Result<()> {
        self.check()?;
        let validation = (|| {
            self.index(id)?;
            if block >= self.block_count {
                return Err(Error::Invalid);
            }
            if self
                .reservations
                .iter()
                .any(|slot| slot.reservation.is_some_and(|(_, b)| b == block))
            {
                return Err(Error::AlreadyExists);
            }
            self.reservations
                .iter()
                .position(|slot| slot.reservation.is_none())
                .ok_or(Error::NoMemory)
        })();
        let index = match validation {
            Ok(index) => index,
            Err(error) => {
                self.poison();
                return Err(error);
            }
        };
        self.bump()?;
        self.reservations[index].reservation = Some((id, block));
        Ok(())
    }

    /// Drop reservations for unpublished blocks that `keep` rejects. The caller
    /// must know that no retained chain or metadata still needs them.
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    pub(super) fn release_reservations(
        &mut self,
        id: FileId,
        mut keep: impl FnMut(u32) -> bool,
    ) -> Result<()> {
        self.check()?;
        self.index(id)?;
        self.bump()?;
        for slot in self.reservations.iter_mut() {
            if slot
                .reservation
                .is_some_and(|(owner, block)| owner == id && !keep(block))
            {
                slot.reservation = None;
            }
        }
        Ok(())
    }

    /// Only call after successful sync and verified metadata publication.
    /// Clears both chain records and all reservations for this file together.
    /// On any uncertain outcome poison instead and retain every reservation.
    pub fn published(&mut self, id: FileId) -> Result<()> {
        self.check()?;
        let index = self.index(id)?;
        self.bump()?;
        let file = self.files[index].file.as_mut().unwrap();
        file.dirty = None;
        file.writing = None;
        file.inline_unpublished = false;
        for slot in self.reservations.iter_mut() {
            if slot.reservation.is_some_and(|(owner, _)| owner == id) {
                slot.reservation = None;
            }
        }
        Ok(())
    }

    /// Close only after publication and release of all reservations.
    pub fn unregister(&mut self, id: FileId) -> Result<Cache<'cache>> {
        self.check()?;
        if self.metadata_active {
            return Err(Error::Unsupported);
        }
        let index = self.index(id)?;
        let file = self.files[index].file.as_ref().unwrap();
        if file.inline_unpublished
            || file.dirty.is_some()
            || file.writing.is_some()
            || self
                .reservations
                .iter()
                .any(|slot| slot.reservation.is_some_and(|(owner, _)| owner == id))
        {
            return Err(Error::Unsupported);
        }
        self.bump()?;
        Ok(self.files[index].file.take().unwrap().cache)
    }

    pub(crate) fn traversal_chains(&self) -> Result<impl Iterator<Item = InFlightChain<'_>> + '_> {
        self.check()?;
        Ok(self
            .files
            .iter()
            .filter_map(|slot| slot.file.as_ref())
            .flat_map(|file| {
                [file.dirty, file.writing]
                    .into_iter()
                    .flatten()
                    .map(move |chain| InFlightChain {
                        head: chain.head,
                        size: chain.size,
                        pcache: Some(&file.cache),
                    })
            }))
    }

    pub(crate) fn copy_reservations<'a>(&self, output: &'a mut [u32]) -> Result<&'a [u32]> {
        self.check()?;
        let count = self
            .reservations
            .iter()
            .filter(|slot| slot.reservation.is_some())
            .count();
        if output.len() < count {
            return Err(Error::NoMemory);
        }
        for (out, (_, block)) in output
            .iter_mut()
            .zip(self.reservations.iter().filter_map(|slot| slot.reservation))
        {
            *out = block;
        }
        Ok(&output[..count])
    }

    pub(crate) fn has_reservation(&self, block: u32) -> Result<bool> {
        self.check()?;
        Ok(self.reservations.iter().any(|slot| {
            slot.reservation
                .is_some_and(|(_, reserved)| reserved == block)
        }))
    }

    /// Fill scratch arrays atomically, retaining both chains and each cache
    /// overlay. Too-small arrays fail without modifying either output.
    pub fn snapshot<'files, 'scratch>(
        &'files self,
        chains: &'scratch mut [InFlightChain<'files>],
        reserved: &'scratch mut [u32],
    ) -> Result<Snapshot<'scratch, 'files>>
    where
        'files: 'scratch,
    {
        self.check()?;
        let chain_count: usize = self
            .files
            .iter()
            .filter_map(|s| s.file.as_ref())
            .map(|f| usize::from(f.dirty.is_some()) + usize::from(f.writing.is_some()))
            .sum();
        let reserved_count = self
            .reservations
            .iter()
            .filter(|s| s.reservation.is_some())
            .count();
        if chains.len() < chain_count || reserved.len() < reserved_count {
            return Err(Error::NoMemory);
        }
        let mut i = 0;
        for file in self.files.iter().filter_map(|s| s.file.as_ref()) {
            for chain in [file.dirty, file.writing].into_iter().flatten() {
                chains[i] = InFlightChain {
                    head: chain.head,
                    size: chain.size,
                    pcache: Some(&file.cache),
                };
                i += 1;
            }
        }
        let mut i = 0;
        for (_, block) in self.reservations.iter().filter_map(|s| s.reservation) {
            reserved[i] = block;
            i += 1;
        }
        Ok(Snapshot {
            revision: self.revision,
            chains: &chains[..chain_count],
            reserved: &reserved[..reserved_count],
        })
    }

    /// Borrow a snapshot only for a callback, allowing the registry and
    /// reservation scratch to be reused immediately afterward. `N` is the
    /// maximum number of dirty plus writing chains, allocated on the stack.
    /// Callback errors leave the registry unchanged; the caller must poison it
    /// if the callback made allocation or device state uncertain.
    pub fn with_snapshot<const N: usize, R>(
        &self,
        reserved: &mut [u32],
        callback: impl for<'a> FnOnce(Snapshot<'a, 'a>) -> Result<R>,
    ) -> Result<R> {
        let mut chains = [const {
            InFlightChain {
                head: 0,
                size: 0,
                pcache: None,
            }
        }; N];
        let snapshot = self.snapshot(&mut chains, reserved)?;
        callback(snapshot)
    }

    /// Discard mount-local records only after the device has been remounted
    /// and recovered. The next registry must use a never-reused incarnation.
    pub fn release_after_remount(self) {
        for slot in self.files.iter_mut() {
            slot.file = None;
        }
        for slot in self.reservations.iter_mut() {
            slot.reservation = None;
        }
    }
}
