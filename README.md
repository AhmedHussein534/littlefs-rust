# littlefs-rust

This is a standalone Rust crate containing the low-level littlefs C-port
prototype previously kept inside the Muezzin filesystem prototype. It provides
caller-buffered metadata, CTZ, allocation, file-operation and restricted
namespace primitives, plus formatting and read-only lifecycle mounting; it
does not yet provide a mounted path-based filesystem.

The crate has no Cargo dependencies. Its core supports `no_std + alloc`; the
default `std` feature also provides a file-backed block device. Disable default
features and enable `no-alloc` for a core-only build without an allocator.
The memory device, allocating traversal and owned-name namespace APIs require
allocation; caller-buffered traversal, path lookup, stat and directory reads
remain available. `std` takes precedence over `no-alloc`.
`SliceBlockDevice` instead borrows an existing image and is
available without allocation; formatting and read-only mounting work with
caller-owned caches. It preserves the supplied bytes at construction and
programs with NOR bitwise-AND semantics.

`CError` represents the published v2.9 error numbers and retains unknown
integers on failed conversion. Every C error has a Rust counterpart;
Rust-specific errors are not assigned invented C codes. Fallible
filesystem-traversal reservations return `Error::NoMemory`, distinct from
device exhaustion (`Error::NoSpace`). This mapping alone does not imply
matching operation errors.

## Current surface

- Synchronous `BlockDevice` API with memory and optional file-backed devices.
- Metadata commit encoding, metadata lookup, and CTZ traversal.
- Sorted name lookup in a pair or across hard-tail directory chains.
- Caller-owned caches and geometry, allocating and caller-buffered filesystem
  live-block traversal, and lookahead allocation primitives.
- Decoding and XOR aggregation of committed global-state shares, with
  conservative pending-state detection and limited pending-move recovery.
- File open, read, create, replace, append, write-at, truncate, and remove.
- Serialized stateful file handles, including restricted path opens and a
  bounded-memory write-through alternative.
- Regular-file stat into caller-owned name storage, and live-block counting
  when supplied a complete filesystem traversal.
- Same-pair metadata compaction, explicit segment splitting and empty-segment
  unlinking, and sorted file creation across hard-tail chains.
- littlefs v2.0/v2.1 disk formatting, superblock validation and read-only
  mount/unmount with metadata-tail scanning and global-state reporting. The
  optional `lifecycle::mount_managed` retains caller-owned read/program caches
  and lookahead storage, with C-style configuration and disk limit resolution.
- Caller-buffered, read-only inspection of v1 superblocks and individual
  metadata-pair entries, pending-move visibility, and CTZ file data; this is not v1 path access or migration.
- Read-only path resolution, stat, and directory iteration/seek over a
  caller-supplied mounted root and recovered global move state.
- Restricted path-based mutations, including file creation and removal in
  existing split chains, regular-file replacement and cross-pair moves.
- User-attribute get, set, remove, and limited writable file-open transactions
  by metadata entry ID.

File creation inserts sorted IDs and rejects duplicate file or directory names
in an unsplit directory. Insertions and removals shift later IDs; reopen other
file descriptors after either operation. Creation requires the caller to supply
a pair that is not part of a split directory; a final segment cannot be
identified as such from its own tail alone. Name lookup does not support active
global moves affecting the pair.

`File::create_in_chain` takes the chain head and a complete, normalized zero
global state, then returns the modified segment and file. Existing ID-addressed
operations may mutate a located segment. `file::split_directory` explicitly
splits a segment at a caller-selected ID, reserving the superblock entry in the
head. The caller must reserve two unreachable blocks, serialize access, ensure
filesystem consistency and supported v2.9 metadata (no extension tags), and
invalidate open handles. The new tail is committed
before the head; after any error, discard caches and remount/rebuild allocation
state before reusing reserved blocks. The split preserves the original pair's
raw MOVESTATE share in the head; it does not process global-state deltas.

`File::create_in_chain_with_split` additionally selects a split point and
allocates a pair when a compacted segment cannot accommodate the new entry.
It can split the root while keeping its superblock in the head; it does not
implement C's general root expansion or exact split policy. The same supported
metadata, serialization, complete global state, and handle-invalidation
requirements apply, and allocator reservations must span the entire operation.
It cannot split a segment with fewer than two existing entries. An interrupted
operation may leave the split published without the new file.
`file::drop_empty_segment` unlinks an empty hard-tail successor, provided it
has no other references. On disk v2.1 it transfers the successor's raw
MOVESTATE share atomically; disk v2.0 rejects local shares. It does not discover
references; the caller must establish these prerequisites and remount after any
failure before reclaiming blocks.

