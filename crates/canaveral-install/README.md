# Canaveral service installer

This crate installs the running daemon executable as a launchd job on Apple silicon macOS or a systemd unit on Linux. It provisions an unprivileged user and dedicated primary group, records ownership, and reconciles interrupted changes. The daemon CLI integration is described in [INTEGRATION.md](INTEGRATION.md).

A same-version install verifies or repairs the service. An upgrade checks the running daemon and loopback API before committing. A failed upgrade restores the previous executable and service definition.

Upgrades compare the state formats of both releases: the SQLite schema, the Raft log format and the snapshot format. By default, all three must match and be known. `--allow-state-format-change` permits a change. The installer then copies the stopped state into its root-only asset directory before the new release starts. If the upgrade rolls back, it restores that copy before the previous release starts, so the previous release never opens state it cannot read. Writes the new release accepted after the copy are discarded by that rollback. The copy needs free space equal to the state's size, and a failed copy leaves the old release in place. A successful upgrade deletes the copy.

The daemon keeps SQLite and its sidecars in the private `store/` subdirectory of the state directory. Uninstall keeps state and its account. Run `uninstall --purge` to remove state after confirming the installation name from the live daemon, or `uninstall --purge-all-state-without-confirmation` to remove it without prompting. The lock directory and its mode-0600 file remain to coordinate subsequent installer invocations.

Run the portable installer tests with `cargo test -p canaveral-install --locked`. The [native trial](TRIAL.md) checks service startup, OS account provisioning, privileges, logging, rollback and power-loss recovery on disposable machines.

## Invariants

The installer runs as root. Three invariants govern every change to it.

**I. Root never resolves a path that a less privileged party can influence.** Every filesystem action as root opens the host root once and walks one component at a time with `openat(O_NOFOLLOW | O_DIRECTORY)`. Each directory descriptor is verified before use: a directory owned by root, not writable by group or others, and on macOS without an ACL entry that grants write access. The final action is relative to that verified parent descriptor. Nothing is reopened by name after it was checked. On Linux, a POSIX ACL that grants write access sets the group mode bits, so the mode check covers it. Recursive removal and the state copy are one descriptor-relative walk. It never follows symlinks, opens each child from its parent's descriptor (with `openat2` and `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV` on Linux where available), and checks the mount of every descriptor it traverses. The candidate's state formats are compiled in, so the installer never executes the image it installs. The image is read once from a descriptor verified to be the running executable.

**II. At every instant, what boot would start is one consistent release.** The service definition is what boot starts. Before the executable changes, the installer removes the definition durably, which suspends boot activation. It writes the new executable, then the definition last. Boot therefore starts nothing, the previous release with its state, or the new release. A rollback that restores migrated state removes the definition first and writes the previous definition only after the state is back.

**III. Every interruption point leaves a state from which a retry converges.** The journal records each phase before its effects. Every step is idempotent or recognises its own partial result. The fixture tests inject an interruption after every effect of install, upgrade, migrating upgrade, rollback, uninstall and purge. After each one, they check invariant II, rerun the operation and compare the result with an uninterrupted run. Separate tests interrupt `useradd` and `dsimport` midway.

### Root-side operations

| Operation | Resolution |
| --- | --- |
| `entry`, `read`, `link_target`, `setup_file` | `statat`, `openat(O_NOFOLLOW)` or `readlinkat` on the verified parent descriptor. File type, owner and mode are checked with `fstat` on the opened descriptor. |
| `atomic_write` | Scratch file created with `openat(O_CREAT \| O_EXCL \| O_NOFOLLOW)` in the verified parent, then `fchown`, `fchmod`, `fsync` (`F_FULLFSYNC` on macOS), `renameat` within the same descriptor and `fsync` of the directory. |
| `create_directory`, `create_link`, `remove_file`, non-recursive `remove_directory` | `mkdirat`, `symlinkat` or `unlinkat` on the verified parent, then `fsync` of the parent. |
| `set_directory` | `openat(O_DIRECTORY \| O_NOFOLLOW)` on the verified parent, then `fchmod`, `fchown` and `fsync` on that descriptor. |
| `children` | The directory itself is opened and verified like an ancestor, then read through its descriptor. |
| `lock` | `mkdirat` in the verified parent. The lock directory and `lock` file are opened without following symlinks and verified on their descriptors before `flock`. |
| Recursive `remove_directory` (purge, logs, assets) | One walk with `openat`/`openat2`, `fdopendir` and `unlinkat`. Each traversed descriptor must be on the starting directory's mount, and depth is bounded. |
| `copy_tree` (state backup and restore) | The same walk. Copies are created with `mkdirat` and `openat(O_CREAT \| O_EXCL \| O_NOFOLLOW)`, symlinks are copied as symlinks, and owners and modes come from `fstat` on the source descriptors. Sockets, FIFOs and devices are skipped. |
| `preflight` | `fstatvfs` on verified descriptors for `/usr` and `/usr/lib`. |
| `source_image` | Linux opens `/proc/self/exe`, which procfs resolves to the mapped image itself. macOS asks the kernel for the vnode mapped at the installer's own code, opens the kernel's name for it without following a final symlink, and accepts the descriptor only if its device and inode match. Both refuse an image that others can write. |
| Candidate state format | Compiled into the daemon and passed to the installer. Nothing is executed. |
| Installed state format, local status | The installed executable runs as the service account. The child drops privileges before it resolves the root-owned path. |
| Service and account commands | Fixed absolute paths of system tools under root-owned directories. `dsimport` reads its import document from the root-only asset directory. `launchctl bootstrap` and systemd read the definition from a root-owned directory. |

