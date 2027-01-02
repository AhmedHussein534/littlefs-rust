# C v2.9 / disk v2.1 parity inventory

This is a scope and evidence inventory, **not a parity certification**. The
reference examined is the unpatched `littlefs/` in `littlefs2-sys` 0.4.1:
`lfs.h` defines `LFS_VERSION = 0x00020009` and
`LFS_DISK_VERSION = 0x00020001`. References below are functions in that
directory's `lfs.c` and `lfs.h`. The separate `littlefs-patched/` is not the
oracle. The v2.9.3 reference is also vendored under `tests/c_oracle/littlefs`.

Status means **partial** (a related primitive exists, not full C behavior),
**missing** (no corresponding standalone API), or **different** (a known
observable difference). Unit tests are Rust-only unless called C-tested below.
No row claims exhaustive behavioral equivalence.

| C area and reference | Rust surface and status | Evidence / remaining work |
|---|---|---|
| Block caching, compare, CRC, program, flush, sync, erase: `lfs_bd_*` | **Partial:** `c_port::BlockIo`, `Cache` | The vendored C oracle directly compares one cache-overlay/flush/CRC sequence and read/program/erase/sync errors; filesystem tests enforce alignment and inject observed callbacks. No exhaustive callback trace or cache-state differential. `BlockDevice` is a Rust interface, not C's callback/error ABI. |
| Metadata tags, revision selection, CRC/FCRC commits: `lfs_dir_fetch`, `lfs_dir_getslice`, `lfs_dir_commit*` | **Partial:** `metadata::{fetch,find_tag,get_slice}`, `commit::Commit` | C-formatted root fetched and read; C mounts Rust commits. C and Rust replacement and compaction program/erase interruptions are remounted by both readers; the C compaction test also injects sync failures. `fetch` is the no-match case, not `lfs_dir_fetchmatch`. Selected corrupted root bytes and C/Rust torn mkdir power cuts are compared across three geometries; corruption and power-loss coverage is not exhaustive. |
| Directory search, splitting, compaction, relocation: `lfs_dir_find`, `lfs_dir_splittingcompact`, `lfs_dir_relocatingcommit` | **Partial:** chain lookup/create, opt-in automatic file-create splitting, explicit split and empty-successor unlink, same-pair compaction, bounded hard-tail relocation | C-tested creation, splitting, unlinking, guarded relocation and selected interrupted writes. Splits require reserved unreachable blocks and zero normalized global state; the original local MOVESTATE share is preserved in the head. Unlinking also requires that the empty successor has no other references. Empty-successor unlink transfers its MOVESTATE share atomically on both v2.0 and v2.1. `commit_tail_and_state` supplies a guarded same-pair transaction with optional tail, entry deletion and raw state XOR, with compaction fallback; C and Rust remount append/compaction interruptions, including torn writes and sync errors. `relocate_hard_tail` can replace a half of a successor referenced only by a hard tail; it requires caller-verified references and a reserved block. `relocate_child_in_parent_tail` atomically updates a parent entry and co-located soft tail after committing the replacement; it requires caller-verified unique references and an appendable parent. C and Rust read the nested file after every injected erase, program, torn program and sync cut, with and without balanced MOVESTATE shares. `relocate_child_with_predecessor` handles distinct parent and predecessor pairs with an orphan-marked parent update and an atomic predecessor/marker update, preserving child tails and local shares; C and Rust recovery are tested at each operation cut, including predecessor compaction and interrupted recovery. The low-level primitives require caller-verified references and reservations. `allocator::compact_directory_with_relocation` and `split_directory_with_relocation` use registry snapshots and the persistent lookahead checkpoint to allocate replacements, apply ordered relocation/split identity fixups, return the changes through tracked-mutation reports, and support hard-tail, co-located parent/soft-tail, and distinct parent/predecessor topologies. They do not discover references; unsupported or ambiguous cases fail closed. Root splitting keeps the superblock in the head. `FileConfig::metadata_relocation_due` implements the v2.9 revision trigger; raw compaction and split remain fail-closed when due unless routed through these wrappers. Registered mounted file and path operations automatically route supported splits, root expansion and discovered relocation; selected corrupt metadata targets are retried. Lifecycle admin/recovery currently disable the revision trigger. C split policy, every reference topology, handle fixup, bad-block retry and orphan repair remain incomplete. Ordinary compaction preserves a local share only when complete clean global state is supplied; recovery uses a separate guarded path. |
| CTZ indexing, read, extension and traversal: `lfs_ctz_*` | **Partial:** `ctz::{find,write_new,write_new_from,traverse}` | Both implementations read selected inline, CTZ pointer and block boundaries through 8191 bytes. C and Rust each retry a corrupt fresh data block in separate replacement tests, and both readers accept the results. The mounted incremental path uses copy-on-write CTZ extension and preserves prefixes during overwrites; low-level rewrites remain available. Standalone CTZ writes and default custom allocators do not retry. This is data-block retry, not metadata relocation parity. |
| Allocation: `lfs_alloc_*`, `lfs_fs_traverse` | **Partial:** `Lookahead`, `LookaheadAllocator`, `FilesystemTraversal`, `BufferedFilesystemTraversal` | Both walkers visit reachable metadata and file chains; the buffered walker uses caller-owned bitmap and pair storage. Callers must supply in-flight chains and reserved blocks. `open_files::Registry` snapshots caller-registered chains and reservations; the tracked mount uses it for buffered handles and registered allocation. Reconnecting an allocator rescans the unconsumed window against its new traversal while retaining the existing allocation checkpoint; this protects newly supplied reservations without reissuing pending allocations. Successful transactions resume scanning after their consumed window positions, and mismatched device block counts fail closed; `Mounted::unmount_bounded` provides a filesystem-count-limited view for low-level operations on larger devices. Relocation-aware compaction and split transactions consume registry snapshots and update registered identities; mounted file and path operations route supported cases automatically, but complete mount-level orchestration remains incomplete. |
| File open/read/close/sync/seek/tell/size: `lfs_file_*` | **Partial:** `File`, `file_handle::{FileHandle,DirectFileHandle,ReadFileHandle}`, and `attributes::WritableOpen` | Restricted path opens resolve an unsplit parent. `FileHandle` buffers the entire file until sync and can atomically sync configured attributes; `DirectFileHandle` uses bounded scratch and publishes mutations immediately, unlike C. The older tracker permits multiple read-only handles or one exclusive writer. `TrackedManaged::open_buffered_file` permits independent buffered handles whose identities follow tracked metadata changes. The restricted `open_append_file` supports flushed CTZ snapshots, incremental appends and copy-on-write overwrites; untracked external mutations remain forbidden. This is not complete C mlist parity. |
| Create, write, append, truncate, remove: `lfs_file_*`, `lfs_remove` | **Partial:** `File::{create,create_in_chain,create_in_chain_with_split,replace,write_at,append,truncate,remove}`, `FileHandle`, and `mutation::{create,remove}` | Caller supplies caches, scratch, limits and allocator. Handles buffer until sync/close, except creation of the empty entry on open. The opt-in chain creator can split segments containing at least two existing entries. Empty directories can be unlinked with atomic parent and tail updates or an orphan-marked separate predecessor update. Buffered mounted handles follow explicitly tracked insertions, renames, removals, splits and relocations; untracked mutations are excluded. |
| Write beyond EOF and truncate extension: `lfs_file_write_`, `lfs_file_truncate_` | **Partial:** `File::write_at`, `truncate`, `FileHandle`, `DirectFileHandle` | Extensions fill with zero; the differential baseline cross-reads the resulting images. The bounded direct handle and buffered handle both publish whole-file rewrites, not incremental CTZ writes. |
| Format, mount/unmount, superblock validation: `lfs_format`, `lfs_mount`, `lfs_unmount` | **Partial:** `lifecycle::{format,mount,mount_managed}` | C reads Rust-formatted images and Rust mounts a C fixture. Managed mount retains buffers and seeded lookahead, reconciles disk limits, and releases without syncing. It supports path stat, a serialized read-only file handle and diagnostic live-block scanning, and an explicit writable tracked-mount gate that repairs supported moves/orphans and upgrades before writes, with bounded I/O, lookahead and registry context plus remount refresh. Registered mounted file and path operations discover and route supported split, expansion and relocation topologies; callers must supply buffers and registry storage, and unsupported cases remain guarded. |
| Paths, stat, rename, mkdir, directory iteration: `lfs_stat`, `lfs_rename`, `lfs_mkdir`, `lfs_dir_*` | **Partial:** `namespace` and `mutation` operations | Existing split chains support file creation and selected removals and renames, unlinking empty non-head segments on success and retaining empty heads as C does; same-pair file replacement and cross-pair moves to unused names are supported for files and directories. Cross-pair directory moves check effective C-normalized ancestors and reject descendant destinations before registered topology changes; cancelled nonexistent components are permitted. C and Rust recover selected interrupted cross-pair directory moves. Empty directory removal and same- or cross-pair directory replacement support separate predecessors using orphan-marked updates, including removal from non-head split segments. C and Rust recover selected interrupted transactions, including combined moves and orphans. `mkdir` supports existing split-parent segments using an orphan-marked predecessor commit when needed; C and Rust recover selected interrupted writes. With a reserving allocator it retries corrupt erase, program and verification of unpublished child blocks; ambiguous sync and reference-update failures are not retried. Registered path mutations automatically split supported segments, expand the root and route supported wear relocation; unsupported topology and orphan recovery remain guarded; C and Rust interoperate after split-head removals, moves and replacements, including interrupted writes. |
| User attributes: `lfs_getattr`, `lfs_setattr`, `lfs_removeattr`, `lfs_file_opencfg` | **Partial:** ID-addressed get/set/remove, configured stateful or low-level opens, and managed configured read opens | C-tested creation, data and attribute sync/close, clean resync, read/write reopen, missing and padded/truncated read buffers; C reads each injected Rust program/erase/sync interruption in one synchronized data/attribute update. Rust tests additionally cover CTZ copying, capacity errors, stale directories and compaction interruptions. Buffered mounted handles retain configured attributes and publish them with dirty data. Only explicitly tracked namespace mutations are supported; full C handle lifecycle remains missing. |
| Global state, consistency, GC, growth and size: `lfs_fs_mkconsistent`, `lfs_fs_gc`, `lfs_fs_grow`, `lfs_fs_size` | **Partial:** state aggregation, bounded move and half-/full-orphan recovery, state-preserving superblock upgrade, and `admin::{mkconsistent,gc,grow,size,size_with_open_files}` | C differential tests exercise move recovery, C-generated half-orphan repair, including changed successor chains and balanced state shares, full-orphan cleanup, combined move/orphan transactions, upgrades with clean or synthetic pending state, GC same-pair compaction, and growth after root compaction or a registered root split, including interrupted writes. `mkconsistent` upgrades first, then repairs supported moves and orphans. GC and growth preserve local MOVESTATE shares during v2.1 compaction when normalized global state is clean; tests include synthetic shares, shares produced by C rename, and interrupted writes. Registry-backed size counts dirty/writing chains, including repeated references and program-cache overlays, but relies on caller-maintained complete tracking. Half-orphans that change aggregated global state, ambiguous topology, and orphan repairs requiring splitting or relocation remain unsupported. |
| Errors, limits and config: `LFS_ERR_*`, `lfs_init`, `lfs_config` | **Different/partial:** `types::{CError,Error,Config}`, `c_port::config::Options` | All v2.9 error constants have Rust counterparts; selected namespace error codes match C over three geometries, but mapping does not establish general operation-level equivalence. Rust-specific errors have no invented C codes. `lfs_init` asserts invalid parameters; `Options::resolve` returns `InvalidConfig` and additionally requires a nonzero physical block count, bounded lookahead and an aligned metadata limit of at least 128 bytes. `mount_with_block_count` and `mount_managed_with_block_count` accept a separate zero configured count to detect the filesystem count. They reject disks larger than the physical device. `block_cycles` is validated and explicit relocation-aware compaction/split wrappers honor the metadata revision trigger; automatic operation-level routing remains incomplete. `admin::gc` implements a guarded compaction threshold policy. |
| Migration, optional C build modes: `lfs_migrate`, `LFS_MULTIVERSION`, `LFS_READONLY`, `LFS_NO_MALLOC`, `LFS_THREADSAFE` | **Partial/different** | `no-alloc` without `std` supports caller-buffered traversal, reads, `SliceBlockDevice`, caches, format and mount; a bare-metal example links and exercises these. Combined C `LFS_READONLY`/`LFS_NO_MALLOC`/`LFS_MULTIVERSION` reads the same fixture with explicit buffers, and missing file buffers fail with `NOMEM`; Rust APIs require buffers. Read-only views reject writes but do not compile them out or protect aliases. Format, mount and tested low-level writes support disk versions 0 (default), 2.0 and 2.1; C and Rust cross-read both versions and the default, with interrupted default-version upgrades tested. Selected v2.0 namespace mutations, relocation validation, orphan/move recovery and local-state compaction now use the same guarded transactions as v2.1; C cross-reads interrupted mkdir, rename, remove, recovery and share transfer. This is not full `LFS_MULTIVERSION` operation parity. `legacy` inspects v1 metadata and CTZ data; `migration::migrate` and caller-scratch `migration_no_alloc::migrate` convert a restricted set of clean or pending-move v1 images. It preflights live blocks and publishes v2 before replacing the old superblock. It preserves acyclic orphan directories and independently validated shared CTZ blocks, combining v1 splits and splitting oversized v2 directories. Cyclic or multiply parented directories, metadata/data overlap and insufficient free space fail closed; it is not full C migration parity. With `std`, `synchronized::Synchronized` serializes caller-defined complete operations, blocks reuse after any operation error until explicit successful recovery, and permanently rejects panic-poisoned state. Concurrent Rust writes and interrupted recovery are C-tested. It does not guard external aliases or provide C's lock callback ABI. |

