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

The standalone `canaverald --state-format-version` prints a positive decimal
`u32` and a newline without opening state or configuration. Upgrades require
matching known format versions unless the caller explicitly opts in.
