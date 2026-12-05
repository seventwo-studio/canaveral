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
A session file
belongs to the exact API origin that issued it.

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

Point `--dashboard` at a trusted directory of built dashboard files. HTML
navigation to an extensionless path can fall back to `index.html`. Existing
static files use conditional HTTP caching. The `/api` namespace is reserved
for API responses.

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
foreground state directory. The CLI always defaults to `session.json` in the
foreground state directory. First start prints the path to a mode-0600 setup
file in the runtime directory on foreground runs. In system mode the
installer can locate it at `operator-setup.token` in the state directory.
The daemon creates that file with mode 0600 before committing the bootstrap
verifier, leaves stdout free of setup notices, and removes the file once
the credential is redeemed or expires. Each installation gets one initial
credential. Later starts reuse the persisted identity and state.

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