Allocation-enabled `admin::grow` splits a full superblock segment when a
compacted root cannot hold the growth update. Its two new metadata blocks must
come from the old filesystem geometry, so a crash before the superblock update
never publishes references beyond the old block count. C and Rust read the data
and attributes after every observed erase, program, torn program and sync cut.
Growth still fails closed when there are not enough usable old-geometry blocks;
`no-alloc` retains same-pair compaction only. Relocation remains unsupported.

### Recovery ambiguity boundaries

`allocator::RecoveryFilesystemTraversal` is an explicit caller-scratch traversal
for recovery allocation: it visits both overlapping old and new metadata pairs,
including raw entries suppressed by pending move state, and reserves each
physical block once. C-generated half-orphan fixtures, with and without a
pending move and CTZ data, verify all live blocks stay allocated; insufficient
pair scratch fails closed. Normal traversal retains its overlap rejection.
This traversal alone does not make pending-state splitting or relocation safe.

The alloc-enabled `*_reported` allocator wrappers return `RelocationFailure` with
ordered changes from completed registered transactions and an uncertainty flag.
An in-flight transaction, including one whose fixups cannot be recorded, may
have committed without appearing in that list; a poisoned registry remains
unusable. `resolve_relocation_after_remount` verifies only one candidate relocation
on an already recovered, clean filesystem and returns its root and optional
fixup. C relocation interruption cuts exercise both results. It does not resolve
splits or multiple ambiguous changes, rebind handles, or authorize retry.

