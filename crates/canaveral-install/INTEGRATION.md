# Daemon CLI integration

The daemon enables the optional installer dependency by default. The
`installer` feature exposes `install [--allow-state-format-change]` and
`uninstall [--purge | --purge-all-state-without-confirmation]`. The daemon
dispatches both locally without opening an API session. Installation reports
the result and the setup file path when one is pending.

The system service uses `serve --system` with explicit `--config`, `--bind`,
`--state-dir`, `--runtime-dir` and `--origin` flags. The managed config file is
an empty JSON object. The state path is the parent of the daemon's private
`store/` directory and the mode-0600 `operator-setup.token`. The daemon
preserves the token across restarts until redemption or expiry, then removes
it. Pass the file directly to
`sudo ./canaverald setup --credential-file PATH --display-name NAME`.

Health verification runs the installed executable as the service account
with `status --local --system --state-dir PATH --runtime-dir PATH --output json`.
It expects `daemonRunning` and `raftRunning` to be true and an unauthenticated
loopback request to `GET /api/v1/installation` to return 401. Interactive purge
reads `installationName` from the daemon's live status and verifies it again
after confirmation.

The standalone `canaverald --state-format-version` prints one line,
`schema=N raft=N snapshot=TAG`, without opening state or configuration. It
reports the SQLite schema, the Raft log format and the snapshot format. The
daemon passes the same three values, compiled in from `canaveral-store`, to
`install_current_with_options`, so the installer never executes the candidate
image. It probes only the installed release, as the service account. Upgrades
require all three to match unless the caller explicitly opts in, in which case
the installer backs up the stopped state and restores it on rollback.
