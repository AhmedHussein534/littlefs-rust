# littlefs-rust

This is a standalone Rust crate containing the low-level littlefs C-port
prototype previously kept inside the Muezzin filesystem prototype. It provides
caller-buffered metadata, CTZ, allocation, and file-operation primitives; it
does not yet provide a mounted path-based filesystem.

The crate has no Cargo dependencies. Its core supports `no_std + alloc`; the
default `std` feature also provides a file-backed block device.

## Current surface

- Synchronous `BlockDevice` API with memory and optional file-backed devices.
- Metadata commit encoding, metadata lookup, and CTZ traversal.
- Caller-owned caches and geometry, plus lookahead allocation primitives.
- File open, read, create, replace, append, write-at, truncate, and remove.
- Same-pair metadata compaction for supported file mutations.

Sparse writes and truncate extensions fill new bytes with zero, as in littlefs
C. Mutations publish and sync individually; callers must retain the returned
file descriptor and directory for subsequent operations. The descriptor is not
a stateful C file handle: open modes, file position/seek, buffered writes,
per-handle sync/close, and coordination of concurrent handles are not provided.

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
crate root.

## Validation

```sh
cargo fmt -- --check
cargo check
cargo check --no-default-features
cargo test
```

This crate does not include a littlefs C oracle or C interoperability tests.
The regression tests reopen Rust-written metadata and check the resulting data.

## License

The Rust support modules are provided under the MIT license. The low-level
littlefs-derived port is under BSD-3-Clause. See `LICENSE` and
`LICENSE-littlefs`.