`file::relocate_hard_tail` can replace one block of a metadata pair referenced
only by a predecessor's hard tail. The caller must verify that the successor
is not a directory head and has no other references, reserve a fresh block,
provide clean global state, and exclude all handles and concurrent writers.
The new half is committed before the predecessor is changed; after any error
discard caches and remount before reclaiming blocks. It does not update parent
references, track handles, retry bad blocks, or perform wear leveling.

`file::relocate_child_in_parent_tail` handles the bounded case where a child
has exactly two references: a parent entry and that same parent's soft tail.
It commits the replacement first, then updates both references atomically in
one parent append. The caller must validate uniqueness, reserve the replacement
and exclude handles and writers; the operation fails closed if the parent
needs compaction. After an error, remount before reclaiming blocks.

`file::relocate_child_with_predecessor` supports a distinct parent and soft-tail
predecessor under the same uniqueness, reservation and exclusion requirements.
It preserves the child's tail and raw state share, marks a half-orphan with the
parent update, then atomically updates the predecessor and clears the marker.
The parent must be appendable. After any error remount and repair pending
orphans before reclaiming blocks; general reference discovery, handle fixups
and automatic relocation remain unsupported.

`FileConfig::block_cycles` supplies the littlefs metadata wear interval;
`metadata_relocation_due` reports the v2.9 revision trigger (excluding the
fixed superblock pair). Same-pair compaction and split fail with `Unsupported`
when relocation is due; automatic reference-safe relocation is not implemented.
Negative intervals disable the trigger and zero is invalid. The lifecycle-only
admin and recovery APIs do not expose this setting and currently disable it.

`open_files::Registry::metadata_transaction` applies ordered identity changes
and poisons on callback failure or panic. The `mutation` tracked create, mkdir,
remove and rename APIs, tracked direct file create/remove, split-on-create, and
explicit split/relocation APIs derive and return their changes, including
cross-pair rename. Other operations
still require caller-supplied plans. These APIs do not relax existing handle,
inline-cache, allocation or serialization restrictions.

Path mutations require a complete normalized zero global state, serialized
access and discarded handles after mutation. File creation and rename select
existing sorted segments but never automatically split; removal and cross-pair
moves unlink non-head split segments that become empty; empty split heads
remain linked, matching C. Directory creation
supports existing split parent segments using an orphan-marked predecessor
commit when necessary. Empty directory removal uses an atomic parent update or, when its predecessor
differs from its parent, an orphan-marked unlink; local global-state shares
are transferred during unlink. Directory replacement supports same- and cross-pair moves with orphan-marked
predecessor updates; cross-pair directory moves remain restricted.
Cross-pair rename returns the modified destination segment and uses littlefs move state;
after any error discard caches, remount and rebuild allocation state. A pending
move may need C recovery if Rust's bounded recovery cannot complete it.

Sync and close of mounted buffered and append files split a directory segment
that cannot hold the new entry even after compaction. Automatic splitting for
other mutations, C's split-size policy, general
orphan recovery, metadata relocation, and
production firmware integration remain incomplete. Mount does not perform
recovery or upgrade older superblocks. Separate bounded recovery primitives
are described below. The lifecycle handle does not
integrate the low-level mutation primitives; do not use those primitives for
mounted writes without implementing recovery, upgrades, and a complete
live-block traversal first.

`mount_managed` borrows the device and all three buffers until unmount or drop.
Its `with_read` callback uses a write-rejecting device view and resets the read
cache between calls; it does not expose the program cache or allocator. It
reports pending global state and older superblocks rather than repairing them.
External aliases and interior mutability must not change the underlying device
while mounted. Unmount releases resources without a device sync, matching C.
`mount_with_block_count` and `mount_managed_with_block_count` accept a separate
filesystem count; zero detects it from the superblock. The device must report
its actual physical capacity, which bounds the detected count. Managed reads
and traversal are bounded by the filesystem count even on a larger device.
The original mount functions still require the filesystem and device counts to
match. `Mounted::unmount_bounded` returns an exclusive device view enforcing
the discovered count for low-level reads and writes; plain `unmount` returns the
unrestricted device. Drop the bounded view and remount after growing. Other
low-level mutation safety requirements still apply.