The upstream `lfs_fs_deorphan` calls `lfs_fs_parent`, which finds the first
overlapping directory reference; it does not prove that all matching parents
identify the same pair. In the synthetic conflicting-parent case in
`duplicate_half_orphan_parent_references_match_c_or_fail_closed`, C returns
success and clears orphan state while `/src` remains a half-orphan. Such
different parent pairs do not identify a unique repair target, so Rust rejects
them before writing. Equal parent references, including reversed pair order,
are unambiguous and are repaired with C interoperability and cut tests. This
does not make directory hardlinks a supported namespace operation; relocation
discovery still rejects duplicate parents globally.

For a half-orphan whose replacement changes the complete chain's raw global
state, upstream `lfs_fs_deorphan` switches the tail without recomputing its
in-memory `gdisk`. The synthetic unbalanced-share case in
`half_orphan_with_different_global_shares_is_guarded` shows C `mkconsistent`
returning success while a remount retains the nonzero state
`{tag: 0x00100000, pair: [15, 17]}`. The fixture does not establish that this
state is reachable through valid operations. Without that provenance, neither
preserving C's residual state nor inventing an XOR compensation proves safe
interrupted recovery, so Rust refuses before writing. Dangling or overlapping
references without a unique head are likewise rejected rather than guessed.

`allocator::discover_relocation_topology` now reuses the bounded orphan
validator to check the full v2.1 tail chain and directory references before
discovering a hard-tail predecessor, co-located parent/soft-tail predecessor,
or distinct parent and predecessor. `compact_directory_discovering` uses that
discovery and the existing registry-backed wear-relocation transaction when
the revision trigger is due. C and Rust recovery are exercised after every
observed erase, program and sync cut, including torn writes, for all three
topologies. The scan is potentially expensive. It requires a serialized clean
filesystem, complete global state and fresh metadata. Unpublished relocation
targets that fail erase, program or verification with `Corrupt` are retried on
a fresh allocation while retaining prior attempts in the lookahead checkpoint;
once another reference pair is touched, or a different block or sync fails, the
operation fails closed. C and Rust recovery are tested across interrupted retry.
A corrupt inactive half during discovered non-fixed-pair compaction also triggers
relocation; buffered and append sync route through this path when compaction is
needed. C and Rust exercise retry and interrupted recovery. File publication (buffered, append and low-level create/rewrite) retries an
active-half `Corrupt` program or verification failure by compacting the
pre-append state into the other half; active-block read and sync errors remain
fail-closed. This includes the fixed root when its other half remains writable,
with C/Rust interruption tests for inline and CTZ data.
When fixed-root compaction cannot erase/program/verify its target, Rust returns
`NoSpace` as C does. `root-bad-compact` probes C's result directly.
Namespace attribute updates, file removal, mkdir publication, and same- and
cross-pair rename destination/source commits now retry qualifying active-half
program or verification corruption through same-pair compaction. C reads the
result and both C and Rust recover erase/program/torn-program/sync cuts. This
includes copying renamed disk-backed attributes. Attribute set/remove now also
relocate a wear-due pair after qualifying active-append corruption: the mounted
transaction refetches the uncertain tail, relocates with registry fixups and a
fresh root, and retries the attribute. C and Rust recovery are exercised across
cuts and direct/silent bad programs with open handles. Regular-file removal
also handles wear-due fallback when deletion does not unlink an empty non-head
segment: it recognizes an already-durable deletion, applies the handle fixup,
or relocates and retries if the old entry remains. C/Rust cut and bad-block
tests cover both outcomes. For mkdir in a non-split parent segment, a wear-due
active-append failure now checks whether the child publication became durable:
if so it verifies the child and tail and applies the insertion fixup; otherwise
it releases the unreachable child reservation, relocates the parent, and
retries. Direct/silent bad programs, committed-then-corrupt writes and C/Rust
recovery across cuts are tested with an open handle. Directory removal, empty
non-head removal, split-parent mkdir and cross-pair or replacement rename
fallback relocations remain guarded: their in-flight splices, copied sources,
move state and allocations must be rebound before replay. Empty-directory
removal also retries wear-due active-append corruption when its parent is the
co-located tail predecessor and remains linked. An already-durable deletion is
accepted only after checking the new tail and transferred MOVESTATE share;
otherwise the parent is relocated and the operation retried. C/Rust cut and
bad-block tests cover this case, balanced shares and registered open handles. A same-pair rename
to an unused name now handles wear-due active-append corruption: it applies
the registered identity fixup if the rename is already durable, or relocates,
re-resolves and retries when the old entry remains. Direct/silent bad programs,
committed-then-corrupt writes, C/Rust interruption recovery and disk-backed
attribute copying are tested with open handles.

