# Local guest workspace and accessibility

The local workspace supports Linux desktop VMs alongside Android emulators and
configured iOS simulators. It uses the existing authenticated operation API for
files, shells and native accessibility data. Displays use one authenticated dashboard WebSocket/RFB contract and viewer. Files and live accessibility inspection use locally attached connectors. Remote desktop and terminal sessions have separate controller relays.

## Linux desktop setup

New Linux management helpers acknowledge `push` and streamed uploads with
`durable: true` only after syncing file contents and the published directory
entry. This adds no per-file size limit; bounded discrete operation envelopes
remain separate from the streaming drive. Older running helpers do not report
this acknowledgement and are not silently upgraded. A committed file is not a
claim that an application's unrelated in-memory state has been saved.

New assignments receive current management-helper code and per-instance access
credentials, even from an older base image. This does not mutate the immutable
image or replay a captured source's custom installation commands. Provisioning
syncs guest/access state and its completion marker before publishing readiness.
The controller retains the durable preparation receipt separately from live
`guestConnectionReady`; current runners probe the guest connection after restart
before reporting ready. Legacy unreported connection readiness remains null.

Install the TypeScript runtime dependencies, then use an already installed
compatible ARM64 Linux cloud disk and signed Apple runner. Local launch requires
that the selected provider is wired to the TypeScript host; otherwise it must
return an explicit unsupported result before creating resources:

```sh
npm --prefix coordination ci --ignore-scripts
npm --prefix coordination run build
node coordination/dist/src/cli.js local \
  --android-sdk "$HOME/Library/Android/sdk" \
  --linux-image /absolute/path/ubuntu-arm64.qcow2 \
  --apple-runner /absolute/path/CanaveralVMRunner
```

The controller and dashboard remain bound to loopback on 8875 and 8876. The Linux
runner has separate state and storage under `state/local/`; the original Android
identity and devices are retained. The generated Linux image uses 2 vCPUs, 4 GiB
memory and at least 32 GiB disk. Review the generated host limits alongside any
other runners on the same physical machine. Installed images and runtimes are not
downloaded by the launcher. Guest preparation installs XFCE, TigerVNC, AT-SPI,
screenshot tools through the guest's package manager. The TypeScript/Rust guest
service must be installed before readiness can be acknowledged; a legacy helper
payload is not an implicit runtime fallback.

The guest desktop account has passwordless sudo for full administration of this
owned VM. Each assignment receives its own guest service token and SSH host key;
the host pins that preinstalled public key instead of trusting an SSH scan.
The helper and VNC listen only on guest loopback. HTTP control travels through an
SSH forward and requires the guest token. VNC travels over private SSH stdio to
the gateway; it opens no unauthenticated host VNC listener. Neither guest tokens
nor host connection addresses are returned to browser JavaScript.

Preparation readiness is acknowledged by the assigned host only after it reaches
the authenticated helper over verified SSH and observes the completed preparation
marker. This Linux access mode does not require exposing the local controller to
the guest. Existing cloud-init callback behavior is retained for other images.

## Linux desktop image

`tools/desktop-image/` builds a credential-free ARM64 desktop base disk. It
starts from the browser image's pinned Debian 13 genericcloud disk and Node
24.11.0 archive and uses the same dated Debian package snapshot. It preinstalls
every package the desktop preparation recipe lists (XFCE, xfce4-terminal,
TigerVNC, D-Bus, AT-SPI, X11 utilities, scrot, OpenSSH and curl) with their
recommendations, so the recipe's first-boot `apt-get install` installs nothing.
Preparation still runs `apt-get update` against that snapshot, so the guest needs
outbound HTTPS. The disk keeps the snapshot's package indexes for that update.
It boots to `multi-user.target` without a display manager; the Canaveral desktop
service starts its own Xtigervnc session on guest loopback.

The image holds no account, SSH host key, machine ID, guest token or authorized
key. The build fails if any of these remain. Each VM receives its `desktop`
account, authorized key, pinned SSH host key and guest token from its own
preparation seed. A portable test keeps the image's package list aligned with
the recipe.

