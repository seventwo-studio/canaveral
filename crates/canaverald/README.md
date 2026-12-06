# Canaveral daemon and CLI

`canaverald` serves the [foundation API](../../api/openapi.yaml), optionally
hosts the built dashboard and supervises the local node's inventory reports.
The library accepts an injected `Store`. The daemon uses durable SQLite with
single-voter Raft. It records the installation and node IDs in `identity.json`
in the state directory before serving traffic. Once that marker exists,
startup requires the matching database.

## Run locally

```sh
canaverald serve
canaverald setup --credential-file /path/printed/by/serve --display-name "Local operator"
canaverald login <account-id-from-setup>
canaverald --output json status
```

Setup and login prompt for passwords without echo. For automation, pass
`--password-file` pointing to a user-only file. Keep the newly issued setup
credentials and project keys printed by provisioning commands private. Those
commands return the credential once. `login` saves the bearer token in a
user-only file and prints the session metadata. Use `--session-file` for
separate sign-ins, such as an operator and a tenant owner. To join under an
existing account, sign in and use `setup --accept` with the invitation token.
Use `org create --self-owner` to take the initial ownership grant directly.
As an operator, use `org replace-setup <organisation-id>` while `ownerSetup`
is `pending`. The command invalidates the previous credential and prints
the new one once in `setupCredential`. As an organisation owner, pass the
pending member ID as the second argument to replace that member's setup.
A session file belongs to the exact API origin that issued it.

`org` manages organisations and pending first-owner setup. `member
--organisation UUID` manages organisation members and lists setup audit
records. Add `--project UUID` for project membership operations. `project`
and `key` manage resources in their respective parent scopes. A project
key starts with an empty allowlist unless `key create --project-read` is used.
`show` returns the version for edits and deletions. Pass it to
`update --version` or `delete --version`. Use `--limit` and `--cursor` on
list commands to page through results.

| Exit code | Meaning |
| --- | --- |
| 0 | Success |
| 2 | Invalid input, configuration or local file error |
| 3 | Authentication or access denied |
| 4 | Resource absent or cursor expired |
| 5 | Conflict or failed version precondition |
| 6 | Rate limited |
| 7 | Network or server failure |

## Configure the daemon

Settings come from one optional JSON file, environment variables and flags.
A flag wins over the matching environment variable, which wins over the file.
Use `serve --config PATH` or `CANAVERAL_CORE_CONFIG` to select the file.

| JSON field | Flag | Environment suffix after `CANAVERAL_CORE_` |
| --- | --- | --- |
| `bind` | `--bind` | `BIND` |
| `origin` | `--origin` | `ORIGIN` |
| `tls_cert` | `--tls-cert` | `TLS_CERT` |
| `tls_key` | `--tls-key` | `TLS_KEY` |
| `dashboard` | `--dashboard` | `DASHBOARD` |
| `state_dir` | `--state-dir` | `STATE_DIR` |
| `runtime_dir` | `--runtime-dir` | `RUNTIME_DIR` |
| `control` | `--control true\|false` | `CONTROL` |
| `host` | `--host true\|false` | `HOST` |
| `installation_name` | `--installation-name` | `INSTALLATION_NAME` |
| `node_name` | `--node-name` | `NODE_NAME` |
| `max_connections` | `--max-connections` | `MAX_CONNECTIONS` |
| `max_connections_per_prefix` | `--max-connections-per-prefix` | `MAX_CONNECTIONS_PER_PREFIX` |
| `max_watch_streams` | `--max-watch-streams` | `MAX_WATCH_STREAMS` |
| `max_watches_per_principal` | `--max-watches-per-principal` | `MAX_WATCHES_PER_PRINCIPAL` |
| `watch_ping_seconds` | `--watch-ping-seconds` | `WATCH_PING_SECONDS` |
| `watch_missed_pongs` | `--watch-missed-pongs` | `WATCH_MISSED_PONGS` |

Both roles default to enabled. The host collects inventory without starting
workloads and reports it using the local node identity. The control role
serves the API. With the control role disabled there is no listener. This
phase provides local role supervision on a single node.

The default listener is `http://127.0.0.1:8080`. Set both PEM paths for TLS.
A non-loopback listener requires TLS. Set `--origin` to the exact address
browsers use, including scheme and any non-default port. For HTTPS the CLI
uses an explicit PEM trust anchor from `--ca-cert` or
`CANAVERAL_CORE_CA_CERT`. The CLI's `--api` or `CANAVERAL_CORE_API` takes the
origin without the `/api/v1` path. To reach a loopback listener remotely, use
an SSH port forward.

The defaults allow up to 512 concurrent connections, 64 per IPv4 /24 or
IPv6 /64 (loopback is exempt from the prefix limit), 128 authenticated
watch streams and eight streams per account or project key. Configure the
stream limits within the connection limit. Excess watch attempts get 429
with `Retry-After`. A separate budget covers pending authentication and
refusals. The daemon pings streams every 30 seconds and closes them after
two unanswered pings by default. The HTTP listener caps headers at 64
fields and a 16 KiB read buffer and closes connections with incomplete headers
after ten seconds. API request bodies are limited to 16 KiB and five seconds.
An API request has a 15-second deadline. A 408 after a mutation was
submitted can leave its result uncertain. To retry a replayable mutation,
send the same intent and operation ID.

Sign-in and setup each admit 30 attempts per minute per source prefix.
Sign-in permits five failed verifications per account and source prefix
per minute. After 50 failed verifications across prefixes, the daemon
paces subsequent verifications for that account at one every 1.2 seconds.
Setup checks the credential before using its separate password hashing pool.

