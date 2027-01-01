# littlefs-rust

This is a standalone Rust crate containing the low-level littlefs C-port
prototype previously kept inside the Muezzin filesystem prototype. It provides
caller-buffered metadata, CTZ, allocation, file-operation, and read-only
namespace primitives; it does not yet provide a mounted path-based filesystem.

The crate has no Cargo dependencies. Its core supports `no_std + alloc`; the
default `std` feature also provides a file-backed block device.

## Current surface

- Synchronous `BlockDevice` API with memory and optional file-backed devices.
- Metadata commit encoding, metadata lookup, and CTZ traversal.
- Caller-owned caches and geometry, plus lookahead allocation primitives.
- File open, read, create, replace, append, write-at, truncate, and remove.
- Same-pair metadata compaction for supported file mutations.
- Read-only path resolution, stat, and directory iteration/seek over a
  caller-supplied mounted root and recovered global move state.

Directory splitting, relocation/bad-block recovery, filesystem-wide live-block
traversal, path-based mutations, and firmware integration are not yet part of
this crate. In particular, mkdir, directory removal, and rename need lifecycle
and consistency machinery including orphan/move recovery, safe pair
allocation, and metadata splitting/relocation. The namespace cursor requires
stable metadata: callers must not mutate the filesystem while it is in use.
Directory seek follows the littlefs v2.9 offset convention, which assumes
ordinary directory state rather than a pending move.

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

The Muezzin prototype retains a compatibility module that uses this crate's
source, allowing its existing C-oracle tests to continue exercising the same
implementation.

## License

The Rust support modules are provided under the MIT license. The low-level
littlefs-derived port is under BSD-3-Clause. See `LICENSE` and
`LICENSE-littlefs`.
