# Canaveral MCP over stdio

Run `canaverald mcp` as a child process of the coding agent. It talks newline-delimited
MCP JSON-RPC on standard input and output and calls the daemon's existing versioned
API. Diagnostic messages go to standard error. Each process uses one configured
organisation, project and project key. The daemon authorises all requests.
There is no MCP listener or direct access to the state store.

The server supports MCP revision `2026-07-28` with `server/discover` and per-request
protocol metadata. It also supports the `2025-11-25` handshake with `initialize`, `notifications/initialized`, and `ping`.
An unknown modern revision returns the list of supported revisions. An unknown
revision in a legacy `initialize` request negotiates `2025-11-25`. [MCP versioning](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning)

Clients can cancel active calls with `notifications/cancelled`. Cancellation
stops waiting on the local call. A mutation already sent to the API may still
complete.

## Connect an agent

Configure your client to run the binary as a stdio MCP server. Supply the
credential to the child environment through your agent's secret configuration.
Keep it out of the agent's prompt and the server's command arguments.

```json
{
  "command": "canaverald",
  "args": [
    "--api", "http://127.0.0.1:8080",
    "mcp",
    "--organisation", "00000000-0000-4000-8000-000000000001",
    "--project", "00000000-0000-4000-8000-000000000002"
  ]
}
```

Set `CANAVERAL_MCP_PROJECT_KEY` in the child's environment to a key with
`ephemeral:use` on the configured project. You can set the scope with
`CANAVERAL_MCP_ORGANISATION` and `CANAVERAL_MCP_PROJECT`. HTTPS uses the CLI's `--ca-cert` option. Project and lease credentials are sent only
to the configured API origin. The process claims each lease key on demand,
keeps it in memory, and drops it on acknowledged release or cancellation, an
ended status or wait result, or process exit.
The API issues a lease key once. If a process holding it exits, or the successful
claim reply is lost, release that lease and request a new one to regain target
access. The server never renews automatically or releases on exit. Renew, release,
and cancel calls take the request generation returned by environment status.

A temporary loss of the project grant can make a live lease appear missing,
causing MCP to discard its cached key. Restoring the grant leaves that lease
inaccessible to MCP. A new claim returns `lease_key_already_issued` because
the API issues the key only once. Release the lease after access is restored
or let it expire, then request a new lease.

## Tools

| Area | Tools | Behaviour |
| --- | --- | --- |
| Environments | `environment_request`, `environment_status`, `environment_wait`, `environment_renew`, `environment_release`, `environment_cancel`, `environment_list` | Submit the API's image-based request, wait up to 30 seconds, and see available status and logical-time metadata. The current API lists requests by project and exposes neither per-key filtering, templates nor queue position. |
| Discovery | `capabilities_list` | Claim or reuse the lease key and return the target's advertised operations, limits and channel. |
| Files | `files_list`, `files_stat`, `files_read`, `files_write`, `files_delete` | Read or write up to 8 KiB per call. Reads report original byte size, offset, EOF and `text` or `base64` encoding. |
| Commands | `commands_run`, `commands_inspect`, `commands_cancel` | Run an explicit program and arguments inside the lease. Run returns a command ID and can wait up to 30 seconds for an initial result. Inspect pages up to 8 KiB per stream from caller-supplied byte offsets. Advance an offset by the reported size. |
| Display and input | `display_screenshot`, `input_pointer`, `input_keys`, `input_text` | Capture one verified PNG image up to 4 MiB. The screenshot tool reserves the supplied mutation number and the next one to open and close a view. |
| Power | `lifecycle_start`, `lifecycle_stop`, `lifecycle_restart` | Apply an explicit power operation. Rediscover the channel after a channel change and use the same operation ID when retrying the same lifecycle intent. |

Terminal streams need a streaming client. Network tunnels also need a local
listener. Neither is exposed as a tool in this step. Call `capabilities_list`
before selecting a target tool. For example, an SSH-backed target can offer
commands without Display, Input, or confined file access. Use an empty
`cwd` or list `path` to address the target root.

The schemas reject unknown arguments, including credentials and project
identifiers. The transport caps input lines at 256 KiB and allows eight calls
in progress. The server caps each JSON API response at 512 KiB, holds up to
32 lease claims and checks them for ended or missing leases before refusing a
new claim at capacity. Each HTTP exchange or capability WebSocket operation
has a 10-second deadline. UTF-8 argument limits are enforced in bytes.

Text from target files, directory entries and commands is labelled as
untrusted target output. Terminal controls are removed from text. Binary reads
use base64 and screenshots use an MCP image block. Results redact
credential-shaped strings and reject credential-bearing byte output. The
server treats target content as data.

## Errors and retries

Mutating tools require a client-chosen `operationId`. For ordered target
writes (files, commands, display and input), send the channel from discovery
and a positive `mutation` number. Start at one on a fresh channel and send
ordered writes sequentially. The API
uses the channel and ordered number to deduplicate those writes. Keep the
same arguments, channel and mutation number together when retrying. API
timeouts and lost replies never cause the server to allocate a new identity
or repeat an effect automatically.

| API error or condition | MCP tool result | Retry |
| --- | --- | --- |
| `not_found`, `unauthenticated`, `forbidden`, `capability_not_found` | `isError` with the API code | Retry when access or the target changes. |
| `capability_unsupported` | `isError` with the same stable code | Choose an operation the target supports. |
| `display_size_exceeded` | `isError` with the same code and status 422 | Capture again after the guest fits the view limits. |
| `ssh_host_key_changed` | `isError` with the same code and status 502 | Resolve the host identity change with the operator before retrying. |
| `request_timeout` or `deadline_exceeded` after sending a mutation, or a connection loss with no definitive reply | `outcome_unknown` with `operationId` and the API code when available | Replay the same intent and operation ID. Ordered mutations must also reuse their channel and number. |
| `lease_key_claim_raced` or a lost claim response | API code or `outcome_unknown` for the internal claim | Retry the same tool in the same process, which keeps the claim ID. |
| `lease_key_already_issued` with no cached key | `isError` with the same code | Release the lease and request a new one. |
| `capability_channel_lost` | `isError` with the same code | Rediscover before sending new work. An old ordered mutation cannot safely be submitted as new work on the replacement channel. |
| A submitted request whose API resource has state `refused` | `isError` with the refusal reason and the request resource | Follow the admission policy indicated by the code. |
| Other API codes | `isError` with the original code and numeric status, plus `retryAfter` when supplied | Follow the API contract for that code. |
| Read transport failure, wait timeout or local result limit | `transport_unavailable`, `wait_timeout` or `result_limit_exceeded` | Reads can be repeated or made smaller. |
| Invalid MCP method, schema or framing | JSON-RPC error | Correct the request. |

A screenshot is a live read bracketed by two ordered mutations. The API can
replay those mutations but cannot recover an image after closing the view.
Capture another screenshot with new numbers after a known close.