The `c_port::mutation` operations are low-level building blocks, not a writable
mount. They require a complete normalized **zero** global state, a current
v2.1 superblock, matching limits, serialized access, and a complete allocator
live set including in-flight blocks. They reject pending or unknown state and
final empty, `.` or `..` components. Path mutations do not automatically split.
`mkdir` publishes the child and its tail link in the parent commit when
possible; earlier split segments require a predecessor commit with an orphan
marker. Interrupted writes require cache discard and remount/recovery. Invalidate
open file descriptors and directory cursors after every mutation. This restricted
surface is not C flag or error parity.

## Traversal and allocation

`c_port::allocator::{FilesystemTraversal, BufferedFilesystemTraversal}` walk
the superblock pair `[0, 1]`,
metadata tails (including split segments), the supplied directory, directory
references, and committed CTZ chains. They follow orphaned references without
applying synthetic moves. The allocating variant uses fallible `alloc` storage, including a
one-bit-per-block bitmap to avoid duplicate visits. The buffered variant uses
caller-owned bitmap and `TraversalPair` slices, needing one bit per device
block and one entry per reachable metadata pair. Insufficient scratch returns
`NoMemory`, possibly after reporting some blocks; discard partial results.
`Namespace::stat_into` and `DirCursor::read_into` similarly use caller-owned
name buffers, reporting `NoMemory` when too short; a directory read may be
retried without consuming that entry. Cyclic tails, malformed references, and overlapping
nonidentical metadata pairs fail closed. Supported half-orphan relocation states
can be repaired by `recovery::recover_orphans` before traversal.

Pass the traversal to `LookaheadAllocator` for file mutations. Set its
`in_flight` slice to every externally held dirty or writing `InFlightChain`,
including its program cache where needed, and `reserved` to allocated blocks
not yet represented by a chain. The built-in file writer protects its own
in-flight allocations with the lookahead checkpoint until publication. Do not
change the filesystem or the supplied live set outside the allocator transaction
or checkpoint before every allocation is discoverable by traversal. The caller
must serialize access and provide a valid mounted littlefs v2 state; this is
not a mount, recovery, or corruption-repair implementation.

Successful file mutations refresh metadata before checkpointing and invalidate
the old lookahead window, allowing replaced or removed blocks to be reclaimed.
After a failed file mutation or traversal, the lookahead allocator is poisoned:
discard caches, abandon in-flight allocations, remount/recover the filesystem,
and only then call `Lookahead::drop_window` or create a new allocator.
Custom `BlockAllocator` and `BlockTraversal` implementations must provide the
same safety guarantees. Full C v2.9 parity for open-file tracking, metadata
relocation, orphan recovery, and bad-block retries is not implemented.

Sparse writes and truncate extensions fill new bytes with zero, as in littlefs
C. Low-level `File` mutations publish individually; callers must retain the
returned descriptor and directory.

`file_handle::FileHandle` adds flags, cursor, buffered writes, truncate,
sync and explicit close for a single name in a directory, including split
directories when given the head of the chain. Supply a
buffer large enough for the **entire** file, a separate mutation scratch
buffer, a complete normalized global state, and a safe allocator. Opening a
new file publishes its empty entry immediately; truncation and writes publish
on sync or close. A dirty drop does not sync. It poisons the tracker, as does a
failed publication; discard caches and allocator state and remount/recover
before constructing a new tracker. Successful sync updates the borrowed
directory. `open_with_attributes` retains caller-owned attribute buffers and
publishes them atomically with buffered file contents on dirty sync or close.
Readable opens load existing attributes; missing values leave buffers unchanged.
Writable opens mark the handle dirty, while editing a buffer after a successful
sync does not itself dirty it. Pass the mounted `attr_max`; oversized writable
attributes fail open. As in C, creation may already have published an empty
entry when a later attribute check fails.
The handle now has separate storage and attribute-buffer lifetimes; code naming
its type explicitly should use `FileHandle<'_, '_>`.

