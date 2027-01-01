# Firmware integration boundary

This is standalone, experimental crate support, not an integration into the
production C or Rust firmware. `FlashPartition` provides checked, aligned
read/program/erase/sync operations over a caller-implemented `FlashStorage`.
It requires the HAL to enforce flash programming rules and report all I/O
and durability failures. The partition start and each logical block must be
aligned to each configured physical unit. It neither formats implicitly nor
provides locking, encryption checks or hardware validation.

No firmware or partition table is changed. `firmware::ReadPartition` maps
block reads to a byte-addressed
`ReadStorage` with checked partition bounds and alignment; program and erase
always return `Unsupported`. It works without allocation. `ReadFilesystem`
(requires `alloc`) mounts through a `ReadOnly` view, rejects pending global
state, and offers path stat, directory visitation and offset-based file reads.
Each operation requires a caller-owned read buffer exactly the configured
cache size; mount also requires a same-sized program buffer even though it does
not program. Paths are littlefs byte paths (e.g. `/menshawy.mp3`), not the C
VFS-prefixed path. Directory visitation includes `.` and `..`.

`ReadFilesystem::space_blocks` reports C `lfs_fs_size`-style used blocks and
the on-disk total; repeated references count repeatedly. It requires a stable
image without external dirty handles. `mtime` reads the ESP VFS `'t'` attribute
as an eight-byte little-endian signed value and rejects missing or differently
sized values. This matches the 64-bit little-endian ESP `time_t` representation,
not every C ABI. It does not update times, obtain a clock or implement nonce mode.

The firmware must implement `ReadStorage` over its HAL, returning an error for
failed or short reads and reporting stable capacity. It must discover and
validate partition label, type, length, alignment and encryption policy before
constructing the adapter. Reads use absolute storage offsets; a HAL exposing an
already partition-relative region should use start zero and the region's
capacity. Use `Geometry::read_size` matching the adapter's read granularity.
Mount errors never trigger formatting. An I/O error may partially fill the
caller's output; discard it. No device lock is supplied: ensure exclusive
filesystem access and a stable snapshot throughout the mount, including
against other device handles, OTA and interrupts. The mutable device borrow
prevents normal safe Rust access to that handle, but not interior mutability or
other aliases. Zero pending global state is not a consistency proof; the
read-only adapter does not repair a filesystem. Namespace operations allocate;
they are not a bounded-memory or OOM-recovery guarantee for malformed or
adversarial images.

## Writable crate adapter

`WritableFilesystem` (requires `alloc`) owns a tracked managed mount, gates
mutations on supported consistency repair, and exposes stat, directory
visitation, mkdir, rename, remove, and file open/read/write/seek/truncate/
sync/close. It never implicitly formats. Unsupported recovery or metadata
topologies fail closed. A mount and all of its handles must be serialized;
no external writer, untracked handle, retained directory cursor or other flash
alias may access the partition. Slot, reservation, cache and traversal storage
are caller-owned. Choose a nonzero mount incarnation never reused for that
filesystem, including failed mounts. Close every file explicitly; dropping a
handle neither closes nor syncs it. `try_unmount` refuses open handles and a
poisoned registry. After an uncertain I/O or transaction error, discard the
mount and handles, remount with a fresh incarnation and run recovery; do not
retry writes on a poisoned mount. Creation can already have committed an
empty entry if a later open step fails.

Each writable file open requires exactly one caller-owned `OpenAttribute`
with kind `b't'` and an eight-byte buffer that outlives the handle. Pass an
explicit signed 64-bit timestamp to each sync or close. It is encoded as
little-endian and published with that file snapshot in the same metadata
commit; even a sync without data changes updates the timestamp. Read-only
handles ignore that argument. This provides no clock, nonce policy, parent
directory timestamp updates, or blanket VFS parity. `mtime` returns `None`
for a missing attribute and rejects malformed lengths. `set_mtime` updates a
path separately. `mkdir` creates first and sets its timestamp in a second
transaction; an error on the second step can leave the directory present.

`space_blocks` counts unique reachable blocks, open in-flight chains and
reservations, returning used and on-disk total blocks. It can run consistency
recovery; its result differs from C `lfs_fs_size`, which counts repeated
references and excludes reservations. It is not a guarantee of immediately
allocatable space, and cannot predict future allocation for unpublished inline
data. `RegisteredTraversalScratch` needs a bitmap of at least one bit per
block, enough pair entries for the reachable metadata topology, and enough
reservation entries for every currently reserved block. The `N` const generic
bounds the tracked dirty/writing chains. Insufficient scratch fails closed.

