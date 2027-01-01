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
- Regular-file stat into caller-owned name storage, and live-block counting
  when supplied a complete filesystem traversal.
- Same-pair metadata compaction for supported file mutations.

## Filesystem-administration boundary

The administrative APIs intentionally stop at the primitives supported by the
current low-level model:

- `File::stat` reports a previously opened regular file's ID and size and
  copies its name into caller storage. The buffer must fit the full name.
  Directory stat and path-based lookup require directory-entry iteration and a
  path namespace, neither of which exists here.
- `allocator::count_live_blocks` counts the unique live-block visits from a
  caller-provided `BlockTraversal`. The existing `ctz::traverse` walks one
  CTZ chain, but a correct filesystem-size result additionally depends on a
  complete directory walk over metadata pairs, directory tails, child
  directories, and each live file chain. No such filesystem-wide traversal is
  included.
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