Discovered child relocation prepares a full referring parent by same-pair
compaction before publishing the replacement, for both co-located and distinct
predecessors. If a full parent or predecessor needs wear relocation, it is
prepared first using iterative topology rediscovery and registry fixups. The
walk is bounded by the filesystem block count and the total preparations by its
square; exceeding either fails closed. This replaces the former fixed depth of
16 without consuming stack per predecessor. C interoperability and sampled
cut/bad-block tests include 18 wear-due predecessors; exhaustive cut tests also
cover distinct, hard-tail and shorter chained hard-tail-only predecessors.
Active parent-reference and predecessor-tail append corruption also retries by
same-pair compaction, including orphan-state transfer. C and Rust recover tested
interrupted retries. A corrupt fixed-parent compaction target returns C's
`NoSpace` result. When a non-root referring segment cannot fit its reference
update after compaction, preparation can now split it: each split commits its
registered handle fixups before rediscovering the child, parent ID and tail
predecessor. Erase and silent-program bad-block retry, C interoperability and
erase/program/torn-program/sync cuts are tested with the child record on each
side of the split. Root-aware preparation can also split an expanded-root
referring segment while retaining its superblock and rebasing open identities;
C/Rust cut and bad-block tests verify the resulting root and both split sides.
The root-aware path also splits a fixed-superblock referring segment, keeping
entry zero in the fixed head; C/Rust cut and bad-block tests cover the child
record on either side and open root/child identities.
Expanded-root wear relocation during preparation is supported by
`compact_directory_discovering_with_root`: it returns the rediscovered mounted
root, and automatic namespace operations replace their cached root before
resolving another path. Buffered and append publication remount after their
transaction; registered file identities are fixed up for intermediate moves.
The original `compact_directory_discovering` keeps its previous root guard.
C/Rust recovery tests cover cuts, bad fresh blocks, open root and child handles,
and both file publication and namespace attributes after the root moves.

C v2.9 `lfs_dir_relocatingcommit` falls back from an active append returning
`LFS_ERR_CORRUPT` to `lfs_dir_splittingcompact`; `lfs_dir_compact` retries a
corrupt inactive half on a new block, but explicitly returns `LFS_ERR_NOSPC`
for the fixed superblock pair. `lfs_dir_orphaningcommit` propagates a relocation
through parent and predecessor commits in a loop; a relocating referring pair
is itself propagated. `lfs_dir_splittingcompact` splits referring directories
and expands a full superblock before retrying. Rust handles non-superblock
referring splits, including fixed and expanded roots; filesystem-sized
iteration bounds and other guarded cases are not full C parity. Non-corruption errors are returned by C rather than
retried; Rust also conservatively rejects ambiguous sync and source-read errors.
Mounted file creation also retries an unpublished split pair after corrupt erase,
program or verification when its allocator retains all attempted blocks. Once the
old head is touched, or another block or sync fails, the operation fails closed.
C and Rust recover each tested interrupted split retry. Explicit split primitives
and custom allocators that do not opt in still do not retry.
Root expansion is supported by `TrackedManaged::expand_root` and
`allocator::expand_root_registered`: a fresh pair receives the full root,
then the fixed pair atomically retains the superblock entry and links the new
root. Registry identities and mounted root are refreshed. C and Rust recover
each tested interruption, including fresh-pair retry. Mounted file creation, buffered/append sync, and registered path mutations
trigger expansion when supported revision and free-space thresholds require it.
Unsupported predecessor commits and ambiguous topology remain fail-closed.

`TrackedManaged::sync_buffered_file` automatically discovers and relocates a
due non-root metadata pair when the buffered write needs compaction, then
re-resolves its registered identity before publishing. Other buffered handles
are fixed up by the same registry transaction. C and Rust recovery are tested
at each observed write/sync cut. `TrackedManaged::sync_append_file` likewise
relocates before publishing a CTZ chain when compaction is due, using fallible
traversal scratch and streamed registry chains. Its registered identities are
re-resolved after relocation; C and Rust recover each tested interruption.
The registered namespace routing below does not split every full segment;
unsupported relocation remains guarded.

