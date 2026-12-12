import { createServer } from "node:net";
import { hostDashboard } from "./host.ts";
import { execFile, spawn } from "node:child_process";
import { once } from "node:events";
import { access, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const execute = promisify(execFile);

const defaultBinary = fileURLToPath(new URL("../../../target/debug/canaverald", import.meta.url));
const dashboard = fileURLToPath(new URL("../dist", import.meta.url));

// Replication requires a fixed address at first boot. Reserve a loopback
// port until immediately before spawning the disposable controller.
async function replicationAddress() {
  const listener = createServer();
  listener.listen(0, "127.0.0.1");
  await once(listener, "listening");
  const address = listener.address();
  await new Promise<void>(resolve => listener.close(() => resolve()));
  if (!address || typeof address === "string") throw new Error("Missing replication address");
  return "127.0.0.1:" + address.port;
}

export async function withDaemon(
  run: (daemon: { origin: string; setup: string; enrolment?: string; cli(token: string, args: string[]): Promise<unknown> }) => Promise<void>,
  { enrolment: enrol = false } = {},
) {
  const binary = process.env.CANAVERALD_BIN ? resolve(process.env.CANAVERALD_BIN) : defaultBinary;
  await access(binary);
  await access(join(dashboard, "index.html"));
  const root = await mkdtemp(join(tmpdir(), "canaveral-browser-"));
  const host = await hostDashboard(dashboard);
  const { origin } = host;
  const state = join(root, "state");
  const config = join(root, "config.json");
  try {
    await writeFile(config, "{}", { mode: 0o600 });
    const env = Object.fromEntries(Object.entries(process.env)
      .filter(([name]) => !name.startsWith("CANAVERAL_CORE_")));
    const daemon = spawn(binary, ["--output", "json", "serve", "--config", config,
      "--bind", "127.0.0.1:0", "--state-dir", state, "--runtime-dir", join(root, "run"),
      "--origin", origin, ...(enrol ? ["--enrolment-bind", "127.0.0.1:0", "--replication-bind", await replicationAddress()] : []),
      "--control", "true", "--host", "true"], {
      env: { ...env, RUST_LOG: "info" }, stdio: ["ignore", "ignore", "pipe"],
    });
    const exited = new Promise<void>(resolveExit => {
      daemon.once("close", () => resolveExit());
    });
    const lines = createInterface({ input: daemon.stderr });
    try {
      const startup = Promise.race([
        new Promise<{ origin: string; enrolment?: string }>(resolveOrigin => {
          let origin: string | undefined;
          let enrolment: string | undefined;
          lines.on("line", line => {
            try {
              const { fields } = JSON.parse(line);
              if (!/^127\.0\.0\.1:[1-9][0-9]*$/.test(fields?.address)) return;
              if (fields.message === "control role listening") origin = "http://" + fields.address;
              if (fields.message === "node enrolment listening") enrolment = fields.address;
              if (origin && (!enrol || enrolment)) resolveOrigin({ origin, enrolment });
            } catch {
              // Daemon output is deliberately kept out of test reports.
            }
          });
        }),
        exited.then(() => { throw new Error("Canaveral daemon exited before opening its loopback listener."); }),
        once(daemon, "error").then(() => { throw new Error("Could not start the Canaveral daemon."); }),
      ]);
      const controller = new AbortController();
      const timer = setTimeout(() => controller.abort(new Error("Canaveral loopback listener timed out.")), 45_000);
      const timeout = new Promise<never>((_, reject) => {
        controller.signal.addEventListener("abort", () => reject(controller.signal.reason), { once: true });
      });
      const { origin: api, enrolment } = await Promise.race([startup, timeout]).finally(() => clearTimeout(timer));
      host.route(api);
      const setup = (await readFile(join(state, "operator-setup.token"), "utf8")).trim();
      if (!/^cnv_setup_[A-Za-z0-9_-]+$/.test(setup)) throw new Error("Invalid first-run credential file.");
      await run({ origin, setup, enrolment, async cli(token, args) {
        const session = join(root, "cli-session.json");
        await writeFile(session, JSON.stringify({ origin, token }), { mode: 0o600 });
        try {
          const { stdout } = await execute(join(dirname(binary), "canaveral"), ["--output", "json", "--api", origin, "--session-file", session, ...args],
            { timeout: 15_000 });
          return JSON.parse(stdout);
        } catch {
          throw new Error("Canaveral CLI could not complete its test operation.");
        } finally {
          await rm(session, { force: true });
        }
      } });
    } finally {
      daemon.kill("SIGTERM");
      const kill = setTimeout(() => daemon.kill("SIGKILL"), 3000);
      await exited.finally(() => clearTimeout(kill));
      lines.close();
    }
  } finally {
    host.close();
    await rm(root, { recursive: true, force: true });
  }
}
