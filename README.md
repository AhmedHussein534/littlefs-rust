# littlefs-rust

This is a standalone Rust crate containing the low-level littlefs C-port
prototype previously kept inside the Muezzin filesystem prototype. It provides
caller-buffered metadata, CTZ, allocation, and file-operation primitives; it
does not yet provide a mounted path-based filesystem.

The crate has no Cargo dependencies. Its core supports `no_std + alloc`; the
default `std` feature also provides a file-backed block device. Disable default
features and enable `no-alloc` for a core-only build without an allocator or
the allocation-backed memory device. `std` takes precedence over `no-alloc`.

## Current surface

- Synchronous `BlockDevice` API with memory and optional file-backed devices.
- Metadata commit encoding, metadata lookup, and CTZ traversal.
- Caller-owned caches and geometry, plus lookahead allocation primitives.
- File open, read, create, replace, append, write-at, truncate, and remove.
- Same-pair metadata compaction for supported file mutations.

Directory splitting, relocation/bad-block recovery, filesystem-wide live-block
traversal, path namespace support, and firmware integration are not yet part of
this crate.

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

This is not mount validation: superblock version and stored limits, block count
discovery, per-file attributes, a complete live-block traversal, relocation,
and locking across mounted operations need filesystem-level implementation.
For read-only use, `ReadOnly` wraps a shared device reference and rejects
program and erase requests through that view. It does not exclude write code at
compile time like C `LFS_READONLY`, nor prevent writes through other handles.
Mutable borrows prevent simultaneous access to a single `BlockIo` or cache in
safe Rust, but provide no cross-instance/device locking: callers must serialize
shared filesystem operations and coordinate external device access.

## Validation

```sh
cargo fmt -- --check
cargo check
cargo check --no-default-features
cargo run --no-default-features --features no-alloc --example no_alloc
cargo build --no-default-features --features no-alloc --example no_alloc --target riscv32imac-unknown-none-elf
cargo test
```

The bare-metal example links without an allocator or `std`; it exercises the
caller-owned buffers and block I/O but is not a full filesystem test. Install
the indicated Rust target separately if it is not already available.

The Muezzin prototype retains a compatibility module that uses this crate's
source, allowing its existing C-oracle tests to continue exercising the same
implementation.

## License

The Rust support modules are provided under the MIT license. The low-level
littlefs-derived port is under BSD-3-Clause. See `LICENSE` and
`LICENSE-littlefs`.