`DirectFileHandle` instead reads from the device and publishes each nonempty
write and truncate immediately, using caller-provided bounded scratch rather
than whole-file storage. Truncation on open is also immediate. Each mutation
rebuilds the CTZ chain; this is not C's incremental writer or deferred-sync
visibility. A failed mutation poisons the tracker and requires recovery.
`ReadFileHandle` supports multiple simultaneous readers sharing one tracker,
with independent cursors and bounded-memory reads. The shared tracker borrow
excludes writers through these handle APIs while readers exist.
All three handle types provide `open_path` with allocation-enabled namespace support,
complete normalized state and current v2.1 disk version. The path API rejects
unsupported final components.

Handle creation does not split a full directory segment; it fails with
`NoSpace`. Use one `HandleTracker` for the whole filesystem and do not mutate it through
other APIs or directory snapshots while a handle is open. The tracker allows
multiple `ReadFileHandle`s or one exclusive writer/buffered handle; it does not track arbitrary low-level operations,
other trackers or external writers. The caller must pass the head of a directory's
split chain, not a later segment. Full C
concurrent-handle tracking, incremental CTZ caching, automatic
close on drop, and mounted recovery remain
missing. `attributes::WritableOpen` is a separate, limited API.

The namespace cursor requires stable metadata: callers must not mutate the
filesystem while it is in use. Directory seek follows the littlefs v2.9 offset
convention, which assumes ordinary directory state rather than a pending move.

## Global state and recovery limits

The global-state primitives implement the littlefs v2.9 per-directory
MOVESTATE payload and mount-time XOR/normalization. A caller must first fetch
and visit every pair in the complete metadata tail chain exactly once, then
normalize exactly once; a partial traversal cannot establish consistency.
Malformed MOVESTATE payloads are conservatively rejected. Interrupted metadata
appends are ignored past the last verified commit; a failed write requires
discarding caches and refetching from the device. A sync failure can leave
either the old or the new commit durable, so callers must not assume rollback.

`c_port::recovery::recover_move` remounts and aggregates the entire tail chain,
then completes a pending move only on disk v2.1, when the source pair is an
exact, unambiguous chain member and no superblock upgrade is pending. An orphan
count may coexist and is preserved. It atomically commits the source deletion and the
XOR-adjusted MOVESTATE share, compacting into the other half when the tail is
dirty or full. Compaction rejects unknown extension tags; it does not relocate,
repair orphans, or establish general consistency. If a commit is interrupted,
discard caches and remount before retrying. An error from sync can mean either
outcome. Disk v2.0 lacks the forward CRC used to verify an erased append tail
after interruption. No other writers may access the device during recovery.

`recovery::upgrade_superblock` upgrades an older filesystem by compacting the
root into its other half. It preserves supported entries, attributes and
global-state shares, including pending move and orphan state; it does not
repair that state. It rejects unknown extension tags. Interrupted upgrades
may be retried after remount. It does not relocate bad blocks or repair
orphans.

`recovery::recover_orphans` fixes unambiguous half-orphans before full-orphans,
including nonempty and split full-orphan heads. It scans and validates the
chain before and after a half-orphan repair, then atomically updates the
predecessor. Successor tails and individual shares may differ if the whole
chain's raw global state remains unchanged. Identical parent references are
accepted during recovery; relocation discovery still requires uniqueness.
Full-orphan commits transfer the removed share. The orphan count is cleared
separately. Ambiguous references, half-orphans that change aggregated global
state, simultaneous moves, relocation and new splitting remain guarded. The
repeated scans may be expensive. Serialize access, and discard caches and rebuild
allocation state after errors. Interrupted repairs can be retried.

`require_no_pending_state`
only rejects nonzero aggregated state, and does not prove filesystem
consistency. The existing compaction `Unsupported` guard remains in place.
Full writable recovery depends on:

- **Metadata branch:** complete tail-chain traversal, metadata commit and
  compaction handling of global-state deltas, split/relocation, and safe
  interrupted-write handling.
- **Lifecycle branch:** mount/remount, complete state aggregation, cache
  invalidation after failed I/O, and consistency gating before mutation.
- **Namespace branch:** parent/predecessor discovery, move completion, orphan
  repair, and live-block traversal that includes pending orphans.

General superblock repair and coordinated, persistent recovery transactions
are also required before removing the guards or claiming writable recovery
support.

