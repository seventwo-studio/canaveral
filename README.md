# Canaveral

The [architecture](docs/architecture.md) defines what Canaveral is and the design it is
moving to: one program that links all your machines into a cluster for permanent
and ephemeral compute. The rest of this README describes release 0.9, which
predates that design.

For the in-development cluster container supervisor, see the dedicated Linux
host configuration and the native fixture in the [container runtime contract](docs/core/containers.md#enrolled-linux-host-supervisor).

[Get started](docs/getting-started.md) to run the controller from source, choose
a host backend or install a signed release.

Run the controller in Docker and replace its image through your external deployment workflow. Connected host agents and registered runners use [signed, managed runtime updates](docs/runtime-updates.md), with separate private state, idle checks, staged activation and rollback. The offline Unix bootstrap expands a verified baseline and generates a service definition for separate operator installation. Guest and native-helper adoption remains separately acknowledged; staging a bundle does not establish a live guest update.

Canaveral provides a TypeScript controller, outbound TypeScript hosts, Rust execution components and an optional web dashboard for machine and local-model execution. The controller stores ownership, placements and capacity reservations in SQLite. Hosts advertise installed templates, pull assignments and report state. Lost hosts remain unknown; their machines are never silently duplicated.

[Managed model runtimes](docs/model-runtimes.md) provide host-matched runtime
packages and execution adapters for Ollama, llama.cpp, vLLM and MLX-LM. Canaveral
owns runtime provisioning and processes; users do not install a separate engine
or attach an existing service. Portable protocol/provisioning coverage remains
separate from native runtime distribution and real-model qualification.

The runtime requires Node.js 24 or later and the Rust binaries needed by the selected backend. Python is not required to run the controller, hosts or SDK. Swift VM/guest services and C platform bridges remain intentional native dependencies. A guest image may independently include Python as a workload tool or distribution prerequisite.

[Accounts and scoped personal tokens](docs/accounts-and-tokens.md) govern private machine ownership. Authorization uses the current account role, credential scope and resource owner. Application, lease, enrollment, runner and guest credentials have separate authority. Callers persist mutation UUIDs and exact requests before dispatch; unknown outcomes require inspection or explicit identical replay where supported.

Coding agents and CI jobs lease devices through the [agent surfaces](docs/agent-surfaces.md): `canaveral mcp` (an MCP server over stdio), `canaveral lease hold` (a lease that is held, renewed and released on exit), lease-key device commands, and `canaveral instructions` / `canaveral setup` for agent rules. Only Android emulator leases execute today; these surfaces have fixture coverage and no native acceptance.

The [core `canaverald mcp` server](docs/core/mcp.md) caches one-time lease keys in
memory. A temporary grant loss can evict a live lease's key. Restoring the grant
does not restore MCP target access to that lease. End the lease and request a
new one to regain access.

For installation boundaries, use the [target matrix](docs/running.md#installation-and-target-boundaries); keep [operator acceptance](docs/runtime-updates.md#operator-acceptance-prepare-only-separate-authorization-required) separate from portable fixtures.

Start with [self-hosting](docs/self-hosting.md), [running](docs/running.md) and the [technical guide](docs/project-guidance.md). The CLI source is `coordination/src/cli.ts`; the controller modules are in `coordination/src/control`. The [consumer SDK](docs/consumer-sdk.md) and its terminal, visual and accessibility clients are TypeScript. Rust workspace components cover execution ownership, runner identity, model execution, Apple supervision and the guest wire protocol.

Portable checks:

```sh
npm --prefix coordination ci --ignore-scripts
npm --prefix coordination run typecheck
npm --prefix coordination run build
npm --prefix coordination test
cargo test --workspace --locked -j2
```

Root scripts also provide `npm run setup`, `npm run typecheck`, `npm run build`,
`npm test`, `npm run check:no-python` and `npm run check:boundaries` (the
[component boundary](docs/component-boundaries.md) import check). The language scan is a repository check;
external guest tool pins are not controller runtime dependencies.

These checks do not prove a guest boots, native input works, deadlines survive suspend or owned resources are reclaimed. Native experiments, signing, installation and deployment require explicit operator authorization. Provider-specific acceptance gaps remain in the contracts. Linux guest command execution has bounded fixture coverage; it does not confer consumer lease eligibility on every provider.

Back up existing databases before cutover. New module tables and wire compatibility do not establish a safe migration of legacy user, session or machine records. Do not run old and new controllers against the same writable state. Preserve controller identity, credential authority, ownership and uncertain-operation receipts; validate the installed schema and migration path before selecting retained state.
