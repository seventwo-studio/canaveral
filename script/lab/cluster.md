# Three-guest Linux cluster rehearsal

This is a recipe. Run it once the pinned daemon ref supplies the cluster
and service commands. The named placeholders below are deliberately
non-executable.

## Provision and build

Set `CANAVERAL_LAB_PROFILE=cluster` and set `CANAVERAL_LAB_HOME` to a new,
short, absolute, dedicated directory. Use the same values in each terminal.
The profile gives each guest 2 vCPUs, 4 GiB RAM and a 16 GiB sparse disk.
The three-guest total is 6 vCPUs, 12 GiB RAM and up to 48 GiB of disk.
The guard reserves four logical CPUs and 8 GiB for a host build worker,
keeps 50 GiB free on the Lima volume, and requires one-minute load below 12.

```sh
lab=script/lab/lab
# SOURCE is the trusted source worktree. REF is the full daemon commit SHA.
for guest in cnv-lab-c1 cnv-lab-c2 cnv-lab-c3; do
  "$lab" create "$guest"
  "$lab" sync "$guest" "$SOURCE" "$REF"
  "$lab" run "$guest" -- cargo build --locked -p canaverald
  "$lab" container-runtime "$guest"
done
```

The hosted container fixture reads the ARM64 entries in the synced pin
manifest. At the container ref used to develop this recipe they are
containerd **2.4.2** and runc **1.5.3**. The guest installer verifies the
release byte counts and SHA-256 digests, then installs containerd, ctr,
containerd-shim-runc-v2 and runc under `/opt/canaveral-container-runtime`.
The guest needs Ubuntu ARM64, cgroup v2 with CPU, memory and PID controllers,
overlayfs, and the ext4 and loop-mount tools for a bounded engine root.
Use a private Unix socket, a bounded engine filesystem, and a separate
journal filesystem as in the hosted setup. The fixture's fault-injection
wrapper and test binary are only for hosted tests.

## Form the cluster and prove HTTP reachability

1. Use `lab run` with `ip -br -4 addr show` in each guest to record its
   lab-network address.
2. In each guest, prepare private run, state and journal directories and a
   bounded ext4 engine mount. Write a containerd version-3 config with
   `root` set to that mount, `state` set to the guest state directory and
   `[grpc]` `address` set to the private Unix socket. Disable the CRI image,
   CRI runtime and NRI plugins as in the hosted fixture. Run
   `/opt/canaveral-container-runtime/bin/containerd --config CONFIG` as a
   temporary root process inside the guest, with the pinned bin directory
   first on its PATH. Verify the socket with the pinned `ctr --address SOCKET version`.
   Keep process handles for teardown. No system service is installed.
3. **DAEMON PLACEHOLDER** Start control on guest 1. Issue separate join
   tokens, then join guests 2 and 3 over the lab network. Pass tokens
   privately and omit them from evidence.
4. **DAEMON PLACEHOLDER** Show the member view from each guest and confirm
   all three see the same members and readiness.
5. **DAEMON PLACEHOLDER** Deploy a hello-world service using a verified
   `registry/path@sha256:<64 hex digits>` ARM64 image. Record the pinned
   digest, wait for the service to become ready, and record its peer-
   reachable HTTP endpoint and the guest-loopback listener for forwarding.
6. From a peer guest, use `lab run` and curl against the service endpoint.
   Record the HTTP status and require exactly 200.
7. In a separate Mac terminal, open a foreground tunnel with
   `lab forward cnv-lab-c1 18080 GUEST_HTTP_PORT` (use the actual serving
   guest and guest-loopback port). Fetch from `http://127.0.0.1:18080` on
   the Mac and require exactly 200. Stop the foreground tunnel with Ctrl-C.
8. **DAEMON PLACEHOLDER** Remove the service and verify it is gone. Stop
   the temporary daemon and containerd processes and release guest mounts
   and cgroups. Stop the three lab guests and destroy only these disposable
   guests after retaining the evidence.
