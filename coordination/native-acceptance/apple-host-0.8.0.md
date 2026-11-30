# Canaveral 0.8.0 Apple host trial, 30 November 2026

## Setup

One Apple silicon Mac Studio (M4 Max, 36 GB) ran macOS 27.2.1, Xcode
27.2, Android Emulator 37.2.13 and an idb companion built on 1 November
2026. The Swift VM runner had an Apple Development signature and the
virtualization entitlement. The user LaunchAgent ran `canaverald` first
at `c05a2d2`, then at `fcebb6d`, and finally from the exact `v0.8.0`
tag (`c6697fc`). It retained the identity and state directory of a
legacy 0.5.2 host. No state migration problem was observed.

The controller and dashboard ran in Kubernetes, initially at 0.7.1 and
then at 0.8.0 after its release that day. The controller CLI and documented
HTTP routes used the controller's operator credential to create
machines without an account owner.

## Apple Virtualization and Linux desktop

- With a correctly signed runner, `canaverald runtimes status` initially
  reported `apple-virtualization` as `unknown` with
  `runtime_probe_missing`. The probe ran `/usr/bin/test`. After fix #127,
  the runtime reported `verified`.
- The CI desktop image (2 CPU, 4 GiB RAM, 32 GiB disk) reached `ready`
  with a verified guest connection 31 seconds after creation. Later
  boots took 34 and 25 seconds. The guest advertised desktop stream,
  screenshot, files, shell and accessibility. Stop was confirmed in
  5 seconds on a freshly booted guest. Delete removed storage and
  returned the reservation.
- A Linux desktop of the same kind remained running after about
  eight minutes of waiting for graceful shutdown, following about four
  hours of uptime. The runner remained in `Stopping` across a daemon
  restart, and the controller later showed `starting` after a start
  request. The explicit `POST /v1/machines/{id}/power-off` stopped the VM
  with proof in 5 seconds. It then started normally.

## Android emulator

- Android API 36 Play Store arm64 on a Pixel 9 profile reached `ready`
  41 seconds after creation. An existing device took 34 seconds. The
  device operation API returned a 1080 × 2424 PNG of the home screen. A
  tap opened Chrome, confirmed by a second screenshot. Stop was
  confirmed in 6 seconds, and delete removed the device.
- During the first boot, every poll logged
  `Assignment reconciliation refused: Reserved Android serial is offline or unauthorized; inspect it.`
  The daemon logged 117 lines in about 20 seconds with a 0.25-second poll
  interval. The controller briefly showed `unknown` before `starting`.
- Emulator resident memory was about 5.8 GB with a 3 GiB reservation.

## iOS simulator

- An iPhone 17e on iOS 27.2 reached `ready` 18 seconds after creation
  and took 29 seconds on a second run. Screenshot returned a 1170 × 2532
  PNG.
- Before fix #132, an API tap ended `unknown` with
  “Device command failed; inspect device state before retrying.” The
  idb client matched `--udid` case-sensitively and received the lowercase
  form. The same tap issued directly with the uppercase UDID opened
  Settings. With the fix, an API tap opened Settings, confirmed by
  screenshot, and a text operation succeeded.
- Stop was confirmed in 6 to 10 seconds. Delete removed the simulator
  and its storage directory.

## Controller upgrade and relay capabilities

The host stayed online and its running Linux desktop VM and Android emulator
kept running during the controller upgrade from 0.7.1 to 0.8.0.

On `v0.8.0` the host advertised remote terminal adapters for Android,
Linux and macOS guests, and mobile display adapters for Android and iOS.
Machine-level `remoteTerminal` and `deviceDisplay` were `false` on the
operator-created machines because they had no account owner.

## Open

No dashboard browser interaction ran. Desktop canvas, mobile tap and
type through the display relay, remote terminals with a viewer and live
video playback were outside this trial. Android and iOS leases,
recordings, live video, macOS guests, file transfer, more than two
concurrent workloads, host or controller loss and recovery paths also
remain outside its evidence.
