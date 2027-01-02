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
   allow a retry. Items 2, 6 and 9 depend partly on this.
2. **Relocate when a failed active append needs it** during directory removal,
   removal that empties a non-head segment, `mkdir` with a split parent, and
   cross-pair or replacement rename.
3. **Unsupported topologies:** some predecessor relocations and commits, and
   layouts treated as ambiguous.
4. **Low-level APIs lack automatic splitting and bad-block retry.** Standalone
   `HandleTracker` handles and low-level `File` and `attributes` writes fail
   with `NoSpace` instead of splitting. Standalone CTZ writes, explicit split
   primitives and custom allocators that do not opt in do not retry bad blocks.
   The mounted API is not affected by the splitting gap.

## Open files and directories

5. **Automatic handle tracking.** `FileHandle`, `DirectFileHandle`,
   `ReadFileHandle` and standalone `DirCursor` must be registered explicitly,
   or access serialized by the caller.
6. **Same-handle retry** after failures during relocation or other
   identity-changing commits, and in some file conversion states.
7. **Write errors.** A full disk during an `AppendManagedFile` data write or
   truncate matches C, and a failed data flush during sync leaves the handle
   errored with its data intact. Still open:
   - `NoSpace` while publishing metadata during sync of either managed handle
     poisons the mount, as does `NoSpace` for a `FileHandle`'s buffered data.
     C stays usable.
   - After a failed overwrite or gap write, `truncate` returns `Unsupported`
     until another write succeeds.
   - Other errors match C's timing and file position only in the tested cases.
8. **Handle semantics differ from C:** `FileHandle` buffers the whole file, and
   an unregistered `DirectFileHandle` publishes each write immediately.
   `AppendManagedFile` buffers consecutive appends as C does, but it copies the
   rest of the file on every overwrite call, and converts an inline file to a
   block chain on its first write.

## Recovery and growth

9. **Half-orphan repair that needs splitting or relocation.**
   `RecoveryFilesystemTraversal` exists, but does not make this safe by itself.
10. **Growth that needs relocation.** Growth also fails when the old geometry
    has too few usable blocks (not compared with C), and `no-alloc` builds only
    compact the same pair.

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
- Migrating a corrupt image in which file data overlaps metadata, or a file's
  block chain loops, is rejected.
- Uncertain identity-changing commits require a remount.
- Relocation walks are bounded by the filesystem size.
- Disk v2.0 appends compact when the erased tail is not clean.
- Mounting needs a known physical block count and caller-provided buffers.

## Optional, only for C interface compatibility

- C block-device callback ABI.
- C lock callbacks (`LFS_THREADSAFE`).

## Out of scope

- Garbage collection beyond same-pair compaction (an optimization).
- Wear relocation during recovery, growth and superblock upgrade. These are
  rare, so a skipped move only waits for the next interval. `gc` leaves due
  pairs for a mounted write.
- Removing write code at compile time for read-only builds.
