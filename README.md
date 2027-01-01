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
- User-attribute get, set, remove, and read-open loading by metadata entry ID.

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
cargo test
```

The Muezzin prototype retains a compatibility module that uses this crate's
source, allowing its existing C-oracle tests to continue exercising the same
implementation.

## License

The Rust support modules are provided under the MIT license. The low-level
littlefs-derived port is under BSD-3-Clause. See `LICENSE` and
`LICENSE-littlefs`.
