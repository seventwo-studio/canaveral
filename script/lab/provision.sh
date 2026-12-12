#!/usr/bin/env bash
# Executed inside the disposable Linux guest.
set -euo pipefail

lab=/opt/canaveral-lab
packages=(
  build-essential ca-certificates curl xz-utils git jq pkg-config
  iproute2 iputils-ping kmod tcpdump wireguard-tools xxd
  qemu-system-arm qemu-utils busybox-static cpio
)
if [[ ${1:-default} == cluster ]]; then
  packages+=(e2fsprogs util-linux nftables conntrack iputils-arping)
fi
sudo -n env DEBIAN_FRONTEND=noninteractive apt-get update
sudo -n env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "${packages[@]}"

if [[ ${1:-default} == cluster ]]; then
  # The routed mesh needs forwarding between the guest NIC and its owned veth.
  mesh_sysctl=/etc/sysctl.d/90-canaveral-lab-mesh.conf
  printf 'net.ipv4.ip_forward = 1\n' | sudo -n tee "$mesh_sysctl" >/dev/null
  sudo -n chmod 0644 "$mesh_sysctl"
  sudo -n sysctl -p "$mesh_sysctl"
fi

sudo -n install -d -m 0755 -o "$(id -u)" -g "$(id -g)" "$lab"
mkdir -p "$lab/bin" "$lab/source" "$lab/target" "$lab/cargo" "$lab/rustup"

node_version=24.11.0
node_dist="node-v$node_version-linux-arm64"
download=$(mktemp -d)
trap 'rm -rf "$download"' EXIT
(
  cd "$download"
  base="https://nodejs.org/dist/v$node_version"
  curl -fsSL --retry 3 -O "$base/SHASUMS256.txt"
  curl -fsSL --retry 3 -O "$base/$node_dist.tar.xz"
  grep -E "  $node_dist\.tar\.xz$" SHASUMS256.txt | sha256sum --strict -c -
  tar -xJf "$node_dist.tar.xz" -C "$lab"
)
ln -sfn "$lab/$node_dist/bin/node" "$lab/bin/node"
ln -sfn "$lab/$node_dist/bin/npm" "$lab/bin/npm"
ln -sfn "$lab/$node_dist/bin/npx" "$lab/bin/npx"

export CARGO_HOME="$lab/cargo" RUSTUP_HOME="$lab/rustup"
if [[ ! -x "$CARGO_HOME/bin/rustup" ]]; then
  curl -fsSL --retry 3 -o "$download/rustup.sh" https://sh.rustup.rs
  bash "$download/rustup.sh" -y --profile minimal --default-toolchain none --no-modify-path
fi
printf '%s\n' 'Canaveral lab tools ready. Cargo reads rust-toolchain.toml from the synced tree.'