## What the existing firmware requires

The checked-in C application (`firmware/components/FileHandler`) mounts
`storage` at `/littlefs` with `format_if_mount_failed=true`, queries total/used
size, enumerates the root, and uses open/read/write/seek/truncate/close, stat
and unlink. `PersistentStorage/DiagnosticLog.cpp` also seeks, overwrites and
flushes records. The ESP-IDF wrapper implements VFS descriptors, locks,
rename and fsync. Its partition backend translates littlefs operations to
`esp_partition_read/write/erase_range`; sync is a no-op for that backend.
Automatic formatting on failure is destructive and deliberately not copied.

The checked-in C configuration uses littlefs **2.10** / disk 2.1, 4096-byte
blocks, 128-byte read/program units, 512-byte cache, 128-byte lookahead and
512 block cycles (`firmware/sdkconfig`, `esp_littlefs.c`, `lfs.h`). It enables
mtime attributes and configures object-name length 64. `partitions.csv`
defines `storage` at `0x262000`, size `0x19e000` (414 blocks); C config uses
block-count autodetection. Those settings are observations of the current
worktree, not a promise about deployed devices.

The Rust firmware (`firmware-rust/muezzin`) currently uses `littlefs2` 0.8.1
and `FilesystemMut`, with separate `storage`, `state`, and `logs` mounts.
Its partition table instead places `storage` at `0x260000` with 352 blocks,
and `logs` and `state` at `0x3c0000` and `0x3e0000`, 32 blocks each. Its
flash device rejects encrypted partitions, validates the labels/types/sizes,
and uses 4096-byte blocks, 128-byte read/program/cache units and 512 cycles
(the actual littlefs2 lookahead associated type is `U16`; the separate
`STORAGE_LOOKAHEAD_SIZE` constant is 128). It borrows shared flash via
`RefCell`. These distinct layouts cannot be treated as interchangeable: a
deployment needs an explicit migration/partition strategy, not hardcoded
offsets from the other firmware.

Rust asset reads need stat and chunked offset reads. Persistent state and
diagnostic log additionally use staged files, rename, delete, seek/write,
truncate and sync/close semantics. The crate adapters are not replacements for
`FilesystemMut`, an ESP HAL driver, an ESP-IDF VFS, or a production mount.

## Remaining blockers before writable firmware use

* Broaden recovery, relocation, error handling and power-cut coverage beyond
  currently supported cases; unsupported topologies still fail closed.
* Define firmware-specific VFS, locking, clock or nonce policy, mtime behavior,
  OOM handling and exact space-reporting semantics before production use.
* Integrate and validate actual ESP flash/partition callbacks, shared flash
  arbitration, boot/OTA policy, error mapping, and partition migration. Test
  on target hardware, including power interruption and flash failures.
* Establish broader C 2.10 compatibility with existing images, attributes and
  recovery states. The checked-in fixture is C 2.9.3 at 512-byte blocks; the
  optional test below also reads a simple C 2.10 image at C firmware geometry.
  Neither is certification of VFS behavior or physical flash safety.

## Optional C firmware-geometry read test

The ignored `reads_c_firmware_geometry_image` test uses a locally compiled
`tests/c_oracle.c` against the existing firmware's C littlefs sources. It
formats an in-memory device, creates a 10,000-byte `/dir/data`, and verifies
offset reads without changing the image. From a Visual Studio
Developer PowerShell in this crate, set `$source` to the firmware's
`managed_components\joltwallet__littlefs\src\littlefs` directory, then run:

```powershell
New-Item -ItemType Directory -Force target\firmware-oracle | Out-Null
Push-Location target\firmware-oracle
cl /nologo /std:c11 /DLFS_NO_DEBUG /DLFS_NO_WARN /DLFS_NO_ERROR /DORACLE_BLOCK_SIZE=4096 /DORACLE_BLOCK_COUNT=414 /DORACLE_IO_SIZE=128 /DORACLE_CACHE_SIZE=512 /DORACLE_LOOKAHEAD_SIZE=128 /DORACLE_BLOCK_CYCLES=512 /DORACLE_FILE_SIZE=10000 /I"$source" ..\..\tests\c_oracle.c "$source\lfs.c" "$source\lfs_util.c" /Fe:firmware-oracle.exe
Pop-Location
$env:MUEZZIN_C_FIRMWARE_ORACLE = (Resolve-Path target\firmware-oracle\firmware-oracle.exe).Path
cargo test --test firmware -- --ignored
```

This is a simple core littlefs test, not the ESP-IDF VFS or mtime feature.
The source directory is external to this crate and is read only.