`TrackedManaged::open_buffered_file` and `open_append_file` now create missing
empty entries through registered snapshot allocation and automatic splitting,
including wear-triggered relocation before a split. The mount supplies traversal
scratch and applies all registry identity changes; registry traversal streams
all live CTZ chain records without a fixed count or allocation. C remounts every tested write/sync cut and Rust
recovery handles combined relocation/split interruptions. This does not yet
automatically split every metadata mutation or bypass unsupported topology.
`TrackedManaged::remove_path` and `mutation::remove_automatically` relocate a
wear-due containing pair before removal, update registered identities, and
prepare supported split and expanded-root commits. Predecessor relocation
still fails closed. C and Rust recover tested interrupted removal for
co-located and distinct parent/predecessor topologies, and fixed-root
expansion; subsequent expanded-root relocation is also interruption-tested. `TrackedManaged::mkdir_path` and
`mutation::mkdir_automatically` split a full destination segment and apply
registered identity changes before directory creation, and perform supported
wear relocation or root expansion first. C and Rust recovery exercise head and
tail insertions at every observed interruption. Predecessor commits and
unsupported topologies still fail closed. Allocator and size traversal stream
registry chains; reservation, bitmap and pair scratch remain caller-bounded.
The legacy explicit `with_snapshot::<N>` API still uses a caller-selected
stack bound. `TrackedManaged::{set_attribute,remove_attribute}` and
`mutation::attribute_automatically` route path attributes through registered
split, root expansion and supported relocation. C and Rust recovery exercise
root and file attributes across split interruptions. `TrackedManaged::rename_path`
and `mutation::rename_automatically` prepare and re-resolve both source and
destination segments through split, root expansion and supported relocation;
C and Rust recover tested same- and cross-pair moves at every observed cut.
Cross-pair directory moves check effective C-normalized destination ancestors
before topology preparation, reject descendant moves, and allow cancelled
missing components. Directory replacement and predecessor commits retain their
existing guards. C and Rust recover normalized moves through automatic splitting
after each observed interruption.

## Managed lifecycle boundary

Against vendored v2.9.3 `lfs_init`, `lfs_mount_`, `lfs_alloc_drop`, and
`lfs_unmount_`, managed mount validates caller-provided cache/lookahead buffers,
resolves defaults, scans and normalizes global state, clamps the effective
inline limit to the mounted attribute limit, seeds an empty lookahead window
from the mount scan, and releases resources without syncing. Unlike C it
requires a known nonzero physical capacity and caller-provided buffers, resets
the read cache across callbacks, and reports the upgrade requirement separately
from the disk global state. Cache and allocator state are deliberately private.
For allocation-enabled builds, `stat`, `open_file`, `live_block_count`, and
`prepare_lookahead` require clean global state and operate through a
write-rejecting device view. A file handle exclusively borrows the mount and
retains its cursor; lookahead scan failures require remount before another scan.
The `mount_managed_tracked` wrapper owns caller-supplied registry slots.
Serialized read handles and independent buffered handles remain registered until
closed. It refuses to unmount with a leaked handle or poisoned registry. The
caller must provide a distinct nonzero incarnation for every mount attempt; the
wrapper does not generate or verify global uniqueness. Writable operations use
its explicit consistency gate, tracked metadata changes, and registered allocator.
Both managed wrappers can load caller-specified attributes on read-open;
buffers are not retained, and failures during loading leave no registered
handle. As in C, absent attributes leave buffers unchanged and present values
are truncated or zero-padded. Earlier buffers may already be modified if a
later read fails.
The count and prepopulated window are diagnostics, not reservations or proof
that a write is safe. External device modification is forbidden throughout a
mount. Writable buffered handles require complete traversal scratch and explicitly
tracked namespace changes. Unsupported recovery, relocation and uncertain-write
cases remain fail-closed; they do not establish complete mounted-write parity.

## Attribute lifecycle and firmware timestamps

C's `lfs_file_opencfg_` registers an open file in its mlist. A writable
configured open marks it dirty, and `lfs_file_sync_` commits its current data
and attribute buffers together; changing a buffer after a successful sync
does not dirty it again. Close syncs before removing the handle. Metadata
commits also fix up all open identities, including insertion, removal, split,
and relocation, and deleted handles do not publish their dirty metadata.
The older buffered `FileHandle` normally requires serialized access. In
allocation-enabled builds, `register_tracked` can attach an existing handle
before concurrent mutation; `sync_tracked` and `close_tracked` then resolve
its current identity through the mount. Stale snapshots are rejected, and
regular untracked sync is disabled after attachment. `DirectFileHandle` and
`ReadFileHandle` can also attach before mutation; their tracked operations
pin CTZ snapshots and use the registered identity. Attached direct writes are
COW and publish on sync, unlike the legacy write-through methods. All attached
handles must be explicitly closed through their mount. Unattached handles and
standalone directory cursors still require external serialization.
`TrackedManaged::open_buffered_file` additionally supports multiple caller-
buffered read/write handles. Sync and close resolve current registry identities,
keep deleted files detached, and atomically publish configured attributes with
data. Callers must use tracked namespace operations through `with_write`,
provide complete traversal scratch, close every handle, and not mutate through
untracked APIs. Buffered files must fit their caller-owned buffers.
`open_append_file` supports CTZ files, inline snapshots and tracked creation
without a whole-file buffer. Inline files convert to CTZ on the first write.
Overwrites preserve a CTZ prefix and copy the suffix with bounded scratch;
seeking beyond EOF zero-fills the gap. Truncation preserves the cursor,
zero-fills extensions and commits inline or CTZ snapshots on sync. Configured
attributes are loaded into caller buffers and atomically published with the
snapshot. Streaming and buffered opens follow C create, exclusive, truncate
and append flag handling, including read-only combinations. After a write or commit
failure, sync and close on the errored handle do not publish partial data.
A streaming write that fails before its first replacement block is completed
can be retried on the same handle after a bounded remount verifies unchanged
metadata; existing reservations and other open handles remain registered. A
CTZ append or gap fill, including inline-to-CTZ conversion, that completed
blocks before the error retains those flushed blocks
and advances the cursor to their end; later writes can resume after the same
bounded check. C and Rust match for an injected second-block erase failure;
torn programs and a previously renamed, dirty handle are also cross-read by C.
For tested first- and second-block gap-fill erase failures, C and Rust stop at
the old EOF or the completed-block boundary respectively. A failed gap-fill
program also matches C's byte-level cursor in the tested CTZ case; completed
zeroes are reconstructed before retry. For an inline file, a first erase
failure during gap filling also matches C's inline-limit cursor. These paths
preserve a second open snapshot. A partial CTZ overwrite can also
resume after a completed block: the original suffix remains pinned and is
reconstructed on the next write, including after interrupted reconstruction.
A data-device sync error before any metadata publication can be retried by
calling sync again, as in C. A snapshot-publication failure can also be retried
on a subsequent write when
a bounded remount preserves global state and all registered identities still
resolve. Reservations and other handles remain pinned; this applies only after
any preceding relocation or expansion completed successfully. C reads the
result after tested program, erase, torn-program and sync failures. Failures
in later unsupported conversion states, or during
relocation and other
identity-changing metadata operations remain poisoned; full C-style same-handle
retry is not supported.
CTZ source snapshots are pinned
and unpublished blocks are reserved until sync or close. Supported metadata
relocations include the space needed for configured attributes; unsupported
relocation topologies and full C parity remain fail-closed.
Do not use separate untracked low-level mutation APIs concurrently with a handle.

