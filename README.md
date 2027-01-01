# littlefs-rust

This is a standalone Rust crate containing the low-level littlefs C-port
prototype previously kept inside the Muezzin filesystem prototype. It provides
caller-buffered metadata, CTZ, allocation, file-operation and read-only
namespace primitives, plus formatting and read-only lifecycle mounting; it
does not yet provide a mounted path-based filesystem.

The crate has no Cargo dependencies. Its core supports `no_std + alloc`; the
default `std` feature also provides a file-backed block device. Disable default
features and enable `no-alloc` for a core-only build without an allocator.
The memory device, filesystem-wide traversal and namespace APIs require
allocation and are unavailable in that configuration. `std` takes precedence
over `no-alloc`.

## Current surface

- Synchronous `BlockDevice` API with memory and optional file-backed devices.
- Metadata commit encoding, metadata lookup, and CTZ traversal.
- Sorted name lookup in a pair or across hard-tail directory chains.
- Caller-owned caches and geometry, allocation-backed filesystem live-block
  traversal, and lookahead allocation primitives.
- Read-only decoding and XOR aggregation of committed littlefs global-state
  shares, with conservative pending-state detection.
- File open, read, create, replace, append, write-at, truncate, and remove.
- Regular-file stat into caller-owned name storage, and live-block counting
  when supplied a complete filesystem traversal.
- Same-pair metadata compaction for supported file mutations.
- littlefs v2.0/v2.1 disk formatting, superblock validation and read-only
  mount/unmount with metadata-tail scanning and global-state reporting.
- Read-only path resolution, stat, and directory iteration/seek over a
  caller-supplied mounted root and recovered global move state.
- User-attribute get, set, remove, and read-open loading by metadata entry ID.

File creation inserts sorted IDs and rejects duplicate file or directory names
in an unsplit directory. Insertions and removals shift later IDs; reopen other
file descriptors after either operation. Creation requires the caller to supply
a pair that is not part of a split directory; a final segment cannot be
identified as such from its own tail alone. Name lookup does not support active
global moves affecting the pair.

Directory creation, splitting or mutating across pairs, relocation/bad-block
recovery, path-based mutations, and firmware integration are not yet part of
this crate. Mount does not perform
orphan/move recovery or upgrade older superblocks. The lifecycle handle does not
integrate the low-level mutation primitives; do not use those primitives for
mounted writes without implementing recovery, upgrades, and a complete
live-block traversal first.

## Traversal and allocation

`c_port::allocator::FilesystemTraversal` walks the superblock pair `[0, 1]`,
metadata tails (including split segments), the supplied directory, directory
references, and committed CTZ chains. It follows orphaned references without
applying synthetic moves. It uses fallible `alloc` storage, including a
one-bit-per-block bitmap to avoid duplicate visits; `no_std + alloc` remains
supported. Cyclic tails, malformed references, and overlapping
nonidentical metadata pairs fail closed. Half-orphan relocation states that
share a block between pairs therefore require external recovery.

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
same safety guarantees. Full C v2.9 parity for open-file tracking, relocation,
orphan recovery, and bad-block retries is not implemented.

Sparse writes and truncate extensions fill new bytes with zero, as in littlefs
C. Mutations publish and sync individually; callers must retain the returned
file descriptor and directory for subsequent operations. The descriptor is not
a stateful C file handle: open modes, file position/seek, buffered writes,
per-handle sync/close, and coordination of concurrent handles are not provided.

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

These are **not** a mount or recovery implementation. `require_no_pending_state`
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

Superblock repair and coordinated, persistent recovery transactions are also
required before removing the guards or claiming writable recovery support.

CTZ writes validate programmed bytes, and fresh metadata/data block
erases can be verified; detected corruption is returned to the caller without
retrying or relocating the block. Safe retry/relocation is blocked by the
caller-supplied allocator having no bad-block quarantine/transaction rollback
contract, unsupported directory splitting, and the lack of mounted
filesystem-wide recovery to republish metadata after a failed mutation.
Lookahead allocation only provides rotating allocation windows, not a complete
wear-leveling policy or a record of erase counts.