CTZ file mutations with `LookaheadAllocator` retry a freshly allocated data
block after a corrupt erase or program/verification, rebuilding that block from
the source without publishing the failed chain. Its checkpoint prevents reuse
within that transaction, but is not a permanent bad-block list; later mutations
may encounter the same block again. Custom allocators must explicitly opt in via
`BlockAllocator::retry_bad_block` and guarantee transaction-local uniqueness;
the default, and standalone `ctz::write_new`/`write_new_from`, still fail
closed. Source reads, other I/O errors, and sync failures are not retried.
Automatic metadata relocation remains blocked by missing directory splitting,
reference discovery, handle fixups, and mounted filesystem-wide recovery.
Lookahead allocation only provides rotating allocation windows, not a complete
wear-leveling policy or a record of erase counts.

## Filesystem-administration boundary

`c_port::admin` operations except `size_with_open_files` require a quiescent
device without open handles or uncommitted allocations. Serialize access.

- `size` follows the metadata tail and committed CTZ chains like C
  `lfs_fs_size`, including repeated references but excluding orphan directory
  references not on that list. It applies pending moves but does not count
  externally held dirty or writing chains.
- `size_with_open_files` additionally counts every dirty and writing CTZ chain
  from a complete open-file registry, including unflushed cache overlays and
  repeated references. Reservations alone are not counted. The caller must
  supply enough scratch for every chain and reservation, and serialize access
  to the device and registry.
- `mkconsistent` performs supported upgrades, then moves, then bounded orphan
  repair. An error may leave earlier steps committed; remount and retry. Success
  does not prove general consistency.
- `gc` first repairs supported state, then compacts qualifying metadata pairs
  in place using C's threshold rules, and populates the caller-owned lookahead
  using the supplied complete traversal, including reserved blocks. Pass the
  mounted `block_cycles` (`-1` if disabled): pairs due for wear relocation are
  left for a mounted write, which can move them.
- `grow` accepts a device whose physical block count has already increased,
  compacts the root in the same pair if needed, and publishes exactly that
  count. It does not relocate, upgrade, shrink, or recover. Discard old
  allocation windows after growth.

GC and growth compaction require consistent, non-overlapping metadata pairs
with supported v2.9 tags and no extension tags. On v2.1, compaction preserves
local MOVESTATE shares when the normalized global state is clean; v2.0 local
shares remain guarded. It does not split, relocate, or retry bad blocks. A failed
operation can already have compacted earlier pairs or committed a write;
discard caches and remount/recover before retrying. Growth may leave either
the old or new geometry durable.

`allocator::count_live_blocks` instead counts unique visits from a supplied
traversal; it is not equivalent to C's size on multiply referenced blocks.
These guards do not establish that an otherwise corrupt filesystem is safe to
mutate. Filesystem-wide recovery and full C GC remain unimplemented.

## Use

Add the crate by path while developing locally:

```toml
[dependencies]
littlefs-rust = { path = "../littlefs-rust" }
```

The low-level API is exposed from `littlefs_rust::c_port`. Applications provide
their own block device, read/program caches, geometry, and allocation policy.
`Config`, `BlockDevice`, `MemoryBlockDevice`, and `Error` are re-exported at the
crate root (the memory device requires allocation).

For a bounded read-only firmware adapter, including its limitations and the
specific Muezzin/C integration blockers, see
[docs/firmware-integration.md](docs/firmware-integration.md). It is not wired
into either firmware and must not be used as a writable mount.

## Resource configuration

`c_port::config::Options::resolve` checks C v2.9 default limits and geometry,
and produces effective file settings. `Resolved::buffers` validates and borrows
separate caller-owned read, program, and lookahead buffers; `file_cache` checks
an additional per-file buffer when integrating file handles. Low-level file
operations already take caller-owned scratch and caches, rather than allocating
a C-style file cache. Use the same device geometry and resolved settings for all
operations; the lower-level constructors remain independently usable.

Unlike C mount, resolution requires a known nonzero block count. The current
metadata commit implementation additionally requires a metadata limit of at
least 128 bytes and a multiple of the program size; the highest block IDs are
reserved for cache sentinels. C's zero/default and unsigned -1 inline and GC
threshold conventions are handled by `Options`. Block cycles and the GC
threshold are validated; wear leveling and GC compaction are not implemented.
C's compile-time default name/file/attribute limits are used.

