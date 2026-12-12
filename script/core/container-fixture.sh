#!/usr/bin/env bash
# Source inside the native hosted job. Own a separate containerd socket and state.
set -euo pipefail

downloads=$(mktemp -d)
CNV_CONTAINER_FIXTURE=$(sudo mktemp -d /var/lib/canaveral-container.XXXXXXXX)
export CNV_CONTAINER_FIXTURE
fixture=$CNV_CONTAINER_FIXTURE
namespace=org-00000000000000000000000000000001
socket=$fixture/run/containerd.sock
engine=
cgroup="/sys/fs/cgroup/canaveral-${fixture##*.}"
cgroup=${cgroup,,}


fixture_ctr() {
  sudo -n "$fixture/bin/ctr" --address "$socket" --timeout 5s --namespace "$namespace" "$@"
}
cleanup_container_fixture() {
  local result=$?
  trap - EXIT
  if [[ -n "$engine" ]]; then
    if (( result != 0 )) || [[ ${CNV_CONTAINER_FIXTURE_LOGS:-0} == 1 ]]; then
      # Keep the shim files that remain. Containerd also forwards live shim logs.
      printf '%s\n' '--- shim and runc diagnostics ---' >&2
      sudo find "$fixture/state" -type f \( -name log.json -o -name log \) \
        -print -exec tail -c 8192 -- {} \; >&2 || true
      sudo tail -c 8192 -- "$fixture/runc.stderr" >&2 || true
    fi
    if (( result != 0 )); then
      local task
      while IFS= read -r task; do
        [[ -n "$task" ]] || continue
        fixture_ctr tasks kill --signal SIGKILL --all -- "$task" || true
        fixture_ctr tasks delete --force -- "$task" || true
      done < <(fixture_ctr tasks list --quiet || true)
    fi
    sudo -n kill -TERM "$engine" 2>/dev/null || true
    wait "$engine" 2>/dev/null || true
    if (( result != 0 )) || [[ ${CNV_CONTAINER_FIXTURE_LOGS:-0} == 1 ]]; then
      printf '%s\n' '--- containerd and forwarded shim logs ---' >&2
      cat "$downloads/engine.log" >&2
    fi
    if (( result != 0 )); then
      sudo tail -c 4096 -- "$fixture/runc.stderr" 2>/dev/null |
        awk 'NF && $0 != "fixture rejected runc create before execution" { line=$0 }
             END { if (line != "") print "Final runc/workload stderr: " line }' >&2 || true
    fi
  fi
  # A panic can leave namespace pins mounted even after the engine exits.
  # Limit unmounts to worker queues created by the native executor fixture.
  sudo -n bash -c '
    result=0
    for pin in "$1"/host-executor/run-*/{,unaccepted/}queue/*/netns; do
      if mountpoint -q -- "$pin"; then
        umount -- "$pin" || result=1
      fi
    done
    exit "$result"
  ' fixture-cleanup "$fixture" || result=1
  sudo umount -- "$fixture/root" 2>/dev/null || true
  sudo find "$cgroup" -depth -type d -exec rmdir -- {} + 2>/dev/null || true
  sudo rm -rf -- "$fixture" || result=1
  rm -rf -- "$downloads"
  exit "$result"
}
trap cleanup_container_fixture EXIT

pins=crates/host-installer/src/pins.json
arch=$(uname -m)
fetch_pin() {
  local name=$1 url digest bytes
  url=$(jq -er --arg arch "$arch" --arg name "$name" '.[$arch][] | select(.name == $name) | .url' "$pins")
  digest=$(jq -er --arg arch "$arch" --arg name "$name" '.[$arch][] | select(.name == $name) | .sha256' "$pins")
  bytes=$(jq -er --arg arch "$arch" --arg name "$name" '.[$arch][] | select(.name == $name) | .bytes' "$pins")
  curl --fail --location --retry 2 --max-time 120 --output "$downloads/$name" "$url"
  test "$(wc -c < "$downloads/$name" | tr -d ' ')" = "$bytes"
  printf '%s  %s\n' "$digest" "$downloads/$name" | sha256sum --check
}
fetch_pin containerd
fetch_pin runc
sudo install -d -m 0700 -- "$fixture"/{run,journal,state,root}
# The engine's fixed-size ext4 image and the journal use different devices.
truncate -s 256M -- "$downloads/cache.ext4"
mkfs.ext4 -q -F "$downloads/cache.ext4"
sudo mount -o loop,nodev,nosuid -- "$downloads/cache.ext4" "$fixture/root"
sudo chmod 0700 -- "$fixture/root"
printf '%s\n' '+cpu +memory +pids' | sudo tee /sys/fs/cgroup/cgroup.subtree_control >/dev/null
sudo mkdir -- "$cgroup"
printf '%s\n' "$cgroup" | sudo tee "$fixture/cgroup" >/dev/null
cc -std=c17 -O2 -Wall -Wextra -Werror -static -o "$downloads/isolation" crates/canaveral-container/tests/fixtures/isolation.c
"$downloads/isolation" --baseline
sudo install -m 0755 -- "$downloads/isolation" "$fixture/isolation"
cc -std=c17 -O2 -Wall -Wextra -Werror -static -o "$downloads/registry-hello" crates/canaveral-container/tests/fixtures/registry_hello.c
sudo install -m 0755 -- "$downloads/registry-hello" "$fixture/registry-hello"
GOTOOLCHAIN=local GO111MODULE=off go build -trimpath -o "$downloads/tar-header" crates/canaveral-container/tests/fixtures/tar_header.go
sudo install -m 0755 -- "$downloads/tar-header" "$fixture/tar-header"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 \
  -subj /CN=Registry-Fixture-CA -addext basicConstraints=critical,CA:TRUE \
  -keyout "$downloads/registry-ca.key" -out "$downloads/registry-ca.pem"
openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
  -subj /CN=127.0.0.1 -keyout "$downloads/registry.key" -out "$downloads/registry.csr"
printf '%s\n' 'subjectAltName=IP:127.0.0.1' 'extendedKeyUsage=serverAuth' > "$downloads/registry.ext"
openssl x509 -req -CA "$downloads/registry-ca.pem" -CAkey "$downloads/registry-ca.key" \
  -CAcreateserial -days 1 -in "$downloads/registry.csr" -extfile "$downloads/registry.ext" \
  -outform DER -out "$downloads/registry-cert.der"
openssl pkcs8 -topk8 -nocrypt -in "$downloads/registry.key" -outform DER -out "$downloads/registry-key.der"
sudo install -m 0600 -- "$downloads"/registry-{ca.pem,cert.der,key.der} "$fixture"
sudo tar -xzf "$downloads/containerd" --no-same-owner -C "$fixture"
sudo install -m 0755 "$downloads/runc" "$fixture/bin/runc.real"
cat >"$downloads/diagnostic-runc" <<'RUNC'
#!/usr/bin/env bash
set -euo pipefail
bin=${BASH_SOURCE[0]%/*}
fault=$bin/../fail-runc-create
for arg in "$@"; do
  if [[ $arg == create && -f $fault ]]; then
    read -r remaining < "$fault"
    if (( remaining == 0 )); then
      rm -- "$fault"
      printf '%s\n' 'fixture rejected runc create before execution' | tee -a "$bin/../runc.stderr" >&2
      exit 1
    fi
    printf '%d\n' "$((remaining - 1))" > "$fault"
    break
  fi
done
exec "$bin/runc.real" "$@" 2> >(tee -a "$bin/../runc.stderr" >&2)
RUNC
sudo install -m 0755 "$downloads/diagnostic-runc" "$fixture/bin/runc"
for tool in ctr containerd-shim-runc-v2 runc; do
  sudo sha256sum "$fixture/bin/$tool" | cut -d ' ' -f1 | sudo tee "$fixture/$tool.sha256" >/dev/null
done
jq -er --arg arch "$arch" '.[$arch][] | select(.name == "containerd") | .version' "$pins" |
  sudo tee "$fixture/version" >/dev/null
cat <<CONFIG | sudo tee "$fixture/config.toml" >/dev/null
version = 3
root = "$fixture/root"
state = "$fixture/state"
disabled_plugins = ["io.containerd.cri.v1.images", "io.containerd.cri.v1.runtime", "io.containerd.nri.v1.nri"]

[grpc]
  address = "$socket"

[debug]
  level = "debug"
CONFIG
# Snapshot root directories need to be traversable by the OCI workload UID.
# The fixture root and socket directory enforce the outer host boundary.
# The unprivileged runner owns the diagnostic log, so it opens the redirect.
# shellcheck disable=SC2024
sudo -n bash -c 'umask 022; export PATH="$1/bin:$PATH"; exec "$1/bin/containerd" --config "$1/config.toml"' bash "$fixture"   >"$downloads/engine.log" 2>&1 &
engine=$!
deadline=$((SECONDS + 30))
until fixture_ctr version >/dev/null 2>&1; do
  kill -0 "$engine" && (( SECONDS < deadline )) || exit 1
done
sudo chmod 0600 "$socket"

check_container_fixture_cleanup() {
  test -z "$(fixture_ctr tasks list --quiet)"
  test -z "$(fixture_ctr containers list --quiet)"
  fixture_ctr snapshots ls | awk 'NR > 1 && $1 ~ /^cnv-/ { exit 1 }'
}