## Filesystem-administration boundary

The administrative APIs intentionally stop at the primitives supported by the
current low-level model:

- `File::stat` reports a previously opened regular file's ID and size and
  copies its name into caller storage. The buffer must fit the full name.
- `allocator::count_live_blocks` counts the unique live-block visits from a
  caller-provided `BlockTraversal`. The existing `ctz::traverse` walks one
  CTZ chain, but a correct filesystem-size result additionally depends on a
  complete directory walk over metadata pairs, directory tails, child
  directories, and each live file chain. `FilesystemTraversal` provides such a
  walk with caller-supplied in-flight state; its visits must be unique for
  counting.
- `metadata::fetch` verifies committed metadata-pair CRCs and can fall back to
  an older valid commit. Filesystem-wide consistency repair (`lfs_fs_mkconsistent`)
  depends on global move/orphan state and directory traversal, so this crate
  does not claim to repair a filesystem.
- Garbage collection depends on complete live-block discovery, relocation and
  bad-block recovery, and mount-level metadata policy. Those lifecycle and
  recovery operations are not implemented; the existing same-pair compaction
  applies only to supported file mutations.
- Growing a filesystem requires a resizable block device and mutable mounted
  geometry. `BlockDevice::config` is immutable, so `lfs_fs_grow` is blocked
  until that contract and its allocation/traversal state can be updated safely.

These limits are deliberate: allocator callbacks require callers to exclude
every reachable block, and incomplete traversal or recovery must not be
silently treated as safe for allocation or repair.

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
threshold are validated only: wear leveling and filesystem GC are not
implemented. C's compile-time default name/file/attribute limits are used.

Configuration resolution alone is not mount validation: block count discovery,
per-file writable attributes, relocation, and locking across mounted operations
need filesystem-level implementation.
For read-only use, `ReadOnly` wraps a shared device reference and rejects
program and erase requests through that view. It does not exclude write code at
compile time like C `LFS_READONLY`, nor prevent writes through other handles.
Mutable borrows prevent simultaneous access to a single `BlockIo` or cache in
safe Rust, but provide no cross-instance/device locking: callers must serialize
shared filesystem operations and coordinate external device access.

`c_port::lifecycle::{format, mount, Options, Limits}` uses caller-provided read
and program buffers sized to `Options::geometry.cache_size`. The device's
`Config` must specify the actual nonzero block count and a block size of at
least 128 bytes; unlike C, autodetection of block count is not supported.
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
attributes unchanged. Writable file-open attributes are **not implemented**:
this prototype has no open-handle sync/close lifecycle to atomically commit
attributes with file data. Separate `set` calls do not provide that guarantee.
Callers must coordinate open handles and refresh IDs after namespace changes.
Compaction preserves existing attributes but cannot split or relocate metadata
pairs, and may return `NoSpace` even when a replacement would fit after
discarding the old value. After mutation errors, discard the program cache and
refetch the pair before further writes.

## Validation

```sh
cargo fmt -- --check
cargo check
cargo check --no-default-features
cargo run --no-default-features --features no-alloc --example no_alloc
cargo build --no-default-features --features no-alloc --example no_alloc --target riscv32imac-unknown-none-elf
cargo test
```

For the C v2.9/disk v2.1 parity inventory and the opt-in standalone C
interoperability harness, see [docs/parity.md](docs/parity.md).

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

These are deterministic in-memory simulations at one geometry, not physical
power-failure tests. A sync error occurs after previously programmed bytes have
immediately reached the memory image: volatile controller caches and loss or
reordering of earlier writes are not modeled. They do not cover arbitrary
bit-level tears, C metadata compaction interruptions, bad-block
relocation/retry, all allocation states, directories, or filesystem-wide
traversal. The fixtures reserve a known-free block range rather than supplying
a general live-block allocator. C and Rust callback sequences and allocation
policies need not be identical; failures are injected independently.

## License

The Rust support modules are provided under the MIT license. The low-level
littlefs-derived port is under BSD-3-Clause. See `LICENSE` and
`LICENSE-littlefs`.
