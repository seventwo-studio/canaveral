# Cold storage trial with an Apple Linux machine, 30 November 2026

## Setup

One Apple silicon Mac Studio (M4 Max, 36 GB) ran macOS 27.2.1. The
controller and the host ran together through `canaveral local` with a
physical host configuration (`machine-host.json`), an isolated state
directory and loopback HTTP. They were built from the cold-storage host and
controller branches before those were merged, at three revisions: `939a114`
with `a9b67a6`, `5ad3f60` with `4dbeeb5`, and `8377515` with `4dbeeb5`. The
state directory, the store and the host identity were kept across the three
builds. The Swift VM runner was the
signed runner of the 0.8.0 host. The native helper was rebuilt from the
branch because parking uses its new assignment quarantine mode.

The store was a `directory` store on a separate APFS volume, a mounted
sparse disk image on the same physical disk. No S3 server took part. The
machine was an unowned administrative Linux desktop from the CI desktop
image (2 CPU, 4 GiB RAM, 32 GiB raw disk, cloud-init preparation and guest
access). Guest callbacks reached the loopback controller through a TCP
forwarder on the VM network gateway address. The operator credential issued
every request through the CLI.

SHA-256 digests, modes and sizes of every file in the machine's storage and
assignment directories were taken with `openssl` before parking and after
restore, independently of Canaveral. A 64 MiB file of random bytes was
written inside the guest before the first stop.

## Park

- The stopped machine held 3.19 GiB of allocated disk for a 32 GiB image.
  `capabilities.park` became true once the stop was confirmed.
- Park reached `parked` with local removal complete in 146 seconds: about
  120 seconds for upload and read-back, the rest for removal. The archive
  was 1.38 GB in about 250 objects for 34.4 GB of logical file contents.
- Both the storage directory and the assignment directory were gone, the
  host's disk reservation went from 32 GiB to 0, and the machine stayed in
  inventory as `parked`.
- A park requested while another process still had the disk image open
  for reading was refused with `conflict`. The host had reported the
  machine `unknown` for those seconds because it could not prove closed
  handles. The request succeeded once the reader had finished.

## Restore

- Restore reached `stopped` in 29 seconds and finished archive deletion and
  fence release 6 seconds later. Later runs took 36 and 7 seconds, then 27
  and 6 seconds. The reservation returned to 32 GiB at admission.
- In the first two runs every archived file was byte-identical with the
  same mode. The third run was checked through the guest only. The excluded
  runtime files (`runner.log`, `runner-launch.json`, `status.json`,
  `shutdown.request`, `apple-boot-request.json`, `known_hosts`,
  `preparation-timing.json`) were absent, as specified.
- The restored image occupied 3.75 GiB, against 3.19 GiB before parking.
  Restored files are sparse at 16 MiB chunk granularity only.
- The restored machine started normally and was ready 25 to 29 seconds
  later in each run. Inside the guest the random file had the same digest,
  `/etc/machine-id` and the host name were unchanged, the guest kept its
  address, strict SSH host key checking against the recreated `known_hosts`
  passed, and the guest service was active.
- The archive prefix was removed from the store after restore.
- After its park and restore cycles the machine was deleted through the
  ordinary administrative route. Storage and reservation were released.

## Park abort and parked delete

- A park abort requested 25 seconds into an upload completed in 3 to 5
  seconds. The machine returned to `stopped` with its files intact and its
  reservation held, and it could be parked again.
- At the first revision the abort left the partial upload behind as a
  tombstoned prefix (107 objects, 649 MB) although the store was healthy.
  After the fix the same abort deleted its 154 uploaded objects and
  reported `uploadDisposition: "deleted"`.
- A parked machine was deleted in 14 seconds. It left inventory, the
  reservation stayed at 0 and its archive prefix was removed.
- The journal of a settled machine compacted to its state file, the work
  database and one final receipt per generation.

## Sparse restore experiment

An intermediate revision skipped all-zero 64 KiB blocks while staging. The
restored image then occupied 5.9 GiB. A direct measurement on the same
volume (2 GiB file, final truncate, `fsync`) explains it:

| Write pattern | Written | Allocated |
| --- | --- | --- |
| 16 MiB every 64 MiB | 512 MiB | 512 MiB |
| 1 MiB every 16 MiB | 128 MiB | 2048 MiB |
| 64 KiB every 16 MiB | 8 MiB | 2048 MiB |
| 64 KiB every 1 MiB | 128 MiB | 608 MiB |

APFS kept holes only between large, widely separated writes. The reader
therefore writes whole chunks and skips only chunks without an object. With
that final revision, a park and restore of the 5.9 GiB image returned it at
3.81 GiB.

## Limits

- One machine, one host, one directory store on a local volume. No S3
  server, network mount or second host was involved.
- No crash, daemon restart, controller restart or store outage was induced
  during an operation. Those paths have fixture coverage only.
- Restore abort, abandon and operations on an account-owned machine were
  not exercised natively.
- The controller was the isolated local one, not a deployed controller
  with existing machines, and no upgrade of a database with cold state was
  performed.
