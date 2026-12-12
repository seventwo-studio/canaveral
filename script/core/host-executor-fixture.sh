#!/usr/bin/env bash
set -euo pipefail

CNV_CONTAINER_FIXTURE_LOGS=1
source script/core/container-fixture.sh

cc -std=c17 -O2 -Wall -Wextra -Werror -static -o "$downloads/host-http" \
  crates/canaveral-container/tests/fixtures/host_http.c
sudo install -m 0755 -- "$downloads/host-http" "$fixture/host-http"

case_name=node_enrolment::control::renewal_tests::host_executor_native::enrolled_container_stops_when_its_control_grants_end
test_bin=$(
  cargo test -p canaverald --features native-host-fixture --bin canaverald --locked --no-run --message-format=json |
    node -e '
      const messages = require("node:fs").readFileSync(0, "utf8").trim().split("\n").map(line => JSON.parse(line));
      for (const message of messages)
        if (message.reason === "compiler-message" && message.message.rendered)
          process.stderr.write(message.message.rendered);
      const target = messages.find(message => message.reason === "compiler-artifact" &&
        message.target.name === "canaverald" && message.profile.test && message.executable);
      if (!target) process.exit(1);
      console.log(target.executable);
    '
)
sudo -n env "CNV_CONTAINER_FIXTURE=$CNV_CONTAINER_FIXTURE" unshare --net -- sh -ec '
  ip link set lo up
  sysctl -qw net.ipv4.ip_forward=1 net.ipv4.conf.default.rp_filter=0 net.ipv4.conf.all.rp_filter=0
  if test -f /proc/sys/net/bridge/bridge-nf-call-iptables; then
    sysctl -qw net.bridge.bridge-nf-call-iptables=0
  fi
  exec "$1" --exact "$2" --ignored --nocapture
' fixture "$test_bin" "$case_name"
check_container_fixture_cleanup

ingress_case=node_enrolment::executor::worker::ingress::native::routed_ingress_admits_exact_ports_and_withdraws_before_address_reuse
sudo -n env CNV_INGRESS_FIXTURE=1 unshare --net -- sh -ec '
  ip link set lo up
  if test -f /proc/sys/net/bridge/bridge-nf-call-iptables; then
    sysctl -qw net.bridge.bridge-nf-call-iptables=0
  fi
  exec "$1" --exact "$2" --ignored --nocapture
' fixture "$test_bin" "$ingress_case"

"$test_bin" node_enrolment::executor::worker::ingress::tests:: --ignored
