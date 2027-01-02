# Remaining work for littlefs C v2.9 parity

Only open work is listed here. Remove an item when it is finished and tested.
The reference is `tests/c_oracle/littlefs/lfs.c`.

This list reflects main as of the split-directory handle opens. It comes from the previous parity
inventory and porting reports, not a line-by-line audit of `lfs.c`, so it may
be incomplete.

## Relocation and splitting

1. **Recover from a failed multi-commit split or relocation.**
   `resolve_relocation_after_remount` checks only one candidate relocation. It
   does not resolve splits or several uncertain changes, rebind open handles or
   allow a retry. Items 2, 7 and 10 depend partly on this.
2. **Relocate when a failed active append needs it** during directory removal,
   removal that empties a non-head segment, `mkdir` with a split parent, and
   cross-pair or replacement rename.
3. **Unsupported topologies:** some predecessor relocations and commits, and
   layouts treated as ambiguous.
4. **Automatic handling does not cover every write.** Mounted creation, sync,
   attribute and path operations split full segments, but standalone
   `HandleTracker` handles and low-level `File` and `attributes` writes fail
   with `NoSpace` instead. Some low-level APIs need caller-supplied references
   and reserved blocks. Standalone CTZ writes, explicit split primitives and
   custom allocators that do not opt in do not retry bad blocks.
5. **Wear relocation is disabled during lifecycle admin and recovery
   operations.**

## Open files and directories

6. **Automatic handle tracking.** `FileHandle`, `DirectFileHandle`,
   `ReadFileHandle` and standalone `DirCursor` must be registered explicitly,
   or access serialized by the caller.
7. **Same-handle retry** after failures during relocation or other
   identity-changing commits, and in some file conversion states.
8. **Write-error behavior:** error timing and file position match C only in the
   tested cases.
9. **Handle semantics differ from C:** `FileHandle` buffers the whole file, and
   an unregistered `DirectFileHandle` publishes each write immediately.

## Recovery, growth and migration

10. **Half-orphan repair that needs splitting or relocation.**
    `RecoveryFilesystemTraversal` exists, but does not make this safe by itself.
11. **Growth that needs relocation.** Growth also fails when the old geometry
    has too few usable blocks (not compared with C), and `no-alloc` builds only
    compact the same pair.
12. **Migration free space.** Extra output segments need two free blocks each;
    this is not proven to be C's minimum.
13. **Migration layouts.** Cyclic or multiply referenced directories and
    metadata/data overlap are rejected. Check which of these C migrates
    correctly and port those.

## Verification

- Broader C comparison: corrupted and torn commits, bad-block recovery, power
  loss, longer operation sequences, callback order and error codes.
- More device geometries.
- Disk v2.0: no rejected operation is currently recorded, but operations have
  not been compared exhaustively.
- The v1.7 file-data oracle (`LFS_C_V1_DATA`), which needs external sources.
- Testing on real hardware.

## Decide: stricter than C on purpose

Treat these as gaps only if exact C behavior is required.

- Conflicting parent references are rejected. C reports success and leaves a
  half-orphan.
- A half-orphan whose repair would change global state is rejected. C reports
  success and leaves that state set.
- Migrating a directory referenced twice is rejected. In C's result, removing
  one name leaves the other's file blocks open to reuse.
- Uncertain identity-changing commits require a remount.
- Relocation walks are bounded by the filesystem size.
- Disk v2.0 appends compact when the erased tail is not clean.
- Mounting needs a known physical block count and caller-provided buffers.

## Optional, only for C interface compatibility

- C block-device callback ABI.
- C lock callbacks (`LFS_THREADSAFE`).

## Out of scope

- Garbage collection beyond same-pair compaction (an optimization).
- Removing write code at compile time for read-only builds.