Configuration resolution alone is not mount validation: full per-file handle
semantics, relocation, and locking across mounted operations
need filesystem-level implementation.
For read-only use, `ReadOnly` wraps a shared device reference and rejects
program and erase requests through that view. It does not exclude write code at
compile time like C `LFS_READONLY`, nor prevent writes through other handles.
Mutable borrows prevent simultaneous access to a single `BlockIo` or cache in
safe Rust, but provide no cross-instance/device locking: callers must serialize
shared filesystem operations and coordinate external device access.
With `std`, `c_port::synchronized::Synchronized` serializes entire closures
over caller-owned filesystem state. An operation error blocks access until an
explicit successful recovery closure; a panic permanently poisons the wrapper.
All instances, buffers and handles must use the same wrapper; it cannot protect
external aliases or other processes, and callbacks must not re-enter it. This
is not C's lock/unlock callback ABI.

`c_port::lifecycle::{format, mount, Options, Limits}` uses caller-provided read
and program buffers sized to `Options::geometry.cache_size`. The device's
`Config` must specify the actual nonzero block count and a block size of at
least 128 bytes. `mount_with_block_count` separately accepts zero to detect the
filesystem count within that capacity. For disk versions, zero selects v2.1;
explicit v2.0 and v2.1 are also supported, subject to the guarded write subset.
`format` destructively rewrites blocks 0 and 1, syncs its commits, and does not
erase other blocks. It does not relocate bad blocks; a failed format may leave
a partial filesystem. `mount` reports the decoded `Superblock`, effective
limits, root metadata pair, global state, seed, and whether a superblock
upgrade is needed. `Mounted::unmount` consumes the handle and returns the
borrowed device; like C littlefs, it does not itself call `sync`.

### User-attribute boundaries

`c_port::attributes` operates on a fetched metadata pair and entry ID, not a
path. The caller must resolve paths, supply the current global move state and
the mounted filesystem's `attr_max` (at most 1022), and use the returned
directory after a mutation. Root attributes use the root pair's superblock
entry ID 0. Missing entries return `NotFound`; missing attributes return
`NoAttribute`. Reads return the stored length, truncate to the supplied
buffer and configured limit, and zero-pad the copied region.

`open_read` loads attributes for an existing file, leaving buffers for missing
attributes unchanged. `open_writable` supports existing files by ID, with
write-only or read/write attribute loading. It borrows attribute buffers until
explicit `close` or drop. Opening with attributes marks the handle dirty;
`sync` and `close` commit them with the current file, and `replace` immediately
commits new whole-file contents and attributes together. Like C, modifying a
buffer after a successful sync does not itself make the file dirty; a later
`replace` does. Dropping the handle does not sync. CTZ sync rewrites the file,
so it needs scratch space and fresh blocks even when only attributes change.

The file structure and all supplied attributes share one metadata commit;
new CTZ data is synced first. This relies on a correctly ordered, durable
device `sync` and a complete allocator. On error the outcome may be old or new;
discard caches, refetch/remount, and abandon the failed allocator transaction.
The handle rejects further mutations after an error and returns `Unsupported`
if a refetch detects a changed directory. This is not a full C open-file
lifecycle: there are no path/open flags, staged writes, namespace tracking,
automatic drop sync, or concurrent-handle coordination. Callers must serialize
all filesystem access, retain stable global state and configuration, and
refresh IDs after namespace changes. Separate `set` calls do not provide the
same atomicity.
Compaction preserves existing attributes but cannot automatically split or
relocate metadata pairs, and may return `NoSpace` even when a replacement would fit after
discarding the old value. After mutation errors, discard the program cache and
refetch the pair before further writes.

## Validation

On Windows, `.\scripts\build-oracles.ps1` builds the C test oracles only when
their sources change and sets their environment variables, replacing the manual
`cl` commands below. Contributors and coding agents should follow
[AGENTS.md](AGENTS.md).

```sh
cargo fmt -- --check
cargo check
cargo check --no-default-features
cargo run --no-default-features --features no-alloc --example no_alloc
cargo build --no-default-features --features no-alloc --example no_alloc --target riscv32imac-unknown-none-elf
cargo test
```

