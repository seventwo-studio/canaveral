# Shared helpers for the Canaveral OS lab. Source from the other lab scripts.
work=${CANAVERAL_OS_WORK:-$HOME/canaveral-os}
node_dir() { echo "$work/nodes/$1"; }

# Boot node NAME from its disk under QEMU/KVM with the serial console on a
# Unix socket (commands) and a log file (output).
node_start() {
  dir=$(node_dir "$1")
  qemu-system-aarch64 -machine virt -accel kvm -cpu host -smp 2 -m 2048 \
    -drive if=pflash,format=raw,readonly=on,file=/usr/share/AAVMF/AAVMF_CODE.no-secboot.fd \
    -drive if=pflash,format=raw,file="$dir/vars.fd" \
    -drive if=virtio,format=raw,file="$dir/disk.raw" \
    -nic user,model=virtio-net-pci \
    -chardev "socket,id=s0,path=$dir/serial.sock,server=on,wait=off,logfile=$dir/serial.log" \
    -serial chardev:s0 -display none -monitor none \
    -daemonize -pidfile "$dir/qemu.pid"
}

node_stop() {
  dir=$(node_dir "$1")
  [ -f "$dir/qemu.pid" ] && kill "$(cat "$dir/qemu.pid")" 2>/dev/null || true
  rm -f "$dir/qemu.pid"
}

# Send one shell line to the node's serial console.
node_send() {
  printf '%s\n' "$2" | socat - "UNIX-CONNECT:$(node_dir "$1")/serial.sock"
}

# Wait until PATTERN appears in the serial log after byte OFFSET.
node_wait() {
  log=$(node_dir "$1")/serial.log; pattern=$2; offset=${3:-0}; timeout=${4:-300}
  end=$(( $(date +%s) + timeout ))
  while [ "$(date +%s)" -lt "$end" ]; do
    tail -c +"$((offset + 1))" "$log" 2>/dev/null | strip_escapes | grep -a -q -- "$pattern" && return 0
    sleep 2
  done
  echo "timeout waiting for: $pattern" >&2; return 1
}

log_size() { wc -c < "$(node_dir "$1")/serial.log" 2>/dev/null || echo 0; }

# Publish release VERSION (root partition + UKI) to the static mirror.
publish() {
  rel=$work/releases/$1; mirror=$work/mirror
  mkdir -p "$mirror"
  cp "$rel/canaveral_$1.efi" "$rel/canaveral_$1.root-arm64.raw" "$mirror/"
  (cd "$mirror" && sha256sum canaveral_* > SHA256SUMS)
}

mirror_start() {
  mkdir -p "$work/mirror"
  busybox httpd -p 127.0.0.1:8080 -h "$work/mirror"
}
mirror_stop() { pkill -f "busybox httpd -p 127.0.0.1:8080" || true; }

# Serial output without carriage returns and terminal escape sequences.
strip_escapes() { tr -d '\r' | sed 's/\x1b\[[0-9;=?!]*[a-zA-Z]//g; s/\x1b\][0-9]*\x07//g'; }
