# Native service installation trial

Run this trial on an Apple silicon Mac or a Linux machine booted with systemd. Use a disposable machine or snapshot. The final purge permanently deletes this installation's database and configuration. Keep a verified copy of the release executable outside the installed directory so the command is still available after uninstall. Run commands from a terminal and keep the setup credential file private.

Before starting, record the OS version, architecture and candidate release version. Use an unused loopback port 8080. If the machine already runs release 0.9, record its service status and configuration checksum before the trial and compare them afterward.

| Item | Apple silicon macOS | Linux with systemd |
| --- | --- | --- |
| Service | `system/com.canaveral.core` | `canaveral-core.service` |
| Account | `_canaveral_core` | `canaveral-core` |
| Binary | `/Library/Application Support/Canaveral Core/canaverald` | `/usr/lib/canaveral-core/canaverald` |
| Definition | `/Library/LaunchDaemons/com.canaveral.core.plist` | `/etc/systemd/system/canaveral-core.service` |
| State | `/Library/Application Support/Canaveral Core/state` | `/var/lib/canaveral-core` |
| Runtime | `/Library/Application Support/Canaveral Core/runtime` | `/run/canaveral-core` |

## Install and inspect

In the directory containing both verified executables, `canaverald` and `canaveral`, set these variables for the platform under test.

**macOS**

```sh
account=_canaveral_core
base='/Library/Application Support/Canaveral Core'
state="$base/state"
runtime="$base/runtime"
installed="$base/canaverald"
definition=/Library/LaunchDaemons/com.canaveral.core.plist
ledger='/Library/Application Support/.canaveral-core-install.json'
```

**Linux**

```sh
account=canaveral-core
state=/var/lib/canaveral-core
runtime=/run/canaveral-core
installed=/usr/lib/canaveral-core/canaverald
definition=/etc/systemd/system/canaveral-core.service
ledger=/var/lib/.canaveral-core-install.json
```

Run these commands on either platform.

```sh
./canaverald --version --verbose
./canaverald --state-format-version
sudo ./canaverald install
sudo cmp ./canaverald "$installed"
sudo ls -ld "$installed" "$definition" "$state" "$runtime" "$ledger"
sudo ls -ld "$state/store"
sudo ls -l "$state/store/state.sqlite3" "$state/operator-setup.token"
curl --silent --show-error --output /dev/null --write-out '%{http_code}\n' \
  http://127.0.0.1:8080/api/v1/installation
```

The installer should print the setup file path. Expect a private state directory, a mode-0700 `store/` directory, and a mode-0600 setup file owned by the service account. The installed binary and service definition should be owned by root. The unauthenticated API request should return 401.

Confirm the daemon account cannot write the binary.

```sh
! sudo -u "$account" test -w "$installed"
```

On macOS, inspect the job and process.

```sh
sudo plutil -lint "$definition"
sudo launchctl print system/com.canaveral.core
id "$account"
ps -U "$account" -o pid,user,group,command
sudo lsof -nP -iTCP:8080 -sTCP:LISTEN
sudo -u "$account" "$installed" status --local --system \
  --state-dir "$state" --runtime-dir "$runtime" --output json
```

On Linux, inspect the unit and process.

```sh
sudo systemd-analyze verify "$definition"
systemctl is-enabled canaveral-core.service
systemctl is-active canaveral-core.service
id "$account"
ps -U "$account" -o pid,user,group,command
sudo ss -ltnp 'sport = :8080'
sudo runuser -u "$account" -- "$installed" status --local --system \
  --state-dir "$state" --runtime-dir "$runtime" --output json
```

Confirm that the job PID belongs to the dedicated account, the API listens on `127.0.0.1:8080`, and the local status reports `daemonRunning` and `raftRunning` as true. Record the PID, run `sudo ./canaverald install` again, and confirm the PID stays the same. Reboot before consuming the credential, rerun the status checks, and confirm the setup file is still available.

Redeem the credential with the CLI reading the file directly.

```sh
sudo ./canaveral setup --credential-file "$state/operator-setup.token" --display-name "Trial operator"
```