Remaining C v2.9/disk v2.1 parity work is listed in
[docs/parity.md](docs/parity.md). The opt-in C interoperability tests are
described in [AGENTS.md](AGENTS.md#c-oracles).

After any v1 migration error, discard caches and probe for a v2 mount before
trying v1: publication may have completed although a program or sync reported
failure. If v2 is absent, retrying from v1 is supported. Never mount or write
the stale v1 view after v2 is published.

`tests/c_v2_9_3.img` was produced by `tests/c_oracle.c` built against upstream
littlefs v2.9.3 (`lfs.c`, `lfs.h`, `lfs_util.c`, and `lfs_util.h`). The fixture
contains a directory and file. To additionally test Rust-formatted v2.0 and
v2.1 images with the C implementation, compile that oracle against those
upstream sources and set `LITTLEFS_C_ORACLE` to its executable before running
`cargo test --test lifecycle -- --ignored`. This test is explicitly ignored in
normal runs and fails if requested without its oracle. The oracle mounts,
writes, unmounts and remounts each Rust image. The test removes its generated
image afterward.

For example, from a Visual Studio Developer PowerShell:

```powershell
New-Item -ItemType Directory -Force target\lifecycle-oracle | Out-Null
Push-Location target\lifecycle-oracle
cl /nologo /std:c11 /DLFS_NO_DEBUG /DLFS_NO_WARN /DLFS_NO_ERROR /I..\..\tests\c_oracle\littlefs ..\..\tests\c_oracle.c ..\..\tests\c_oracle\littlefs\lfs.c ..\..\tests\c_oracle\littlefs\lfs_util.c /Fe:oracle.exe
Pop-Location
$env:LITTLEFS_C_ORACLE = (Resolve-Path target\lifecycle-oracle\oracle.exe).Path
cargo test --test lifecycle -- --ignored
```

The bare-metal example links without an allocator or `std`; it exercises the
caller-owned buffers and block I/O but is not a full filesystem test. Install
the indicated Rust target separately if it is not already available.

The Muezzin prototype retains a compatibility module that uses this crate's
source, allowing its existing C-oracle tests to continue exercising the same
implementation.

### Standalone C compatibility tests

The opt-in integration tests exercise this crate directly against the vendored
upstream [littlefs v2.9.3](https://github.com/littlefs-project/littlefs/tree/v2.9.3)
C sources in `tests/c_oracle/littlefs` (BSD-3-Clause; see `LICENSE-littlefs`).
They have no Cargo dependencies and require a C
compiler only when building the oracle. For example, from a Visual Studio
Developer PowerShell at the repository root:

```powershell
New-Item -ItemType Directory -Force target\c-oracle | Out-Null
Push-Location target\c-oracle
cl /nologo /std:c11 /DLFS_NO_DEBUG /DLFS_NO_WARN /DLFS_NO_ERROR ..\..\tests\c_oracle\oracle.c ..\..\tests\c_oracle\littlefs\lfs_util.c /Fe:oracle.exe
Pop-Location
$env:LFS_C_ORACLE = (Resolve-Path target\c-oracle\oracle.exe).Path
cargo test --features c-oracle --test c_compatibility
```

The adapter includes the vendored `lfs.c` directly to access its static block
I/O helpers; do not compile that file separately. A C99 compiler can compile
the adapter and `lfs_util.c`; set `LFS_C_ORACLE` to the resulting executable. The feature enables
`std` for the integration test; normal builds and `--no-default-features`
remain independent of the C compiler and oracle.

The tests cover inline/CTZ boundary lengths through 8191 bytes in both
directions, offset reads, and direct C/Rust cache, compare, CRC, flush and
callback-error behavior. Replacement tests inject persistent read, program,
erase and sync failures at every callback observed in successful C and Rust
runs. They also tear each C program/erase and each Rust program/erase in the
replacement and Rust compaction fixtures. Both readers must recover the same
old or complete new content. Separate cases cover a bad data-block erase and
allocation exhaustion. C exhausts the whole device; Rust exhausts its supplied
known-free allocation range.
Additional cases exercise interrupted move recovery, directory mutations,
explicit splitting, file handles, administration, and lookahead retries after
a bad data block. Rust still refuses unsupported orphan recovery.

These are deterministic in-memory simulations at one geometry, not physical
power-failure tests. A sync error occurs after previously programmed bytes have
immediately reached the memory image: volatile controller caches and loss or
reordering of earlier writes are not modeled. They do not cover arbitrary
bit-level tears, C metadata compaction interruptions, metadata bad-block
relocation, all allocation states, or filesystem-wide
traversal. The fixtures reserve a known-free block range rather than supplying
a general live-block allocator. C and Rust callback sequences and allocation
policies need not be identical; failures are injected independently.

## License

The Rust support modules are provided under the MIT license. The low-level
littlefs-derived port is under BSD-3-Clause. See `LICENSE` and
`LICENSE-littlefs`.
