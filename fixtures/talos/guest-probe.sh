#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

socket=/run/libvirt/virtqemud-sock
uri="qemu+unix:///system?socket=$socket"
workspace=/var/lib/libvirt/talos-lab
name=talos-lab-guest
mode="${1:?Pass seed or verify}"
[[ "$mode" == seed || "$mode" == verify ]]

as_daemon() {
  chroot --userspec=10001:10001 --groups=10003 /host /usr/local/bin/virsh -c "$uri" "$@"
}

test -S "/host$socket"
test "$(stat -c '%a:%u:%g' "/host$socket")" = '660:0:10003'
for restricted_socket in /run/libvirt/virtqemud-sock-ro /run/libvirt/virtqemud-admin-sock; do
  test -S "/host$restricted_socket"
  test "$(stat -c '%a:%u' "/host$restricted_socket")" = '600:0'
done
as_daemon list --all
if denied="$(chroot --userspec=10001:10001 --groups=10002 /host /usr/local/bin/virsh -c "$uri" list --all 2>&1)"; then
  echo 'The writable socket accepted a client outside group 10003' >&2
  exit 1
fi
printf '%s\n' "$denied" | grep -F 'Permission denied'
echo 'Verified writable socket access for group 10003 and denial without it'

# Seed the ACL once on the disposable disk. Subsequent probes only read it.
apt-get -qq update
apt-get -qq install --no-install-recommends -y acl
if [[ "$mode" == seed ]]; then
  setfacl -m u:10001:--x,u:10004:--x /host/var/lib
fi
acl="$(getfacl --omit-header --numeric --absolute-names /host/var/lib)"
expected_acl="$(printf '%s\n' 'user::rwx' 'user:10001:--x' 'user:10004:--x' 'group::---' 'mask::--x' 'other::---')"
if [[ "$acl" != "$expected_acl" ]]; then
  printf 'Unexpected /var/lib ACL on %s boot:\n%s\n' "$mode" "$acl" >&2
  exit 1
fi
echo "Verified traversal-only ACL ($mode)"
cleanup() {
  as_daemon destroy "$name" >/dev/null 2>&1 || true
  rm -rf -- "/host$workspace"
}
trap cleanup EXIT

hypervisor=kvm
if [[ ! -c /host/dev/kvm ]]; then
  echo 'Talos has no nested KVM device. Testing QEMU identity and boot using software emulation.'
  hypervisor=qemu
fi
if ! as_daemon domcapabilities --virttype "$hypervisor" > /dev/null; then
  ls -ldnZ /host/var /host/var/lib /host/var/lib/libvirt /host/var/lib/libvirt/qemu
  dmesg | grep -Ei 'avc:.*denied|qmp|kvm' | tail -n 25 || true
  exit 1
fi

install -d -o 10001 -g 10002 -m 2750 "/host$workspace"

# Disposable BIOS disk. Its boot sector writes K to the first serial port and halts.
truncate -s 1M "/host$workspace/boot.raw"
printf '\xba\xfb\x03\xb0\x03\xee\xba\xf8\x03\xb0\x4b\xee\xfa\xf4\xeb\xfd' |
  dd of="/host$workspace/boot.raw" bs=1 conv=notrunc status=none
printf '\x55\xaa' | dd of="/host$workspace/boot.raw" bs=1 seek=510 conv=notrunc status=none
touch "/host$workspace/serial.log"
chown 10001:10002 "/host$workspace/"{boot.raw,serial.log}
chmod 0640 "/host$workspace/boot.raw"
chmod 0660 "/host$workspace/serial.log"

cat >"/host$workspace/domain.xml" <<XML
<domain type="$hypervisor">
  <name>$name</name>
  <memory unit="MiB">128</memory>
  <vcpu>1</vcpu>
  <os>
    <type arch="x86_64" machine="q35">hvm</type>
    <boot dev="hd"/>
  </os>
  <seclabel type="static" model="dac" relabel="no">
    <label>+10004:+10002</label>
  </seclabel>
  <devices>
    <disk type="file" device="disk">
      <driver name="qemu" type="raw"/>
      <source file="$workspace/boot.raw"/>
      <target dev="vda" bus="virtio"/>
      <readonly/>
    </disk>
    <serial type="file">
      <source path="$workspace/serial.log" append="on"/>
      <target port="0"/>
    </serial>
  </devices>
</domain>
XML
as_daemon create "$workspace/domain.xml"
test "$(as_daemon domstate "$name")" = running
if [[ "$hypervisor" == kvm ]]; then
  as_daemon qemu-monitor-command "$name" '{"execute":"query-kvm"}' |
    grep -E '"enabled"[[:space:]]*:[[:space:]]*true'
fi
for _ in {1..30}; do
  if grep -Fxq K "/host$workspace/serial.log"; then
    break
  fi
  sleep 1
done
grep -Fxq K "/host$workspace/serial.log"

pid="$(cat "/host/run/libvirt/qemu/$name.pid")"
awk '$1 == "Uid:" { found = ($2==10004 && $3==10004 && $4==10004 && $5==10004) }
     END { exit !found }' "/proc/$pid/status"
awk '$1 == "Gid:" { found = ($2==10002 && $3==10002 && $4==10002 && $5==10002) }
     END { exit !found }' "/proc/$pid/status"
as_daemon destroy "$name"
remaining="$(as_daemon list --all --name)"
if grep -Fxq "$name" <<<"$remaining"; then
  echo 'The transient guest remained defined after stop' >&2
  exit 1
fi

if [[ "$hypervisor" != kvm ]]; then
  echo 'Verified non-root software-emulated guest boot and stop. Native KVM remains unverified.'
  exit 1
fi
echo 'Verified non-root KVM guest boot and stop'
