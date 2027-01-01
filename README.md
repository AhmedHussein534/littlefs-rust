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
- Read-only decoding and XOR aggregation of committed littlefs global-state
  shares, with conservative pending-state detection.
- Caller-owned caches and geometry, plus lookahead allocation primitives.
- File open, read, create, replace, append, write-at, truncate, and remove.
- Same-pair metadata compaction for supported file mutations.

Directory splitting, relocation/bad-block recovery, filesystem-wide live-block
traversal, path namespace support, and firmware integration are not yet part of
this crate.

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