## Interruption points

A retry is the same command again: `install` for an interrupted install, upgrade or rollback, and `uninstall` with the same mode for removal. Boot shows what the machine starts if power returns at that point.

After a state-format upgrade saves its backup, keep-state uninstall refuses while the backup is needed for rollback. This also applies if install repeatedly fails in `Prepare` before the new release starts. Correct the reported failure and rerun install to preserve state. If install cannot proceed, purge is the only supported removal mode and deletes both state and its backup.

| Operation | Interrupted | State left | Boot starts | A retry |
| --- | --- | --- | --- | --- |
| Install | Lock, owner marker or first journal written | No installation, or a journal with no operation | Nothing | Recovers scratch files in owned directories and continues |
| Install | Assets staged, journal `prepare` | Rollback assets partly written | Nothing | Restages the verified copies |
| Install | Group created, user not | Group record only | Nothing | Verifies the group and creates the user |
| Install | Inside `useradd`, after passwd and before shadow | Marked passwd line without shadow | Nothing | Recognises the marked record, deletes it with `userdel` and creates the user again |
| Install | Inside `dsimport` | User or group record without its attributes | Nothing | Recognises the record from the journaled import document, deletes it and imports again. Without the document it is refused as foreign |
| Install | Directories, config or executable written | Files without a definition | Nothing | Rewrites what differs |
| Install | Definition written, journal still `prepare` | Complete files | The new release | Repeats `prepare` without changes, then starts |
| Install | `start`: enabled or started, health pending | Service running or loaded | The new release | Starts and checks health. A failed first activation removes the service and keeps state |
| Install | Committed, asset cleanup pending | Unused assets | The new release | Finishes cleanup, then verifies |
| Upgrade | Journal `prepare`, service stopped | Old files | The old release | Repeats `prepare` |
| Upgrade | Definition removed, executable old or new | No definition | Nothing | Writes the new executable and definition |
| Upgrade | New definition written, journal still `prepare` | New files | The new release | Repeats `prepare`, then starts |
| Upgrade | `start` or health check | New release running | The new release | Checks health, then commits or rolls back |
| Migrating upgrade | Copying state into the backup | Partial copy, state unchanged | The old release | Deletes the partial copy and copies again |
| Migrating upgrade | Backup journaled as saved | Complete copy | The old release | Continues as an upgrade |
| Migrating upgrade | After the new release started | State possibly migrated | The new release | Checks health, then commits or rolls back. Ordinary uninstall refuses until install resolves it |
| Rollback | Journal `restore`, definition removed | New executable, no definition | Nothing | Stops the service and restores |
| Rollback | Restoring state | State partly removed or copied | Nothing | Removes the state and copies the backup again |
| Rollback | State restored and journaled | Restored state | Nothing | Does not restore again, so writes after a later boot are kept |
| Rollback | Previous executable or definition written | Previous files | The previous release, or nothing until the definition is written | Repeats the restore of files, then starts the previous release |
| Rollback | `restore_start` | Previous release running | The previous release | Starts, checks health and reports the rollback |
| Uninstall | Journal `remove`, service stopped or disabled | Files present | The installed release until the definition is removed | Continues the removal |
| Uninstall | Definition removed | Executable, assets | Nothing | Removes the executable, logs and assets, then marks the journal inactive |
| Purge | Any uninstall step | As above | As above | Continues |
| Purge | Deleting state | State partly deleted | Nothing | Walks the state again from the top |
| Purge | User deleted, group not | Group record only | Nothing | Deletes the group |
| Purge | Journal deleted, owner marker left | Owner marker only | Nothing | Releases the marker |

The fake root models each removal walk as one step and each copied entry as one step. The native walks are restartable: removal skips entries that have already gone, and a copy starts again from an empty destination.
