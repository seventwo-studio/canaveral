#!/usr/bin/env bash
# Runs inside the guest against the pinned source snapshot.
set -euo pipefail

[[ $(uname -m) == aarch64 ]] || { printf '%s\n' 'The lab runtime requires ARM64 Linux.' >&2; exit 1; }
pins=crates/host-installer/src/pins.json
# Check the synced source before downloading or installing anything.
[[ -f $pins ]] || { printf 'The guest source lacks %s; sync a ref that has the ARM64 runtime pins.\n' "$pins" >&2; exit 1; }
destination=/opt/canaveral-container-runtime
download=$(mktemp -d)
trap 'rm -rf -- "$download"' EXIT

fetch_pin() {
  local name=$1 pin url bytes digest
  pin=$(jq -er --arg name "$name" '.aarch64[] | select(.name == $name)' "$pins")
  url=$(jq -er '.url | select(startswith("https://"))' <<< "$pin")
  bytes=$(jq -er '.bytes' <<< "$pin")
  digest=$(jq -er '.sha256 | select(test("^[a-f0-9]{64}$"))' <<< "$pin")
  curl --proto '=https' --proto-redir '=https' --fail --location --retry 2 --max-time 120 \
    --output "$download/$name" "$url"
  [[ $(wc -c < "$download/$name" | tr -d ' ') == "$bytes" ]]
  printf '%s  %s\n' "$digest" "$download/$name" | sha256sum --check
}

fetch_pin containerd
fetch_pin runc
mkdir "$download/runtime"
tar -xzf "$download/containerd" --no-same-owner -C "$download/runtime" \
  bin/containerd bin/ctr bin/containerd-shim-runc-v2
install -m 0755 "$download/runc" "$download/runtime/bin/runc"
(
  cd "$download/runtime"
  sha256sum bin/containerd bin/ctr bin/containerd-shim-runc-v2 bin/runc > binaries.sha256
)
jq -er '.aarch64[] | select(.name == "containerd") | .version' "$pins" > "$download/runtime/version"
sudo -n bash -euc '
  source=$1
  destination=$2
  [[ ! -e $destination && ! -L $destination ]] || {
    printf "%s\n" "Runtime is already installed. Use a fresh cluster guest for another pin." >&2
    exit 1
  }
  stage=$(mktemp -d /opt/.cnv-runtime.XXXXXXXX)
  trap '\''rm -rf -- "$stage"'\'' EXIT
  install -d -m 0755 "$stage/bin"
  install -m 0755 "$source"/bin/* "$stage/bin/"
  install -m 0644 "$source"/{binaries.sha256,version} "$stage/"
  chmod 0755 "$stage"
  mv -nT -- "$stage" "$destination"
  [[ ! -d $stage ]]
' bash "$download/runtime" "$destination"
printf 'Runtime binaries and checksums ready in %s.\n' "$destination"