The [desktop image workflow](../.github/workflows/desktop-image.yaml) builds two
artifacts on a native ARM64 runner: `desktop-arm64.qcow2`, an uncompressed
standalone QCOW2 that the Apple runner imports, and
`desktop-guest-bundle-arm64.json`, the guest service bundle. The bundle's
AT-SPI helper loads the guest's libatspi at run time, so both Rust helpers are
glibc builds. Built on Ubuntu 24.04, they require glibc 2.39 or later; Debian 13
ships 2.41. To build them yourself on ARM64 Linux, run as root
`bash tools/desktop-image/build.sh desktop-arm64.qcow2`, then with the pinned
Rust toolchain and Node 24 run
`bash tools/desktop-image/build-guest-bundle.sh desktop-guest-bundle-arm64.json`.
Verify both SHA-256 values before installing them on a host.

Run the local workspace with these artifacts and a signed Apple runner:

```sh
node coordination/dist/src/cli.js local \
  --linux-image /absolute/path/desktop-arm64.qcow2 \
  --guest-helper-manifest /absolute/path/desktop-guest-bundle-arm64.json \
  --apple-runner /absolute/path/CanaveralVMRunner
```

### Launch, use and delete a desktop from the dashboard

On **Machines**, **Launch desktop** offers Linux and Apple-silicon macOS desktop
images with guest access from online, accepting hosts. It asks for a name, the image and its CPU, memory and disk,
prefilled from the image's defaults. The controller chooses the host. The row shows **Preparing** until the
host confirms guest readiness, then **Ready**. A macOS desktop has no preparation
recipe: it shows **Running** until its own guest helper answers the pinned
identity challenge and shows a frame, then **Ready**. **Control** opens the desktop in
the shared viewer. **Take control** sends pointer and keyboard input.

