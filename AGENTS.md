# Agent workflow

Read this before changing the crate. It covers how one or more agents port
littlefs C v2.9 behavior here. The C reference is
`tests/c_oracle/littlefs/lfs.c`; [docs/parity.md](docs/parity.md) lists only
the remaining work. Remove an item there when you finish it.

## Rules

- This crate is its own Git repository. Don't edit files of an enclosing
  repository.
- Don't push unless the user asks.
- Don't delete branches or worktrees you didn't create. Leave `deepseek-*`
  branches alone.
- Fail closed: refuse an operation rather than risk corrupting the filesystem.
- Never commit build output (`.obj`, `.exe`).
- Edit files with your file-editing tool (`apply_patch`, or create/edit), not
  with shell redirection.
- End commit messages with
  `Co-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>`.

## Worktrees

Each agent works on its own branch in its own worktree, next to the crate:

```powershell
git worktree add -b <round>/<item> ..\littlefs-worktrees\<round>-<item> main
```

Commit small milestones, so an interrupted agent (for example by a usage quota)
loses little.

## Validation

Running tests costs far more than compiling them; the C compatibility suite
takes over a minute. While developing:

- Use `cargo check --all-features` for compile errors.
- Run only the tests you're working on, for example
  `cargo test --all-features --test c_compatibility <name filter>`.
- Run the full list below once, right before integrating. Other agents share
  the machine.
- Keep each worktree's own `target`; a shared one makes agents wait on Cargo's
  lock, and there are no dependencies to reuse.

Run all of these before integrating, and again on main after merging:

```powershell
cargo fmt -- --check
.\scripts\build-oracles.ps1
cargo test
cargo test --all-features
cargo test --no-default-features --features no-alloc
cargo build --no-default-features --features no-alloc --example no_alloc --target riscv32imac-unknown-none-elf
```

Add interruption tests (erase, program, torn program, sync) and C
interoperability tests for behavior that writes to disk.

## C oracles

Don't compile the oracles by hand. `scripts\build-oracles.ps1` (Windows, MSVC)
rebuilds an oracle only when its flags or sources change, caches it under
`%LOCALAPPDATA%\littlefs-rust-oracles`, and sets its environment variable in
the current PowerShell session. Run it in the same command as `cargo test`.
A new oracle belongs in the script's list.

The opt-in tests are `#[ignore]`d:

```powershell
.\scripts\build-oracles.ps1
cargo test --all-features --test lifecycle --test c_modes --test c_multiversion -- --ignored
cargo test --all-features --test legacy -- --ignored --skip v1_file_reads_match_upstream_v1

# Uses LFS_C_ORACLE with a different protocol; rerun the script without the switch afterwards.
.\scripts\build-oracles.ps1 -Differential
cargo test --all-features --test c_differential -- --ignored
```

Two oracles need external sources and are not in the script: the v1.7 file-data
oracle (`LFS_C_V1_DATA`) and the firmware oracle
(`MUEZZIN_C_FIRMWARE_ORACLE`, see
[docs/firmware-integration.md](docs/firmware-integration.md)). Report them as
not run if you didn't run them.

## Integrating into main

Only one agent merges at a time, guarded by a lock directory beside the
worktrees (`..\littlefs-worktrees\.integration-lock`, as seen from the crate).

1. Create it with `New-Item -ItemType Directory <lock> -ErrorAction Stop`. If it
   exists, wait and retry. Never remove another agent's lock; report a lock
   that looks abandoned to the coordinator.
2. Merge main into your branch and validate.
3. Confirm the main checkout is clean, then
   `git merge --no-ff <branch>` there with the message
   `Merge <round> <item>: <summary>`.
4. Validate on main. On failure, undo only your own merge.
5. Remove your lock, including when a step failed.

## Dependencies

If you need another agent's work, first finish and integrate everything that
doesn't. Then look for its `Merge <round> <item>` commit on main. If it's
missing, report `BLOCKED on <item>: <what you need>` and stop; the coordinator
resumes you.

Unfinished work in your own item is not a blocker.

## Final report

Report `INTEGRATED <hashes>` or `BLOCKED <reason>`, then what remains and which
checks you didn't run. "Merged to your branch" and "merged to main" are
different; say which.

## Coordinator checklist

- Before assigning code changes, confirm the agents have a file-editing tool.
  Agents on some models have none and stop immediately.
- State each item's dependencies in its prompt, and resume blocked agents when
  the dependency reaches main.
- Check reports against `git log` on main.
- After the last merge, run the validation and opt-in oracle tests yourself
  before reporting results.