### Failed writes and metadata commits: C comparison

The C v2.9.3 source is explicit about several distinct failure paths:

- [`lfs_file_flushedwrite`](../tests/c_oracle/littlefs/lfs.c#L3536-L3617)
  sets `LFS_F_ERRED` for failed writes; corruption of a destination block
  triggers relocation and retry. Each completed write chunk advances `pos`. The append
  cursor is moved to the current file size before writing
  ([`lfs_file_write_`](../tests/c_oracle/littlefs/lfs.c#L3620-L3661)).
  A subsequent successful write clears `LFS_F_ERRED`; C does **not** require
  a remount. Rust now retries completed CTZ append and gap-fill blocks in the
  tested cases, but its block-at-a-time buffering can expose a different partial
  cursor from C's chunk and cache progress. A completed inline-prefix conversion
  can be abandoned and retried after a subsequent erase or torn-program failure;
  C also reads the recovered result. Overwrite suffix copying occurs during the
  Rust write rather than C's later flush, so error timing can differ.
- [`lfs_file_sync_`](../tests/c_oracle/littlefs/lfs.c#L3395-L3454) makes sync
  a successful no-op while `LFS_F_ERRED` is set. Flush and metadata-commit
  failures set it, but a failure in the data-device sync immediately before
  the metadata commit returns the error **without** setting it; retrying sync
  works without a write. C and Rust are directly compared for this case.
  [`lfs_file_close_`](../tests/c_oracle/littlefs/lfs.c#L3210-L3228) calls
  sync and removes the handle even if errored. Rust instead retains a poisoned
  registry when an errored handle is closed, preventing unmount until recovery.
- For a metadata commit, C updates its open-handle list after the local commit
  and can return an error during later relocation or handle fixups
  ([`lfs_dir_relocatingcommit`](../tests/c_oracle/littlefs/lfs.c#L2205-L2379),
  [`lfs_dir_orphaningcommit`](../tests/c_oracle/littlefs/lfs.c#L2382-L2568)).
  Rename may return after either of its commits fails
  ([`lfs_rename_`](../tests/c_oracle/littlefs/lfs.c#L3928-L4057)). C does not
  install a mount-wide poison flag or universally require a remount. Its
  consistency operation repairs recorded move/orphan state
  ([`lfs_fs_forceconsistency`](../tests/c_oracle/littlefs/lfs.c#L5061-L5080)),
  but these paths do not establish that every still-open identity is safely
  recoverable after arbitrary I/O failures. Rust's poison/remount rule for
  uncertain identity-changing transactions is deliberately more restrictive,
  not claimed as C-equivalent; ordered fixup reconciliation remains missing.

Core littlefs defines user attributes but no mtime or automatic timestamp
policy. Mtime parity is conditional on the firmware's C VFS configuration and
its timestamp encoding and update rules; it is not a core filesystem behavior.
See [firmware-integration.md](firmware-integration.md).

Lifecycle failure tests inject an I/O error at each read of a C fixture's mount
scan, including a callback that modifies its output before failing. Retrying
with the same caller-owned buffers must remount and read correctly without
program, erase, or sync callbacks. A separate C-oracle test reads a C-created
CTZ file after a failed managed read and compares the result with C. These
read-only tests do not establish recovery or writable-mount safety.

## Open-file tracking prerequisite

`open_files::Registry` provides caller-buffered slots for file identities,
per-file program caches, dirty and writing CTZ chains, and reserved blocks.
Its snapshot supplies the existing traversal APIs with both chains and cache
overlays. The owner must use a unique nonzero incarnation for each registry,
register every live chain and reservation, and invalidate allocator windows
without resetting the allocation checkpoint whenever the registry changes.
`with_snapshot::<N, _>` bounds chain scratch to `N` entries on the stack and
allows reservation scratch to be reused between allocation and registration.
Snapshots must be dropped before mutating the registry. Reservation failure,
revision exhaustion, or an uncertain write requires poisoning and recovery.
The guarded `ctz::append_registered` and `append_registered_with_lookahead`
primitives append at most one block, retain each allocation in the registry,
and retry corrupt destination erase
or program operations with a reserving allocator. It flushes and validates the
block but does not sync or publish metadata. The restricted mounted append handle uses it with the persistent lookahead and
publishes the flushed chain at sync or close; low-level callers must still
perform publication and remount acknowledgments themselves. `metadata_transaction` applies
ordered insert, remove, split, relocation and rename identity changes to every
registered file and poisons on callback error or unwind. Tracked namespace
create/mkdir/remove/rename, direct file create/remove, split-on-create, and
explicit split/relocation APIs derive and return these changes automatically; other APIs still require caller-supplied plans. It
preflights identity overflow and ambiguous pair overlaps. A tracked mount can
attach caller-owned `DirectorySlot` storage, open directory IDs, and read,
seek, tell and close them without allocation. `register_directory_cursor` also
borrows an existing standalone `DirCursor` into a slot; fixups update the
original object, which becomes accessible again after the mount is released. Ordered splices, renames, splits
and relocations update registered cursors; their head and current pairs are
pinned during allocation even after unlink. C comparisons cover concurrent
cursors across mkdir, rename and removal; another test keeps a cursor open
across a split and hard-tail relocation. An unlinked-cursor test checks pinning. Detached cursors fail closed on reads requiring their old pair; seek
can rewind to a still-pinned head. Unregistered standalone `DirCursor`,
unregistered legacy file handles and unflushed inline caches cannot be used
concurrently with tracked mutations. Arbitrary external writes and full C mlist/error parity remain
unsupported.

## Running the differential baseline

The test exchanges bytes with a separate executable over stdin/stdout: C formats
a NOR-style RAM device, writes files and reports its live-block bitmap; Rust
reads the C image, then mutates it using only previously free blocks; C remounts
and verifies Rust's result. It checks contents and sizes, not byte-for-byte image
equality (valid allocation and commit layouts need not be identical).
The bitmap is valid only for each fixed seed and transaction; it is not a
replacement for live traversal. The geometries are 96 × 256, 64 × 512 and
32 × 1024-byte blocks, with 16-byte read/program units and 128-byte caches.
The inline limit is 32 bytes for 256-byte blocks and 64 bytes otherwise. The test
checks zero-filled sparse extensions in both directions.
Failures from the oracle fail the test; absence of the executable never silently
passes an explicitly requested run. Normal `cargo test` reports it as ignored.

Build using the vendored, **unpatched** v2.9.3 sources. The oracle has
compile-time version checks; avoid custom C feature flags. On Windows, in a
Visual Studio Developer PowerShell with `cl` available, from the crate root:

```powershell
$env:LFS_REF = (Resolve-Path tests\c_oracle\littlefs).Path
New-Item -ItemType Directory -Force target\oracle | Out-Null
Push-Location target\oracle
cl /nologo /std:c11 /DLFS_NO_DEBUG /DLFS_NO_WARN /DLFS_NO_ERROR /I"$env:LFS_REF" ..\..\tests\oracle\oracle.c "$env:LFS_REF\lfs.c" "$env:LFS_REF\lfs_util.c" /Fe:oracle.exe
Pop-Location
$env:LFS_C_ORACLE = (Resolve-Path target\oracle\oracle.exe).Path
cargo test --test c_differential -- --ignored --nocapture
```

The separate `c_compatibility` tests use a different oracle protocol and must
be run with the executable described in the README, not this oracle.

For another C compiler, compile `tests/oracle/oracle.c`, `lfs.c` and
`lfs_util.c` together with the reference directory in its include path and
`LFS_NO_DEBUG`, `LFS_NO_WARN`, `LFS_NO_ERROR` defined; point `LFS_C_ORACLE` at
the resulting executable. Disabling C diagnostics on stdout is important
because it carries the binary protocol.

The separate `c_compatibility` suite in the README adds executable cache,
callback failure, exhaustion, CTZ boundary, C replacement interruption and
Rust replacement/compaction interruption cases. It compares synchronized,
truncated and appended handle contents, tests each erased root-pair member of
one fixture, and tests separate C and Rust bad-data-block retries. Its errors
are checked only for the exercised `Io`, `NoSpace`, and bad-block cases, not a complete ABI
mapping. For sync failures, the memory image retains all earlier programs;
there is no volatile write buffer or reordering. `tests/c_validation.rs` adds 120-operation fixed-seed namespace sequences,
selected error-code and root-corruption comparisons, and exhaustive observed
mkdir erase/program/sync cuts (including torn writes) across 256-, 512- and
1024-byte blocks with differing cache and I/O sizes. Run it with
`.\scripts\build-oracles.ps1; cargo test --all-features --test c_validation`.
Further corruption, bad-block recovery, geometries and operation sequences
remain untested; none of these tests establish general parity.

## Mount-count mode differential

`tests/c_modes.rs` compares C and Rust mount results for a 16-block C fixture
on a 32-block physical device with configured counts 0, 15, 16, 17 and 32. It
compares only these results; Rust's physical-capacity and corrupt-reference
checks are additional guards. Build the vendored oracle in a Developer
PowerShell (repeat with the additional flags to test C's combined modes):

```powershell
New-Item -ItemType Directory -Force target\modes-oracle | Out-Null
Push-Location target\modes-oracle
cl /nologo /std:c11 /DLFS_NO_DEBUG /DLFS_NO_WARN /DLFS_NO_ERROR /DLFS_READONLY /DLFS_NO_MALLOC /DLFS_MULTIVERSION /I..\..\tests\c_oracle\littlefs ..\..\tests\c_modes_oracle.c ..\..\tests\c_oracle\littlefs\lfs.c ..\..\tests\c_oracle\littlefs\lfs_util.c /Fe:modes.exe
Pop-Location
$env:LFS_C_MODES_ORACLE = (Resolve-Path target\modes-oracle\modes.exe).Path
cargo test --features c-oracle --test c_modes mount_count_matches_c -- --ignored
```

These compile-time C modes do not certify corresponding Rust mode parity.
Version and combined read-only/no-malloc differential tests can be run with
separate binaries; both include `lfs.c`, so compile only `lfs_util.c` beside
the respective test source:

```powershell
Push-Location target\modes-oracle
cl /nologo /std:c11 /DLFS_MULTIVERSION /DLFS_NO_DEBUG /DLFS_NO_WARN /DLFS_NO_ERROR ..\..\tests\c_oracle\oracle.c ..\..\tests\c_oracle\littlefs\lfs_util.c /Fe:multiversion.exe
cl /nologo /std:c11 /DLFS_MULTIVERSION /DLFS_READONLY /DLFS_NO_MALLOC /DLFS_NO_DEBUG /DLFS_NO_WARN /DLFS_NO_ERROR ..\..\tests\c_readonly_oracle.c ..\..\tests\c_oracle\littlefs\lfs_util.c /Fe:readonly.exe
Pop-Location
$env:LFS_C_MULTIVERSION_ORACLE = (Resolve-Path target\modes-oracle\multiversion.exe).Path
$env:LFS_C_READONLY_ORACLE = (Resolve-Path target\modes-oracle\readonly.exe).Path
cargo test --features c-oracle --test c_multiversion -- --ignored
cargo test --features c-oracle --test c_modes c_readonly_no_malloc_reads_with_caller_buffers -- --ignored
cargo test --no-default-features --features no-alloc --test no_alloc_modes
```

V2.0 lacks a forward CRC. Rust checks the entire remaining metadata tail for
erased bytes before append; a dirty tail is compacted instead. This is more
conservative than C's v2.0 erased-tail assumption, and preserves recovery after
torn writes. Supported v2.0 operations retain the same topology, extension-tag,
and caller-coordination restrictions as their v2.1 counterparts.

A C callback ABI is a separate conditional goal, not implied by the Rust
`BlockDevice` interface or by this executable protocol.

## V1 metadata inspection

The checked-in `tests/c_v1_7_2.img` was produced by `tests/v1_fixture.c`
compiled against the unmodified upstream littlefs v1.7.2 (`lfs.c`,
`lfs.h`, `lfs_util.c`, `lfs_util.h`). It contains a directory and three files.
No-allocation tests inspect raw v1 entries and migrate the image with caller-provided scratch.
Additional guards reject invalid pair bounds, oversized on-disk geometry and
malformed record lengths; these are not claims of C error equivalence.

The optional differential test calls the v1 reader embedded in the vendored
v2.9.3 migration code. From a Developer PowerShell:

```powershell
New-Item -ItemType Directory -Force target\modes-oracle | Out-Null
Push-Location target\modes-oracle
cl /nologo /std:c11 /DLFS_NO_DEBUG /DLFS_NO_WARN /DLFS_NO_ERROR /I..\..\tests\c_oracle\littlefs ..\..\tests\c_v1_reader.c ..\..\tests\c_oracle\littlefs\lfs_util.c /Fe:v1-reader.exe
Pop-Location
$env:LFS_C_V1_READER = (Resolve-Path target\modes-oracle\v1-reader.exe).Path
cargo test --features c-oracle --test legacy -- --ignored
```

It compares three fixture pairs and selected CRC fallback and wrapping
revision cases. Optional tests also compare pending-move visibility and file data when their separate C helpers are available.

## Restricted v1 migration

Both migration APIs require exclusive access. The allocation-backed `migration::migrate`
and caller-scratch `migration_no_alloc::migrate` bound all I/O
by the v1 superblock count, validates metadata and CTZ references, resolves
pending moves, reserves every live block and normally allocates new metadata from
free blocks. Under space pressure it may reuse inactive v1 metadata halves. It writes the inactive v1 superblock half last to publish v2.1,
then replaces the other half to prevent an ordinary v1 mount after success.
Acyclic orphan directories remain in the threaded metadata list. V1 split
directories are combined, and oversized directories are divided into v2
segments. Cyclic or multiply referenced directories and metadata/data overlap fail closed.
When free space is insufficient, v1 directory heads and split continuations
can reuse inactive v1 metadata halves as v2 halves, retaining active v1 halves
until publication. Additional output segments without corresponding v1 pairs
still need two free blocks; the exact minimum is not proven to match
C for every layout. Shared CTZ blocks are
reserved once but every file chain is independently checked for cycles and
inconsistent skip pointers. Corrupt allocatable metadata blocks are retried;
a retry can exhaust free space after changing unused blocks. The no-allocation
API requires read/program caches and caller-provided `Scratch`: one byte per
filesystem block, one `u32` per block in the longest file, one parent and
`DirectorySlot` per logical directory, one `EntrySlot` per entry (each holds a
255-byte name), and one `SegmentSlot` per output segment. Scratch exhaustion
returns `NoMemory` before any writes; capacities are caller-selected and may
exceed the buffers needed by C.

The C v2.9.3 reference (`tests/c_oracle/littlefs/lfs.c`) handles these cases as
follows:

- `lfs1_dir_next` follows v1 split tails; `lfs_migrate_` inserts entries with
  `lfs_dir_commit`, whose `lfs_dir_splittingcompact` can split v2 metadata.
- `lfs_migrate_` walks the v1 threaded directory list, not the parent graph; it
  does not explicitly repair or validate orphan topology before copying it.
- `lfs1_traverse` reports CTZ blocks for every entry, and `lfs_alloc_lookahead`
  marks the corresponding bit. `lfs_migrate_` copies file head/size unchanged,
  without an explicit shared-file-block rejection or CTZ consistency validation.
- `lfs_dir_compact` retries `LFS_ERR_CORRUPT` on allocatable metadata blocks but
  refuses to relocate the superblock. The migration's fixed copy into
  `dir1.head[1]` returns erase/program errors directly without retry. In the
  oversized fixture, C returns `CORRUPT` for bad erase or program on free block
  12 but succeeds with the same failures on block 14; Rust retries both. Rust
  also fails on bad fixed superblock blocks, although its error need not match C.
- For a v1 directory referenced by both `dir` and `dir2`, C migration succeeds,
  but after removing `dir2` the remaining `dir` is no longer threaded. The
  `c_migrated_directory_alias_is_broken_by_removal_and_rust_rejects_it` test
  creates and syncs a 1000-byte `dir/marker`, then shows that C's own
  `lfs_fs_traverse` (used by the allocator) does not report its CTZ head.
  Rust rejects the alias before writing instead of exposing this corruption.
- `lfs1_mount` calls `lfs_init`; with `LFS_NO_MALLOC`, configured read, program
  and lookahead buffers allow the C migration to run without dynamic allocation.
  The `LFS_NO_MALLOC`-compiled C oracle migrates the fixture and cross-reads
  Rust output in the no-allocation test suite.


After any error, discard caches and probe for a v2 mount **before** trying v1:
publication may have completed even if a program or sync reported failure, and
the old v1 superblock may remain temporarily mountable. If v2 is absent, a
retry from v1 is supported. Never mount or write the stale v1 view after v2
publication. An error may have changed otherwise unused blocks.

The checked-in v1.7.2 image, pending-move, orphan, split, oversized-root,
oversized-child and shared-CTZ variants are
migrated by Rust and by the vendored v2.9.3 C `lfs_migrate`; both implementations read the resulting
v2 data. Rust tests inject failures before, during and after each erase and
program and at each sync, verify v1-or-v2 readability and retry, and check
filesystem-size bounds. Build the optional C migration oracle with the same
MSVC environment as above:

```powershell
.\scripts\build-oracles.ps1
cargo test --test legacy migration_tests
$env:LFS_TEST_NOALLOC_MIGRATION = '1'
cargo test --test legacy migration_tests
cargo test --no-default-features --features no-alloc --test no_alloc_modes
```

This is not a full implementation of C `lfs_migrate`.
