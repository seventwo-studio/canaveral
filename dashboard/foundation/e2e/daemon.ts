import { spawn } from "node:child_process";
import { once } from "node:events";
import { access, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";

const defaultBinary = fileURLToPath(new URL("../../../target/debug/canaverald", import.meta.url));
const dashboard = fileURLToPath(new URL("../dist", import.meta.url));

export async function withDaemon(
  run: (daemon: { origin: string; setup: string }) => Promise<void>,
  source: "embedded" | "directory" = "directory",
) {
  const binary = process.env.CANAVERALD_BIN ? resolve(process.env.CANAVERALD_BIN) : defaultBinary;
  await access(binary);
  const dashboardArgs = source === "directory" ? ["--dashboard", dashboard] : [];
  if (source === "directory") await access(join(dashboard, "index.html"));
  const root = await mkdtemp(join(tmpdir(), "canaveral-browser-"));
  const state = join(root, "state");
  const config = join(root, "config.json");
  try {
    await writeFile(config, "{}", { mode: 0o600 });
    const env = Object.fromEntries(Object.entries(process.env)
      .filter(([name]) => !name.startsWith("CANAVERAL_CORE_")));
    const daemon = spawn(binary, ["--output", "json", "serve", "--config", config,
      "--bind", "127.0.0.1:0", "--state-dir", state, "--runtime-dir", join(root, "run"),
      ...dashboardArgs, "--control", "true", "--host", "true"], {
      env: { ...env, RUST_LOG: "info" }, stdio: ["ignore", "ignore", "pipe"],
    });
    const exited = new Promise<void>(resolveExit => {
      daemon.once("close", () => resolveExit());
    });
    const lines = createInterface({ input: daemon.stderr });
    try {
      const startup = Promise.race([
        new Promise<string>(resolveOrigin => {
          lines.on("line", line => {
            try {
              const { fields } = JSON.parse(line);
              if (fields?.message === "control role listening" && /^127\.0\.0\.1:[1-9][0-9]*$/.test(fields.address)) {
                resolveOrigin("http://" + fields.address);
              }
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
      const origin = await Promise.race([startup, timeout]).finally(() => clearTimeout(timer));
      const setup = (await readFile(join(state, "operator-setup.token"), "utf8")).trim();
      if (!/^cnv_setup_[A-Za-z0-9_-]+$/.test(setup)) throw new Error("Invalid first-run credential file.");
      await run({ origin, setup });
    } finally {
      daemon.kill("SIGTERM");
      const kill = setTimeout(() => daemon.kill("SIGKILL"), 3000);
      await exited.finally(() => clearTimeout(kill));
      lines.close();
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}
