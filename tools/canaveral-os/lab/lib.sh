# Shared helpers for the Canaveral OS lab. Source from the other lab scripts.
# Helpers take the node name as their first argument and keep their own
# variables prefixed so they never overwrite the caller's.
work=${CANAVERAL_OS_WORK:-$HOME/canaveral-os}
mirror_port=${CANAVERAL_OS_MIRROR_PORT:-8080}

valid_name() { case $1 in ''|*[!A-Za-z0-9-]*) return 1 ;; esac; }
node_dir() { valid_name "$1" || { echo "invalid node name: $1" >&2; return 1; }; echo "$work/nodes/$1"; }

# Boot node NAME from its disk under QEMU/KVM with the serial console on a
# Unix socket (commands) and a log file (output).
node_start() {
  _d=$(node_dir "$1") || return 1
  qemu-system-aarch64 -machine virt -accel kvm -cpu host -smp 2 -m 2048 \
    -drive if=pflash,format=raw,readonly=on,file=/usr/share/AAVMF/AAVMF_CODE.no-secboot.fd \
    -drive if=pflash,format=raw,file="$_d/vars.fd" \
    -drive if=virtio,format=raw,file="$_d/disk.raw" \
    -nic user,model=virtio-net-pci \
    -chardev "socket,id=s0,path=$_d/serial.sock,server=on,wait=off,logfile=$_d/serial.log" \
    -serial chardev:s0 -display none -monitor none \
    -daemonize -pidfile "$_d/qemu.pid"
}

node_stop() {
  _d=$(node_dir "$1") || return 0
  if [ -f "$_d/qemu.pid" ]; then kill "$(cat "$_d/qemu.pid")" 2>/dev/null || true; fi
  rm -f "$_d/qemu.pid"
}

# Send one shell line to the node's serial console.
node_send() {
  _d=$(node_dir "$1") || return 1
  printf '%s\n' "$2" | socat - "UNIX-CONNECT:$_d/serial.sock"
}

# Serial output without carriage returns and terminal escape sequences.
strip_escapes() { tr -d '\r' | sed 's/\x1b\[[0-9;=?!]*[a-zA-Z]//g; s/\x1b\][0-9]*\x07//g'; }

log_size() { _d=$(node_dir "$1") || return 1; wc -c < "$_d/serial.log" 2>/dev/null || echo 0; }

# Serial output of node NAME after byte OFFSET.
node_log() { _d=$(node_dir "$1") || return 1; tail -c +"$(($2 + 1))" "$_d/serial.log" | strip_escapes; }

# Wait until PATTERN appears in the serial log after byte OFFSET.
node_wait() {
  _end=$(( $(date +%s) + ${4:-300} ))
  while [ "$(date +%s)" -lt "$_end" ]; do
    node_log "$1" "${3:-0}" 2>/dev/null | grep -a -q -- "$2" && return 0
    sleep 2
  done
  echo "timeout waiting for: $2" >&2; return 1
}

# Publish release VERSION (root partition + UKI) to the static mirror.
publish() {
  valid_name "$1" || { echo "invalid version: $1" >&2; return 1; }
  _rel=$work/releases/$1
  mkdir -p "$work/mirror"
  cp "$_rel/canaveral_$1.efi" "$_rel/canaveral_$1.root-arm64.raw" "$work/mirror/"
  (cd "$work/mirror" && sha256sum canaveral_* > SHA256SUMS)
}

# Serve the mirror in the foreground of a background job we own.
mirror_start() {
  mkdir -p "$work/mirror"
  busybox httpd -f -p "127.0.0.1:$mirror_port" -h "$work/mirror" &
  echo $! > "$work/mirror.pid"
}
mirror_stop() {
  if [ -f "$work/mirror.pid" ]; then kill "$(cat "$work/mirror.pid")" 2>/dev/null || true; fi
  rm -f "$work/mirror.pid"
}