## Dashboard and installer builds

Build the dashboard first, then embed its files in the release binary.

```sh
cargo build -p canaverald --release --locked --features embedded-dashboard
```

The feature is off by default. When enabled it reads `dashboard/foundation/dist`
from the repository root, or the directory named by `CANAVERAL_DASHBOARD_DIST`.
Relative values are resolved from this crate. The build requires `index.html`
and precompresses text with gzip when that saves space. The daemon needs
only the resulting binary. `canaverald --version --verbose` reports the
embedded dashboard's SHA-256 digest when available.

Point `serve --dashboard DIR` at a trusted build directory to override the
embedded files. With neither source the daemon serves a small page linking
to the API. Extensionless navigation with `Accept: text/html` can fall back
to `index.html`. HTML is revalidated and fingerprinted assets are cached
as immutable. The API namespace uses `no-store`. The dashboard CSP permits
scripts, fonts, images and connections from its configured origin,
including the WebSocket. It permits inline style elements for the dashboard's
dialog scroll locking and disallows inline style attributes.

## Install and remove the system service

The default build includes the installer. On Apple silicon macOS or Linux
with systemd, run the verified release executable from a directory outside
the service installation.

```sh
sudo ./canaverald install
```

The installer creates the service account, starts the service on
`127.0.0.1:8080` and reports the protected setup file's path when it is
pending. Run the same command to verify or repair the installed version.
To upgrade, run `sudo ./canaverald-next install` with the newer release.
The installer checks the state-format version and restores the previous
binary and service definition if activation fails. It keeps existing
database contents and schema changes. Use `--allow-state-format-change`
only for a deliberate format change with an independently verified backup.

Choose one removal mode and run it from the external release executable.

```sh
sudo ./canaverald uninstall
sudo ./canaverald uninstall --purge
sudo ./canaverald uninstall --purge-all-state-without-confirmation
```

Ordinary uninstall keeps state and the service account. Interactive purge
requires the current installation name from a healthy, installed daemon.
The last command purges without prompting.

The fixture tests generate both service definitions, run the installed daemon
on ephemeral loopback ports, and verify health, restart and removal against a
fake system root. Native account provisioning, launchd and systemd behavior,
permissions under the dedicated account, and cold-boot recovery require the
[hardware trial](../canaveral-install/TRIAL.md).

## Paths

`serve --system` selects the system defaults for a service manager.

| Mode | Configuration file | State directory | Runtime directory |
| --- | --- | --- | --- |
| macOS foreground | `~/Library/Application Support/Canaveral Core/config.json` | `~/Library/Application Support/Canaveral Core/state` | `~/Library/Application Support/Canaveral Core/runtime` |
| macOS system | `/Library/Application Support/Canaveral Core/config.json` | `/Library/Application Support/Canaveral Core/state` | `/Library/Application Support/Canaveral Core/runtime` |
| Linux foreground | `$XDG_CONFIG_HOME/canaveral-core/config.json` | `$XDG_STATE_HOME/canaveral-core` | `$XDG_RUNTIME_DIR/canaveral-core` |
| Linux system | `/etc/canaveral-core/config.json` | `/var/lib/canaveral-core` | `/run/canaveral-core` |

Linux uses `~/.config` and `~/.local/state` when the corresponding XDG
variables are unset. When `XDG_RUNTIME_DIR` is unset, it uses `runtime` in the
selected foreground state directory, including when `--state-dir` overrides
the default. The CLI always defaults to `session.json` in the foreground
state directory.

The daemon creates the owner-only `store/` subdirectory of the state
directory for `state.sqlite3`, its lock and its sidecars. Keep credentials,
TLS files and runtime files outside `store/`. The installer continues to
create the state directory and pass it as `--state-dir`. Development state
with a flat `state.sqlite3` layout is refused. Use a new `--state-dir` for a
fresh installation or the earlier daemon to reopen the old state. An
`identity.json` without its matching store is a fatal startup error.

The first startup writes `operator-setup.token` in the state directory
with mode 0600 before committing the bootstrap verifier. A foreground
daemon prints the file path on first startup. In system mode the installer
reports that path. The file stays in persistent state across restarts and
is removed durably once the credential is redeemed or expires. The state
owner can explicitly read a pending credential with `setup-credential`.
Pass `--state-dir` when the daemon uses a custom directory.

`canaverald --state-format-version` prints the state's format version
without accessing state or configuration.

`status` gets installation, node and local control diagnostics through the API.
`status --local` uses filesystem permissions and works without a session or
network connection. Pass the same `--system`, `--config`, `--state-dir` or
`--runtime-dir` options as `serve` when needed. It reports store presence,
schema version, SQLite file format, and the total size of the database and
its sidecars. The last applied position is the daemon's latest sample with
its observation time. Raft status comes from the live daemon's private
runtime report and is unknown when that report is stale or absent. The
`installationName` field comes from a committed read and is present while
the daemon is running and that read is available.

## Tests

`cargo test -p canaverald --locked` exercises the HTTP API, WebSocket and CLI
against ephemeral loopback listeners. HTTP contract tests use the memory store.
The binary test covers acknowledged CLI writes across SIGKILL and restart
against SQLite.
The suite validates response bodies and documented headers using
`jsonschema` (MIT) in JSON Schema Draft 2020-12 mode. The normal suite includes
a TLS listener with a temporary self-signed fixture from `rcgen` (MIT OR
Apache-2.0).

To measure sequential read and write round trips on a warm connection, run
`cargo test -p canaverald --release --test durable durable_request_latency -- --ignored --nocapture`.