Sign in as the resulting account using `./canaveral login ACCOUNT_UUID` and check `./canaveral status`. After the daemon processes redemption, verify that the setup file disappears and a second install omits the setup file path.

Look for the daemon startup event in the service logs. On macOS, confirm the account owns the mode-0700 log directory and launchd reports both configured paths.

```sh
# macOS
sudo ls -ld "$base/logs"
sudo ls -l "$base/logs/stdout.log" "$base/logs/stderr.log"
sudo tail -n 25 "$base/logs/stderr.log"

# Linux
sudo journalctl -u canaveral-core.service --no-pager -n 25
```

Record the result without exporting any credential or password.

## Upgrade, rollback and recovery

Prepare two additional trial executables. Use a newer working release as `./canaverald-next`. Build `./canaverald-unready` from the same installer integration with a still higher Cargo package version and a deliberate early error in the `Serve::run` entry point. Keep the unready build outside release distribution.

```sh
sudo ./canaverald-next install
sudo cmp ./canaverald-next "$installed"
./canaveral status

sudo ./canaverald-unready install
sudo cmp ./canaverald-next "$installed"
./canaveral status
```

Expect the first upgrade to preserve the account, installation and acknowledged state. Expect the unready upgrade to exit nonzero and report restoration of the previous service. Recheck the service manager after both runs.

Rollback restores the binary and service definition. For the rollback above, confirm all three binaries report the same line with `--state-format-version`. The line names the SQLite schema, the Raft log format and the snapshot format.

To test the compatibility gate, prepare a fourth higher-version binary that reports a different format as `./canaverald-format-change`. Run the following against the working installation.

```sh
./canaverald-next --state-format-version
./canaverald-format-change --state-format-version
sudo ./canaverald-format-change install
sudo cmp ./canaverald-next "$installed"
./canaveral status
```

Expect refusal and the same running PID. Then test a rollback across a format change. Build `./canaverald-format-unready` with a still higher version, the changed format, a migration that commits on startup and a deliberate early error after it. Record the database checksum and run the opted-in upgrade.

```sh
sudo shasum -a 256 "$state/store/state.sqlite3"
sudo ./canaverald-format-unready install --allow-state-format-change
sudo cmp ./canaverald-next "$installed"
sudo shasum -a 256 "$state/store/state.sqlite3"
./canaveral status
```

Expect the restoration report, the earlier checksum and a healthy service. The state backup under the asset directory should be gone. Repeat from a snapshot and power off the machine while the failing release runs, then again during the restoration. After each reboot, confirm that the service is either absent or the previous release with readable state, rerun the same install command and check the same results.

