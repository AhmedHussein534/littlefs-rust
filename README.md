# littlefs-rust

This is a standalone Rust crate containing the low-level littlefs C-port
prototype previously kept inside the Muezzin filesystem prototype. It provides
caller-buffered metadata, CTZ, allocation, and file-operation primitives, plus
formatting and read-only lifecycle mounting; it does not yet provide a mounted
path-based filesystem.

The crate has no Cargo dependencies. Its core supports `no_std + alloc`; the
default `std` feature also provides a file-backed block device.

## Current surface

- Synchronous `BlockDevice` API with memory and optional file-backed devices.
- Metadata commit encoding, metadata lookup, and CTZ traversal.
- Sorted name lookup in a pair or across hard-tail directory chains.
- Caller-owned caches and geometry, plus lookahead allocation primitives.
- File open, read, create, replace, append, write-at, truncate, and remove.
- Same-pair metadata compaction for supported file mutations.
- littlefs v2.0/v2.1 disk formatting, superblock validation and read-only
  mount/unmount with metadata-tail scanning and global-state reporting.

File creation inserts sorted IDs and rejects duplicate file or directory names
in an unsplit directory. Insertions and removals shift later IDs; reopen other
file descriptors after either operation. Creation requires the caller to supply
a pair that is not part of a split directory; a final segment cannot be
identified as such from its own tail alone. Name lookup does not support active
global moves affecting the pair.

Directory creation, splitting or mutating across pairs, relocation/bad-block
recovery, filesystem-wide live-block traversal, path namespace support, and
firmware integration are not yet part of this crate. Mount does not perform
orphan/move recovery or upgrade older superblocks. The lifecycle handle does not
integrate the low-level mutation primitives; do not use those primitives for
mounted writes without implementing recovery, upgrades, and a complete
live-block traversal first.

## Use

Add the crate by path while developing locally:

```toml
[dependencies]
littlefs-rust = { path = "../littlefs-rust" }
```

The low-level API is exposed from `littlefs_rust::c_port`. Applications provide
their own block device, read/program caches, geometry, and allocation policy.
`Config`, `BlockDevice`, `MemoryBlockDevice`, and `Error` are re-exported at the
crate root.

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

## Validation

```sh
cargo fmt -- --check
cargo check
cargo check --no-default-features
cargo test
```

For the C v2.9/disk v2.1 parity inventory and the opt-in standalone C
interoperability harness, see [docs/parity.md](docs/parity.md).

`tests/c_v2_9_3.img` was produced by `tests/c_oracle.c` built against upstream
littlefs v2.9.3 (`lfs.c`, `lfs.h`, `lfs_util.c`, and `lfs_util.h`). The fixture
contains a directory and file. To additionally test Rust-formatted v2.0 and
v2.1 images with the C implementation, compile that oracle against those
upstream sources and set `LITTLEFS_C_ORACLE` to its executable before running
`cargo test --test lifecycle`. The oracle mounts, writes, unmounts and remounts
each Rust image. The test removes its generated image afterward.

The Muezzin prototype retains a compatibility module that uses this crate's
source, allowing its existing C-oracle tests to continue exercising the same
implementation.

## License

The Rust support modules are provided under the MIT license. The low-level
littlefs-derived port is under BSD-3-Clause. See `LICENSE` and
`LICENSE-littlefs`.