A macOS desktop boots once with its own launch media. After **Stop**, delete it
and launch a new one; starting it again is blocked. Its image is
operator-supplied; see [macOS desktop image](macos-desktop-image.md) and
[unleased dashboard desktops](macos-guest-access.md#unleased-dashboard-desktops).

**Stop** requests a graceful shutdown. Once the host reports the machine stopped,
**Delete machine** in the row menu asks for confirmation and sends one deletion
request UUID. A retry or a status check reuses that UUID. The row shows
**Deleting** until the host reports owned removal. The dashboard reports the
deletion only when the controller stops listing the machine. If the host cannot
confirm removal, the row shows **Deletion blocked**: storage and its reservation
stay in place until an operator inspects the host.

The [native trial record](../coordination/native-acceptance/dashboard-desktop.md) covers the Linux flow on Apple silicon. The macOS flow has not run natively; see its [trial record](../coordination/native-acceptance/dashboard-desktop-macos.md). The local desktop socket authorizes each complete browser message with the gateway before and after reading it, so every input event costs three controller round trips. In that trial the guest applied about 12 input events per second. The [relay trial](../coordination/native-acceptance/dashboard-desktop-relay.md) ran the Linux flow with the controller, host and a standalone dashboard as separate processes. The relayed viewer applied input at 51.5 events per second by the same metric, limited by the trial's typing speed, and logging out stopped input.

### Remote desktop relay

`canaveral local` attaches the desktop in process. A standalone dashboard, such as
one deployed beside a remote controller, relays the same viewer through the
controller to the machine's host:

1. The browser opens `/api/v1/machines/{id}/desktop` as a same-origin WebSocket
   with the session cookie, offering the `canaveral-session-v1` protocol. The
   gateway refuses a missing or foreign Origin, a bearer header, a missing
   cookie and any other protocol. The token never reaches the page.
2. The gateway checks machine access, then opens an owner display session,
   `POST /v1/machines/{id}/display-sessions` with `{id}`, under the browser's own
   credential, and attaches as its consumer.
3. The host learns of the session from its heartbeat and attaches outbound. It
   serves unleased `desktop` assignments and account-owned Android and iOS
   `device` assignments whose runner advertises a matching mobile display adapter.
   The host uses the same display endpoint and exclusive input arbiter for both.
4. The controller relays each message only after checking, in process, that the
   creating credential still has `machines:access` to that exact running,
   unleased assignment on a fresh host whose credential has not rotated. A
   250 ms monitor repeats the check, at most eight checks at a time. A busy or
   briefly unavailable controller is not lost access: only a definite refusal,
   or about 10 seconds of consecutive transient failures, ends the pair. The
   gateway also rechecks machine access every second. A lost check closes both
   sockets.

Machine owners and administrators with desktop access can open a session. Lease
membership refuses the account viewer even for an administrator. The creating
credential binds the session, so a different credential cannot read or close it. Both
peers must attach within 30 seconds; a ready session lasts as long as the viewer
and the checks above, and releases its slot if the broker stops re-checking it
for 10 seconds, for example after a lost disconnect. Every check is evaluated,
but a successful one records liveness at most once a second, so relayed input
does not wait on a durable controller write per message; the slot is therefore
released 9 to 10 seconds after the last check. A machine accepts at most
four live sessions, a host sixteen, one owner eight on the same host across all
of their credentials, and one credential eight. At most 64 sessions per machine may be opened
within five minutes. Closing the viewer closes the session. A controller restart
disconnects every live session; the viewer reconnects with a new one.

Input stops when access is lost. Logout, a scope change, stopping or deleting
the machine, changing its owner or losing the host closes the pair. The
host checks its socket before writing each event to the guest. Messages the
controller forwarded before the loss can still be applied while they drain from
the connection's buffers; nothing sent after it is.
One WebSocket message may carry at most 64 RFB messages. A larger message ends
the connection before any of its events is applied, on both the relayed and
local paths. The local viewer also stops applying input once its socket closes.

The relayed viewer does not support accessibility actions over its stream; use
the guarded operation queue. For Android and iOS, the runner shares one input
arbiter and boot identity across local and relayed viewers. A pending PNG
request does not delay input release. Unconfirmed native input blocks the next
claim until the runner verifies a new device boot.

Local VM viewers and relayed VM viewers use separate input arbiters. Attach
a standalone dashboard for VM viewing to a deployed controller.

## Headless Linux setup

A Linux image with `guestAccess: true` and `mode: headless` receives the
`canaveral-headless.service` profile. Its service requires the matching Rust or
TypeScript guest runtime, curl and OpenSSH without
XFCE, VNC or AT-SPI. The existing guest account and file paths stay compatible
with shell and file access. Switching profiles disables only the other Canaveral
service. New assignments refresh managed helper code while preserving source
image recipes and application files.

The authenticated health response includes `mode`. Headless readiness requires
an explicit matching mode and `ready: true`; a legacy mode-less response is
accepted only for desktop images. A running/prepared guest without positive
connection readiness is not ready for consumer access. Headless shell and file
capabilities remain available; display, screenshot, input and hierarchy are
unsupported and rejected before opening graphical transports. Isolated recipe,
helper, catalogue and concurrent PTY fixtures pass. Native provisioning and the
full consumer lease lifecycle remain acceptance gates.

## Workspace behavior

**Desktop** opens the live display in view-only mode. **Take control** enables
mouse, dragging, scrolling and keyboard input in that connection. **Release
control** returns it to view-only mode. This is an input mode for that client,
not an exclusive cross-client ownership lock. Fit/actual-size, fullscreen and
clipboard-to-guest controls are available. Escape remains guest input rather than
closing the workspace. Clipboard extensions depend on the guest/client support.

**Files** navigates the guest filesystem, shows available size/modified metadata,
filters entries and previews UTF-8 text. Binary files can be downloaded. Drive uploads and downloads stream without a per-file size cap. Available guest
storage and filesystem constraints apply. Uploads use a temporary file and replace
the destination only on completion; interruption cleans up the temporary file.
The browser shows upload progress and cancellation. Inline previews and directory
listings remain bounded; these bounds do not cap file transfers. Guest account
permissions apply.

**Terminals** opens independent persistent PTYs. Each retains its own working
directory, environment and processes; output uses byte offsets and a bounded
64 KiB tail. Local shell limits depend on the provider.
The local terminal uses an authenticated WebSocket for direct input/output,
independent of the durable machine-operation queue. Reads poll the attached PTY
at roughly 50 ms; keystrokes are sent immediately, with no 80 ms input debounce
or one-second browser output poll. Writes are ordered per connection, never
automatically replayed after disconnect. Resize messages share that connection.
Established local terminal streams release the short HTTP request slot.
Local shell creation and closure retain durable operation receipts.
Closing the workspace requests closure. Browser reload/sign-out can leave a PTY
until its ten-minute activity timeout. Linux PTYs live inside the guest; losing
the host transport does not promise to terminate detached guest processes.

The live desktop gateway has no application-defined connection-count cap.
Established screen streams release the short HTTP request slot, as terminal
streams do; available operating-system resources remain the limit. It checks
same-origin upgrade requests and a valid administrator account session
before opening a guest channel. It rechecks session validity, owned machine state
and attached host freshness while connected. Logout, stopping the guest or losing
contact closes the channel. A standalone dashboard reaches remote hosts through
the [remote desktop relay](#remote-desktop-relay). Remote terminals use the relay below. Files require a locally attached runner.
Provider connections close even if the WebSocket upgrade or stream fails.
Disposable gateway fixtures keep 40 screen streams open while ordinary inventory
requests still succeed; they do not establish native provider scale or throughput.

## Remote terminal relay

A standalone dashboard can open PTYs on a running, account-owned Android
emulator or an Apple-hosted Linux desktop or headless guest with guest access.
The Apple macOS guest-helper adapter also supports the relay. These paths have
portable fixture coverage for Linux and Android. Native acceptance and macOS
relay integration coverage are open. iOS simulators have no shell.

The controller advertises `remoteTerminal` in machine capabilities when the
runner advertises a compatible adapter and the machine is eligible. Remote
terminal and mobile display capabilities require an account-owned machine.
In the [0.8.0 Apple host trial](../coordination/native-acceptance/apple-host-0.8.0.md#controller-upgrade-and-relay-capabilities),
the runner advertised the adapters and both machine capabilities remained
false on operator-created machines without an account owner. The gateway uses the browser's same-origin session cookie to reserve and attach
the viewer. The runner attaches outbound under its host credential. The
controller binds the session and its attachment generation to the creator's
credential, exact assignment and host credential. The machine owner, account
administrators and controller operator follow desktop access rules. Personal
tokens require `machines:access`. Lease members cannot use this route,
including through an administrator credential.

The broker rechecks access on every message and while idle. Logout, credential
revocation or scope loss, account disable, owner change, lease membership, stop
and deletion end access. The runner also checks its assignment and provider
execution authority. A PTY's private identity stays on the runner. Local and
relayed attachments share a single viewer lock per PTY. Terminal contents
are carried as stream data and are never written into relay logs or receipts.

Each host can hold 16 remote PTYs, with four per machine and eight per owner
on that host. The controller also limits each credential to eight live
sessions and each machine to 64 new session IDs per five minutes. Attaching
takes at most 30 seconds. A terminal ends after five minutes without input,
resize or output, or one hour after admission.

The runner reserves a permit before attachment and writes a private cleanup
receipt just before open dispatch. A definite pre-dispatch refusal releases
the permit. A detached PTY, a lost open acknowledgement, or unconfirmed
cleanup retains it across runner restarts. Confirmed cleanup or verified
stop releases it. A fresh heartbeat also releases a receipt when the machine
is absent from both the runner's assignments and its retained assignments.
Changes to the template, ownership or lease can prevent the old adapter from
being resolved. The permit then stays held until stop is verified. If the
runner's permits are full, the terminal displays a capacity message that
names existing terminals and unconfirmed cleanup.
The runner log identifies stuck receipts by receipt ID, machine ID and cause.


A viewer that disconnects can reconnect to its still-running PTY for 30
seconds using the same credential and a new attachment generation. Reconnect
replays the available output tail. It never retransmits input. Explicit close
retires the session and requests provider cleanup. Terminal cleanup covers
the owned PTY. Guest background jobs can outlive it.

Text controls fit 16 KiB and terminal output uses binary messages up to 64 KiB.
The broker reads one message per direction at a time, binds socket writes to a
small queue and closes a stalled relay write after five seconds. A busy
controller may delay message delivery with bounded retries. Lost input
acknowledgements are never replayed.

## Native accessibility for machines and simulators

Submit `accessibility` through `POST /v1/machines/{id}/operations`, then poll
`GET /v1/operations/{operationId}` as with other durable operations. CLI callers
can use `device <machine-id> accessibility --request-id <uuid>`. The command name
is retained for compatibility even when the target is a Linux VM.

A snapshot includes:

- `snapshotId`, `capturedAt`, native `source` and `coordinateSpace`;
- a flat `nodes` list with snapshot-local `id`, `parentId`, depth, role, name,
  native identifier, states, actions, bounds and native properties;
- `truncated`, coverage limitations and unavailable-node counts where available;
- a PNG `frame` captured alongside the inspection for agents that need visual
  context. Capture and tree traversal are sequential, not an atomic OS snapshot.

Linux uses the desktop session's AT-SPI bus; Android uses UI Automator XML; iOS
normalizes idb's accessibility output. Linux/Android bounds use screen pixels;
iOS bounds use points. Linux text/value/description information is included when
its interfaces expose it. Android password text is redacted. Custom-rendered
controls, applications without accessibility support and unavailable nodes can
be missing; an empty tree never proves that the desktop has no controls.
Inspection is bounded by node/depth limits and the operation result envelope.

The workspace's **Inspect** panel refreshes automatically while visible, with
a pause control. Reads do not overlap or run while the page is hidden. Live
inspection uses a transient read endpoint and omits PNG payloads; durable agent
snapshots still include their screen capture. Recent snapshot targets remain
valid independently for 15 seconds unless the native target changes. The panel searches roles, labels, identifiers and native
properties, shows element details and copies the structured JSON. Returned
native actions can be submitted as `accessibility-action` with `snapshotId`,
`nodeId` and `nativeAction`. Linux resolves the native object again and checks its
identity and bounds before invoking an exposed AT-SPI action. Simulators currently
expose click targeting through revalidated native bounds. Targets expire after
15 seconds; changed or expired targets require another inspection. IDs are not
stable selectors across snapshots. Durable action receipts retain existing
uncertain-outcome/no-silent-replay behavior.

iOS normalization and targeting have fixture coverage; live iOS acceptance remains
open. Windows/macOS accessibility providers and their guest connections are not
implemented by this Linux slice. Machine responses expose capability flags so
clients can distinguish configured guest/device features.

## Shared display and control contract

`GET /api/v1/machines/{id}/desktop` upgrades to a same-origin authenticated
WebSocket carrying binary RFB 3.8 for every attached display. The dashboard uses
one viewer, connection lifecycle, view-only default, Take/Release control,
fit/actual size, fullscreen and reconnect controls for VMs and simulators.
Switching away from the display closes its connection and releases client input;
returning reconnects in view-only mode. Native accessibility uses the same
inspection endpoint and normalized node schema across providers.

Linux forwards its native VNC session. Android and iOS adapters serve native PNG
captures using negotiated TightPNG encoding through a private socket, without
creating screenshot operation receipts. Capture is demand driven, limited to at
most four captures per second; actual SDK latency can be lower. This is an
initial live frame stream, not a high-frame-rate video encoder. Display rotation
uses RFB DesktopSize updates. Native VNC input remains continuous; simulator
left-clicks become taps, drags and wheel events become discrete swipes. SDK
commands are serialized and never automatically replayed on connection loss.
Simulator keyboard translation supports printable ASCII, arrows, Enter, Tab,
Backspace and Delete, with Home/Back toolbar navigation. Modifier shortcuts,
multitouch, pressure, mouse hover and arbitrary Unicode input are not implemented
by this adapter. iOS pointer coordinates convert screenshot pixels to native
points using idb's reported display density. Each gesture uses one density
observation for all its endpoints, so separate metadata reads cannot distort a
swipe. Missing, boolean, nonpositive or nonfinite density and unrepresentable
coordinates refuse input before native dispatch. This does not make metadata
sampling atomic with device rotation or prove native coordinate delivery.
See [idb target metadata](https://github.com/facebook/idb/blob/main/idb/common/types.py)
and [target describe](https://github.com/facebook/idb/blob/main/idb/cli/commands/target.py).

| Platform | Shared display/control | Files / shells / accessibility |
| --- | --- | --- |
| Prepared Linux desktop | Native VNC stream; continuous mouse/keyboard | Guest filesystem / independent PTYs / AT-SPI |
| Android emulator | TightPNG frame stream; translated touch and keys | Guest permissions / independent PTYs / UI Automator |
| iOS simulator | Same adapter/viewer; live acceptance still open | App container / no shell / idb accessibility |
| Windows and macOS VM | Guest access adapter remains open | Guest services and native accessibility remain open |
| Headless Linux without guest access | No graphical display claimed | Access-service provisioning remains open |
| TV and paired Watch | Runtime/schema and live acceptance remain open | Do not infer support from the phone adapters |

For a device, the workspace requires `capabilities.deviceDisplay: true`. The
controller derives it from the running account-owned assignment and the host's
`mobileDisplay` runtime selectors. An older controller omits the capability. A
runner without a matching selector gets no attach request and direct admission
returns 409 `capability_unsupported`. An attached local dashboard also exposes
the capability for its local device adapter.

With an older controller, a new standalone dashboard hides the device viewer
because inventory lacks the capability. A direct WebSocket attempt or a tab
holding stale inventory sees a disconnected viewer. The browser's WebSocket
API does not expose the HTTP conflict from the rejected upgrade. A fixture
covers the missing capability and refused upgrade.

The remote Android and iOS relay has fixture coverage for frames, input and
authorization. Native acceptance is open. Its one-shot PNG captures can coexist
with either a live video view or an MP4 recording.

Viewers share on-demand PNG capture per device, with one pending frame request
per viewer. Ready devices take turns in arrival order across four host screenshot
slots. Pending frames can wait up to three minutes. A transient screenshot
failure is retried twice with 100 ms and 250 ms backoff. Backoff and waiting use no slot.
A native command keeps its slot until exit, even after all its viewers leave.
If the deadline expires or the retries fail, the session ends with
`display_capture_unavailable`. The dashboard gives the reason and offers
Reconnect. A provider-confirmed stop or deletion ends the display for that boot
immediately. Revocation and private output queue overflow also disconnect
immediately. Adapter fixtures cover retries, confirmed stops, contention,
cancellation and overflow. Slow-reader behavior across the full
network relay remains unverified.

Local display connections and outbound broker workers now use the same
runner-owned input arbiter. New viewers start view-only; Take control waits for
the runner's acknowledgement. Other viewers cannot bypass that state with raw
RFB input. Release/disconnect resets native held input or cancels an unfinished
simulator gesture. Uncertain resets block further ownership until boot recovery
is positively established. See [display ownership](access-transport.md#display-ownership)
for the protocol, receipt and fixture verification limits. Queued discrete input
now acquires the same exclusive claim. The active viewer sends accessibility
actions through its owned stream, while read-only inspection remains independent.
Receipt inspection is read-only and never retries input. The updated Linux helper
reports definite target-validation refusals separately from uncertain execution;
older guest helpers require an explicit update before relying on that distinction.

## Image revision availability

A host may set `offerTemplateRevisions` to keys such as
`ubuntu-desktop@3:arm64`. Only those installed definitions are offered for new
creation; other configured revisions remain available to reconcile existing
assignments. Public immutable definitions and machine ownership must still match.
This compatibility setting is not a substitute for the planned base/derived image
catalogue or VM-to-image capture workflow.


## Streaming file API

Attached local providers expose `POST /api/v1/machines/{id}/files/upload` with a
raw file body, `Content-Length`, a percent-encoded guest path in
`X-Canaveral-Path`, and `X-Canaveral-App` for iOS app containers. The endpoint
streams in bounded buffers and has no total file-size limit. Administrator
credentials or same-origin account cookies authorize access; cookie writes retain
CSRF checks and active transfers recheck authorization. No upload is automatically
retried after an uncertain response.

Each upload authorization callback checks the attached machine/lease even while
the account lookup is cached for one second. The cache uses suspend-aware elapsed
time on macOS/Linux. Uploads and downloads recheck after a blocking source read
and before forwarding its bytes. A cancelled local atomic upload retains the old
destination and removes its temporary; a cancelled download closes its source and
ends short rather than forwarding the late bytes. A guest upload whose response
arrives after authorization ends is uncertain: publication may already have
occurred, so it receives no success acknowledgement and is not automatically replayed.

Downloads use `GET /api/v1/machines/{id}/files/download/{destination}`, where
`destination` is URL-safe base64 of JSON `{ "path": "...", "app": "..." }`.
They stream to the browser download manager. The destination contains file
metadata, never credentials. The dashboard verifies source identity before success
headers (including empty files), then holds back the final block until a second
verification succeeds. Replacement or in-place mutation detected by the provider
ends the response short; earlier bytes cannot be retracted. Authorization is
checked again after verification, since the check can block. This is a metadata
consistency check, not an immutable filesystem snapshot or a browser-side digest.
Sources without verifiable identity are refused before file delivery. Older Linux
guest helpers need an explicit update. The Android adapter now checks device,
inode, mode, size and nanosecond modification/change timestamps. Its guest script
opens the file once and checks both that descriptor and the path before emitting
a per-transfer completion marker. The host strips and verifies the marker before
reporting completion, and checks path identity again. No host-side file copy or
total size cap is added. Android images without the required `stat` timestamp
format or descriptor support fail verification; native acceptance remains open.
The marker is necessary because [ADB's legacy exec-out implementation](https://android.googlesource.com/platform/packages/modules/adb/+/882334464c178849d2322711424d2836d4593fe4/client/commandline.cpp)
does not carry the remote command's exit status. A successful host process alone
cannot acknowledge a complete download. Fixture scripts cover replacement,
in-place changes, failed reads, excess bytes, missing markers and completion
timeouts, including the RunnerSession finish/digest path. They do not contact an
emulator. Android upload durability remains a separate gate. A
[native upload helper](android-transfer.md) now has cross-built artifacts and
configured provider/worker/SDK fixture coverage; native acceptance remains pending.

iOS streaming uses directory descriptors and refuses
symlink traversal outside the selected app container. The legacy JSON `push` and
`pull` operations retain their bounded control-message envelopes; the drive UI
uses the streaming endpoints instead.

Shell I/O uses the shell manager's own locks, so slow accessibility or UI actions
do not hold the guest server's general control lock ahead of terminal reads and
writes. Failed SSH forwarding attempts use exponential retry backoff from two to
sixty seconds; a successful guest response clears it. This avoids repeatedly
opening clients while a guest SSH service is unavailable. These changes apply to
the current helper payload; existing guests retain their installed helper until
explicitly updated or recreated.

Closing simultaneous PTYs signals them as a batch and waits outside the session
manager lock, so another terminal can continue reading and writing during the
termination grace period. A process whose termination is uncertain remains in
the closing registry for retry; it is not reported as successfully closed.

## Guest service bundle prerequisites

Prepared Linux bases must provide Node.js 24 or later at `/usr/local/bin/node`. Guest recipes verify that interpreter before service readiness; distribution `nodejs` packages are not used as an implicit version source. Build the TypeScript service bundle with `node script/build_guest_bundle.mjs`, supplying Linux ELF helpers for the target architecture. The private operator bundle supports up to 4096 files and 128 MiB; public preparation payload limits remain 100 files and 200 KB. Native AT-SPI requires a glibc-linked helper, libatspi, GLib/GObject and the desktop session bus.