For a real interruption test, take a fresh snapshot, start an installation and interrupt it before completion by powering off the test machine. After reboot, and before rerunning anything, record whether the service started and which binary it runs. It must be absent or one complete release: the definition never starts a binary from another release. Then run the same installer again. Check the service, account, API and setup handoff using the commands above. Repeat from a snapshot with the interruption during an upgrade. The [interruption table](README.md#interruption-points) lists the expected state at each point.

Check the source image pinning. Copy the release executable into a directory writable by a second, unprivileged account. Start `sudo ./canaverald install` from there, and replace the file from the second account while the installer runs. The installer must either install the image it was started from or refuse with an ownership error. It must never install the replacement.

On macOS, add a granting ACL to a test copy of an installation path's parent, for example with `sudo chmod +a "everyone allow add_file" "$base"`. Expect `install` and `uninstall` to refuse with an ownership error and change nothing. Remove the entry with `sudo chmod -a "everyone allow add_file" "$base"`.

## Remove

Use the external executable for both commands. Ordinary uninstall leaves the database, account and configuration in place so the same version can be reinstalled.

```sh
sudo ./canaverald-next uninstall
sudo test ! -e "$installed"
sudo test ! -e "$definition"
sudo test -f "$state/store/state.sqlite3"
sudo ./canaverald-next install
```

Recheck the same installation ID with `./canaveral status`. Run the typed purge and enter the current installation name shown by the prompt.

```sh
sudo ./canaverald-next uninstall --purge
```

For unattended cleanup of this disposable trial, or when the name cannot be read from a live service, use the explicit override instead.

```sh
sudo ./canaverald-next uninstall --purge-all-state-without-confirmation
```

Confirm removal.

```sh
sudo test ! -e "$state"
sudo test ! -e "$runtime"
sudo test ! -e "$installed"
sudo test ! -e "$definition"
sudo test ! -e "$ledger"
sudo test ! -L "$ledger.owner"
! id "$account"
```

On Linux run `systemctl status canaveral-core.service`. On macOS run `sudo launchctl print system/com.canaveral.core`. The service should be absent. Compare any existing 0.9 installation against the pre-trial observations.

The private lock directory is a permanent coordination point so simultaneous invocations keep locking the same file. On a disposable trial machine, remove it only after confirming all installer invocations have exited.

```sh
sudo rm "${ledger%/*}/.canaveral-core-installer-lock/lock"
sudo rmdir "${ledger%/*}/.canaveral-core-installer-lock"
```

## Refusal cases

Use a fresh disposable snapshot for each case. Record the reserved paths, service status and service account records before each attempt. A refusal should leave them unchanged and create no journal, binary or new account.

Create a foreign service definition and leave it unloaded. Expect an ownership error and a byte-for-byte match after the install attempt.

```sh
printf '%s\n' '# foreign test definition' > foreign-definition
sudo test ! -e "$definition"
sudo install -m 0644 foreign-definition "$definition"
sudo ./canaverald install
sudo cmp foreign-definition "$definition"
sudo test ! -e "$ledger"
sudo test ! -e "$installed"
sudo rm "$definition"
rm foreign-definition
```

On an empty system, create a colliding account through the platform's account tools. On macOS, create an intentionally incomplete Open Directory record. On Linux, create a locked system user without its own group.

```sh
# macOS
sudo dscl /Local/Default -create "/Users/$account"
sudo ./canaverald install
sudo dscl /Local/Default -read "/Users/$account"
sudo dscl /Local/Default -delete "/Users/$account"

# Linux
sudo useradd --system --no-create-home --no-user-group --gid "$(id -g nobody)" \
  --shell /usr/sbin/nologin "$account"
getent passwd "$account" > foreign-account
sudo ./canaverald install
getent passwd "$account" | cmp foreign-account -
sudo userdel "$account"
rm foreign-account
```

Expect an ownership error and no installed service in either case.

On Linux, test a read-only `/usr` in a private mount namespace while the test machine runs systemd. The mount vanishes when the shell exits.

```sh
sudo unshare --mount --propagation private /bin/sh -eu -c '
  mount --bind /usr /usr
  mount -o remount,bind,ro /usr
  ! ./canaverald install
  test ! -e /var/lib/.canaveral-core-install.json
  test ! -e /etc/systemd/system/canaveral-core.service
  ! getent passwd canaveral-core
'
```

Repeat on a separate Linux test machine booted with a non-systemd init. Run `sudo ./canaverald install` and the same absence checks. Both cases should report the unsupported host or filesystem before creating resources.

## Privileges and platform checks

Linux uses `useradd` with a locked password, a non-login shell, no home, and an installer-owned primary group. The unit grants no capabilities, uses a private temporary directory and limits writable system paths and address families. State directories use mode 0700.

macOS imports a hidden Open Directory user with a preselected unused UID, an ownership UUID, and no login shell or home. Its dedicated primary group has its own ownership UUID. The installer journals both records so it can recover the group if user creation is interrupted. launchd runs the job as that account, applies a private umask and writes its process logs to the dedicated log directory.

The automated fixture runs the installed daemon with the generated service arguments against a temporary root and an ephemeral loopback port. These trials establish whether the local account database and service manager accept the definitions, whether a cold boot preserves the setup handoff, and whether the native service actually runs with its intended permissions. If account provisioning fails on a Mac, use foreground `canaverald serve` under a non-root account while investigating the Directory Services failure. The system service requires its dedicated account.

The host role currently reports inventory. Future Linux virtualisation will need access to `/dev/kvm`, which the unit deliberately hides. Apple virtualisation will need an appropriately signed and entitled executable. A separately managed helper can own only those privileges and expose a constrained local interface. The API process can keep its current account and sandbox.
