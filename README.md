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
cl /nologo /std:c11 /DLFS_NO_DEBUG /DLFS_NO_WARN /DLFS_NO_ERROR ..\..\tests\c_oracle\oracle.c ..\..\tests\c_oracle\littlefs\lfs.c ..\..\tests\c_oracle\littlefs\lfs_util.c /Fe:oracle.exe
Pop-Location
$env:LFS_C_ORACLE = (Resolve-Path target\c-oracle\oracle.exe).Path
cargo test --features c-oracle --test c_compatibility
```

The adapter can also be compiled with a C99 compiler from the same three C
files; set `LFS_C_ORACLE` to the resulting executable. The feature enables
`std` for the integration test; normal builds and `--no-default-features`
remain independent of the C compiler and oracle.

The tests cover C-created inline and multi-block files read by Rust, Rust
creation/replacement read by C, and C updates to a Rust-created image. For
replacement and metadata compaction, each observed Rust program/erase operation
is interrupted before the operation and after a half-operation; both readers
must recover the old or the complete new content. A bad data-block erase must
be reported without publishing the replacement.

These are deterministic in-memory simulations at one geometry, not physical
power-failure tests. They do not model arbitrary bit-level tears, volatile
controller caches/sync failures, interruptions during C writes, bad-block
relocation/retry, all allocation states, directories, or filesystem-wide
traversal. The fixtures reserve a known-free block range rather than supplying
a general live-block allocator.

## License

The Rust support modules are provided under the MIT license. The low-level
littlefs-derived port is under BSD-3-Clause. See `LICENSE` and
`LICENSE-littlefs`.
