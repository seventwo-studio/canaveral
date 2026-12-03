# Canaveral OS

Prototype. Canaveral OS is the dedicated-node installation path from
[host installation paths](host-installation-paths.md): an image-based Linux
appliance whose OS, bundled runtime and updates Canaveral owns. canaverald
itself stays portable to any supported host; the OS only adds a guaranteed
platform and control over boot, updates and configuration.

The prototype in [`tools/canaveral-os/`](../tools/canaveral-os) proves the
A/B update and rollback mechanism on Debian 13 arm64. It is not a product
image: it is unsigned, has a lab shell and does not run canaverald.

## Decision

Proposed direction, chosen for the prototype on 3 December 2026:

- **Base:** Debian 13 (trixie) packages. They provide the kernel, systemd,
  QEMU, libvirt and security updates under community governance, on x86_64
  and arm64 from one source. Canaveral owns the image, signing, slots,
  extensions and release channels.
- **Build:** [mkosi](https://github.com/systemd/mkosi) assembles the image
  from packages. No from-source distribution toolchain.
- **Updates:** `systemd-sysupdate` writes each release into the inactive root
  slot and adds its unified kernel image (UKI). systemd-boot boot counting
  trial-boots it and falls back on failure.
- **Shape:** a minimal core with per-node `systemd-sysext` extensions (GPU
  drivers, optional kubelet, time-boxed debug) and management only through
  canaverald, with no SSH, getty or shell. The prototype keeps a serial shell
  for the lab.

Considered and not chosen:

| Option | Why not |
| --- | --- |
| Fork of Talos with Kubernetes removed | Talos ships no QEMU, libvirt, OVMF, swtpm or Node; Canaveral would package and patch them in Talos's from-source toolchain. Talos has no systemd, which libvirt supervision relies on. Kubernetes is built into machined, its configuration and PKI, so every upstream release needs a rebase. |
| Talos | Kubernetes only; no host libvirt. |
| Flatcar | A/B and sysext exist, but QEMU and libvirt are not in its base and changing the core means its Gentoo-based SDK. Runner-up. |
| Fedora or CentOS bootc | Viable; ostree deployments instead of per-node extensions and a second distribution family next to the Debian guest images. |
| NixOS, Ubuntu Core | No signed-slot and verity model; snap store dependency. |

## Layout

| Partition | Label | Contents |
| --- | --- | --- |
| ESP | `esp` | systemd-boot and one UKI per installed release in `EFI/Linux/` |
| Root slot A | `canaveral_<version>` | Read-only erofs root of a release |
| Root slot B | `_empty` until the first update | The other release |
| State | `canaveral-var` | `/var`: identity, credentials, receipts, workload data. Never replaced by an update. |

Each UKI carries `root=PARTLABEL=canaveral_<version>` on its kernel command
line, so a kernel only boots its own root. Signing the UKI will make that
binding tamper-proof. The partition layout is fixed when the image is
installed; the prototype writes it at build time.

## Release and update

A release is a version number, a root partition image and a UKI built from
the same configuration:

```sh
mkosi --image-version=2 build   # canaveral_2.root-arm64.raw, canaveral_2.efi
```

The node's `/usr/lib/sysupdate.d/` transfers fetch both from a static mirror
with a `SHA256SUMS` index:

1. The root image goes into the slot that does not hold the booted release
   (`ProtectVersion=%A`).
2. The UKI is installed as `canaveral_<version>+3-0.efi`: three boot tries.
3. On reboot systemd-boot picks the newest entry and decrements its counter.
4. `canaveral-health.service` runs before `boot-complete.target`. If it
   passes, `systemd-bless-boot` renames the UKI to `canaveral_<version>.efi`
   and the release is committed. If it fails, `FailureAction=reboot` reboots
   and uses another try.
5. When the tries run out the entry becomes `canaveral_<version>+0-3.efi`,
   sorts last, and systemd-boot boots the previous release without help
   from userspace.

The sysupdate timers Debian enables are disabled in the image: the controller
decides when a node updates and reboots, after a drain, following the
[rollout proposal](host-installation-paths.md#automatic-os-rollout-proposal).

## Lab

The lab runs nodes as QEMU/KVM virtual machines inside a Debian 13 Lima VM
with nested virtualization. It runs on an Apple silicon Mac with an M3 or
later chip; the scripts inside the lab VM also run on any arm64 Linux host
with KVM.

```sh
tools/canaveral-os/lab/lab-vm.sh create          # on the Mac
limactl shell canaveral-os-lab                   # then, inside the lab VM:
sh /src/tools/canaveral-os/lab/build.sh 1
sh /src/tools/canaveral-os/lab/build.sh 2
sh /src/tools/canaveral-os/lab/build.sh 3 --broken
sh /src/tools/canaveral-os/lab/scenario.sh
tools/canaveral-os/lab/lab-vm.sh delete          # on the Mac, when done
```

`build.sh 3 --broken` builds a release that is identical except that its
health probe fails. `scenario.sh` installs release 1 on a fresh node, writes a
marker to `/var`, updates to 2, then to 3, and fails unless every check below
holds.

## Dev loop

The dev loop is for iterating on canaverald and on the OS userspace together,
without rebuilding disk images or rebooting VMs. It runs the image's `dev`
profile as a `systemd-nspawn` container inside the lab VM:

- canaverald runs from the source checkout, which is bind-mounted read-only at
  `/src`, in [standalone mode](standalone-host.md) with an owner-only local API.
- The container creates its own `/dev/kvm` and `/dev/vhost-net` nodes, so
  canaverald's libvirt module can boot real VMs. Bind-mounting the lab's nodes
  is not safe: the image's `static-nodes-permissions.conf` chgrps `/dev/kvm`
  to the container's `kvm` group, which changed the shared node's group in the
  lab VM and locked the VM lane out of KVM.
- The image stays read-only under a throwaway overlay (`--volatile=overlay`).
  canaverald state and VM disks are bind mounts on the lab disk.

The `dev` profile (`tools/canaveral-os/mkosi.profiles/dev/`) adds the
following to the product image. It is never shipped.

- **Packages:** libvirt, QEMU and its firmware and ROMs, `swtpm`, and debug
  tools.
- **Node.js 24.11.0:** the same pinned and checksummed release the guest
  builder uses.
- **Units:** `canaverald-dev.service`, plus a unit that starts libvirt's
  default network.
- **VM storage:** the group and directory required by
  [libvirt VM storage](running.md#libvirt-vm-storage).

From the Mac, with the lab VM created once (`tools/canaveral-os/dev lab`, which
also updates an existing lab's packages). The wrapper refuses a lab VM that
mounts a different checkout at `/src`. The local API credential stays inside
the container as a mode 0600 header file, and API paths are checked before
they reach the container.

```sh
tools/canaveral-os/dev                # build canaverald, restart it, print /v1/host
tools/canaveral-os/dev os             # rebuild the dev image and reboot the container
tools/canaveral-os/dev logs           # canaverald's journal
tools/canaveral-os/dev api /v1/host/modules
tools/canaveral-os/dev template       # add a Debian 13 arm64 cloud image template
tools/canaveral-os/dev post /v1/machines '{"id":"<uuid>","name":"vm","templateId":"linux-server"}'
tools/canaveral-os/dev sh virsh -c qemu:///system list
tools/canaveral-os/dev reset          # stop, delete dev state and VM disks
tools/canaveral-os/dev vm             # full lane: build releases 1-3, run the A/B scenario
```

Changes to the kernel, initrd, partitions, boot or updates still need the full
VM lane. The container has no slots, and it masks the `/var` and ESP mounts
and the health probe.

Measured on 3 December 2026, on the same Mac and lab VM as the evidence below:

| Change | Command | Time to a running result |
| --- | --- | --- |
| canaverald source | `dev` | 7 s: incremental `tsc` on the Mac, daemon restart, local API answers. The new build was confirmed in the running container. |
| OS userspace: units, config, presets | `dev os` | 4 to 9 s: mkosi reuses its cached package tree |
| OS packages | `dev os` | About 30 s with cached packages, about 90 s cold |
| First dev image | `dev up` | About 35 s |
| Full A/B scenario | `dev vm` | About 10 minutes |

In the container, canaverald's libvirt module reported `ready`. A
`POST /v1/machines` with the Debian template had the VM `running` within 5 to
6 s, under KVM nested inside the lab VM. The dev loop surfaced these findings:

- **Debian package scripts enable libvirt's TCP and TLS sockets.** The base
  image now disables them in `mkosi.finalize` and in its preset. The preset
  matters because a first boot with a writable `/etc` reapplies presets.
- **mkosi does not install Debian `Recommends`.** QEMU needed `ipxe-qemu` for
  its virtio network ROM. The product image must list every runtime
  dependency.
- **canaverald on Linux, standalone (not native acceptance):** a graceful
  `lifecycle/stop` of the Debian cloud guest stayed `stopping` for more than 4
  minutes. Local libvirt machines offer only `start` and `stop`, not `delete`.
  Both are for the pending Linux trial of the standalone host.

The dev container runs canaverald as root with KVM access. It
does not test the service account, the systemd hardening or the product
image's boot, so it is not acceptance evidence.

## Evidence

Lab run on 3 December 2026, on an Apple M4 Max running a Lima vz VM (Debian
13, systemd 257, QEMU 10.0, edk2 without Secure Boot) with one 2-vCPU, 2 GiB
node. `scenario.sh` passed:

| Step | Observed |
| --- | --- |
| Install release 1 | Booted from `canaveral_1`, `/var` on `canaveral-var`, root read-only, health probe passed, sysupdate timers disabled |
| Update to 2 | sysupdate wrote slot B and staged `canaveral_2+3-0.efi` (checked before the reboot); the trial boot passed its probe and `systemd-bless-boot` renamed it to `canaveral_2.efi`; the `/var` marker survived |
| Update to broken 3 | sysupdate replaced release 1 in slot A, protecting the running 2. Release 3 was staged as `canaveral_3+3-0.efi`, booted 3 times (counted from its kernel command line) and failed its probe each time; systemd-boot then booted release 2 by itself, the entry was left as `canaveral_3+0-3.efi`, and the `/var` marker survived |

Sizes: the root slot is 2 GiB with about 200 MB of erofs data, and the UKI is
147 MB. The prototype downloads the full uncompressed slot image on update;
zstd reduces it to about 160 MB.

## Gaps

None of the following is implemented or verified:

- **Signing and integrity:** UKIs are not signed, the root has no dm-verity,
  Secure Boot is off and `SHA256SUMS` is not signed (`--verify=no`). Signing
  out-of-tree modules such as NVIDIA's requires a kernel built with
  Canaveral's key.
- **TPM:** no measured boot, no TPM-sealed `/var` encryption, no attestation.
- **Extensions:** no `systemd-sysext` images, so no GPU drivers, kubelet or
  debug extension, and no per-node selection.
- **canaverald:** not in the product image; only the dev profile runs it, from
  a source checkout. Debian 13 ships Node.js 20 and canaverald needs Node.js
  24, so the product image will need Canaveral's managed runtime. The health
  probe checks the slot layout only; workload, KVM and GPU probes are open.
- **Controller:** no controller-driven rollout, drain, commit after
  reconciliation or admission fence. Updates are started by hand in the lab.
- **Installer:** no installer or disk confirmation; the lab copies the built
  disk image.
- **Untested failure paths:** an update interrupted mid-write, a kernel or
  initrd that hangs or panics before the health probe, a full ESP, and power
  loss during the blessing rename. Only a probe that fails cleanly was tested.
- **Platforms:** arm64 in a VM only. x86_64, real firmware, GPUs, NICs and
  disks are untested.
- **Efficiency:** uncompressed downloads, no delta updates, a 147 MB UKI with
  a generic initrd, and Debian packages are not pinned to a snapshot.
- **Product shape:** the image still has a serial root shell, bash and dpkg
  metadata.
