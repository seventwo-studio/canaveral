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

In the directory containing the verified release executable, set these variables for the platform under test.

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
./canaverald --version
sudo ./canaverald install
sudo cmp ./canaverald "$installed"
sudo ls -ld "$installed" "$definition" "$state" "$runtime" "$ledger"
sudo ls -l "$state/operator-setup.token"
curl --silent --show-error --output /dev/null --write-out '%{http_code}\n' \
  http://127.0.0.1:8080/api/v1/installation
```

The installer should print the setup file path. Expect a private state directory and a mode-0600 setup file owned by the service account. The installed binary and service definition should be owned by root. The unauthenticated API request should return 401.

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
sudo ./canaverald setup --credential-file "$state/operator-setup.token" --display-name "Trial operator"
```

Sign in as the resulting account using `./canaverald login ACCOUNT_UUID` and check `./canaverald status`. After the daemon processes redemption, verify that the setup file disappears and a second install omits the setup file path. Inspect the unit's journal on Linux with `sudo journalctl -u canaveral-core.service --no-pager`, or the macOS unified log with `sudo log show --last 1h --predicate 'process == "canaverald"'`. Record the result without exporting any credential or password.

## Upgrade, rollback and recovery

Prepare two additional trial executables. Use a newer working release as `./canaverald-next`. Build `./canaverald-unready` from the same installer integration with a still higher Cargo package version and a deliberate early error in the `Serve::run` entry point. Keep the unready build outside release distribution.

```sh
sudo ./canaverald-next install
sudo cmp ./canaverald-next "$installed"
./canaverald status

sudo ./canaverald-unready install
sudo cmp ./canaverald-next "$installed"
./canaverald status
```

Expect the first upgrade to preserve the account, installation and acknowledged state. Expect the unready upgrade to exit nonzero and report restoration of the previous service. Recheck the service manager after both runs. The rollback restores the binary and service definition. Run this trial only with releases that can both read the existing database schema.

For a real interruption test, take a fresh snapshot, start an installation and interrupt it before completion by powering off the test machine. After reboot, run the same installer again. Check the service, account, API and setup handoff using the commands above. Repeat from a snapshot with the interruption during an upgrade.

## Remove

Use the external executable for both commands. Ordinary uninstall leaves the database, account and configuration in place so the same version can be reinstalled.

```sh
sudo ./canaverald-next uninstall
sudo test ! -e "$installed"
sudo test ! -e "$definition"
sudo test -d "$state"
sudo ./canaverald-next install
```

Recheck the same installation ID with `./canaverald status`. Run the typed purge and enter the current installation name shown by the prompt.

```sh
sudo ./canaverald-next uninstall --purge
```

For unattended cleanup of this disposable trial, or when the name cannot be read from a live service, use the explicit override instead.

```sh
sudo ./canaverald-next uninstall --purge --yes-delete-all-state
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

## Privileges and platform checks

Linux uses `useradd` with a locked password, a non-login shell, no home, and the system's existing nobody primary group. The unit grants no capabilities, uses a private temporary directory and limits writable system paths and address families. State directories use mode 0700.

macOS imports a single hidden Open Directory record with a preselected unused UID, an ownership UUID, no login shell or home, and the built-in daemon primary group. launchd drops to that account and applies a private umask. Dedicated group creation would add a second database mutation to recover. The service uses private directories on both platforms. macOS inherits the standard launchd process restrictions. It has no equivalent here to the Linux filesystem namespace and capability settings.

These trials establish whether the local account database and service manager accept the definitions, whether a cold boot preserves the setup handoff, and whether the native service actually runs with its intended permissions. If account provisioning fails on a Mac, use foreground `canaverald serve` under a non-root account while investigating the Directory Services failure. The system service requires its dedicated account.

The host role currently reports inventory. Future Linux virtualisation will need access to `/dev/kvm`, which the unit deliberately hides. Apple virtualisation will need an appropriately signed and entitled executable. A separately managed helper can own only those privileges and expose a constrained local interface. The API process can keep its current account and sandbox.
