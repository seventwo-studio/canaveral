use crate::{Deadline, Egress, Endpoint, EndpointState, Subnet};
use std::fmt::Write as _;
use std::net::Ipv4Addr;

const INTERNAL: &str = "0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.0.0.0/24, 192.168.0.0/16, 198.18.0.0/15, 224.0.0.0/3";

/// DNS queries one source may send each second, with the same burst. The
/// resolver applies the same budget per attachment.
pub(crate) const DNS_QUERY_RATE: u8 = 32;
/// New TCP DNS connections one source may open each second, and the burst.
const DNS_CONNECT_RATE: usize = 4;
const DNS_CONNECT_BURST: usize = 8;
/// Open TCP DNS connections one source may hold. The resolver holds as many
/// per attachment; the second covers a retry while one closes.
pub(crate) const DNS_CONNECTIONS: usize = 2;
/// Every source a bridge admits fits, with room for addresses that left.
const DNS_SOURCES: usize = 4 * crate::MAX_ENDPOINTS;

// Matching the endpoint address and its Ethernet address covers IPv4 and
// both representations of an ARP sender. IPv6 and all other L2 types drop.
pub(crate) fn source(mac: &str, address: Ipv4Addr) -> [String; 2] {
    [
        format!("ether type ip ether saddr {mac} ip saddr {address}"),
        format!("ether type arp ether saddr {mac} arp saddr ether {mac} arp saddr ip {address}"),
    ]
}

/// The project's /20 in the routing pool. It holds the project's slice on
/// every host.
pub(crate) fn project_prefix(slice: Subnet) -> Subnet {
    Subnet {
        base: Ipv4Addr::from(u32::from(slice.base) & !4095),
        prefix: 20,
    }
}

/// The `ip` arguments that keep a project link IPv4-only, applied before the
/// link comes up. Project networks carry IPv4 only and the bridge filter
/// drops every other L2 type, but kernel IPv6 address generation would still
/// give each link an fe80:: address and route. In routed mode the mesh
/// worker rightly reads such a route through a project port as a path
/// around its gate. Every project link therefore has it off, in both modes:
/// the bridge, the host port and the workload's side.
pub(crate) fn ipv4_only(link: &str) -> [&str; 6] {
    ["link", "set", "dev", link, "addrgenmode", "none"]
}

/// Destinations a workload namespace routes through its gateway, beyond its
/// connected subnet. A routed slice reaches the project's slices on other
/// hosts through the gateway, whatever its egress; only explicit outbound
/// egress adds a default route.
pub(crate) fn guest_routes(subnet: Subnet, egress: Egress) -> Vec<String> {
    let mut routes = Vec::new();
    if subnet.routed() {
        let project = project_prefix(subnet);
        routes.push(format!("{}/{}", project.base, project.prefix));
    }
    if egress == Egress::Outbound {
        routes.push("default".to_owned());
    }
    routes
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(crate) struct Port {
    pub endpoint: Endpoint,
    pub name: String,
    pub mac: String,
}

pub(crate) struct Filter<'a> {
    pub name: &'a str,
    pub owner: &'a str,
    pub subnet: Subnet,
    pub uplink: &'a str,
    pub denied: &'a [Ipv4Addr],
    pub dns_port: u16,
    pub mesh: Option<&'a str>,
    pub ports: &'a [Port],
    pub now: Deadline,
    pub wall: u64,
}

fn elements(values: &str) -> String {
    if values.is_empty() {
        String::new()
    } else {
        format!(" elements = {{ {values} }};")
    }
}

impl Filter<'_> {
    pub(crate) fn render(&self, replace: bool) -> String {
        let b = self.name;
        let gateway = self.subnet.gateway();
        let uplink = self.uplink;
        let mut rules = String::new();
        if replace {
            writeln!(rules, "delete table bridge {b}\ndelete table inet {b}")
                .expect("String writes");
        }
        let mut ports = Vec::new();
        for port in self.ports {
            let (time, until) = match port.endpoint.spec.deadline {
                Some(deadline) if !deadline.valid_at(self.now) => continue,
                Some(deadline) => {
                    // Reserve the entire tool dispatch budget before converting
                    // the caller's deadline to a kernel timeout.
                    let time = deadline.millis.get() - self.now.millis.get();
                    let Some(seconds) = time
                        .checked_sub(2_000)
                        .map(|time| time / 1_000)
                        .filter(|time| *time > 0)
                    else {
                        continue;
                    };
                    (
                        format!(" timeout {seconds}s"),
                        format!(" meta time < {}", self.wall.saturating_add(time / 1_000)),
                    )
                }
                None => (String::new(), String::new()),
            };
            if port.endpoint.state != EndpointState::Fenced {
                ports.push((port, time, until));
            }
        }
        let names = ports
            .iter()
            .map(|(port, time, _)| format!("\"{}\"{time}", port.name))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(
            rules,
            "table bridge {b} {{\n comment \"{}\"\n set live {{ type ifname; flags timeout;{} }}",
            self.owner,
            elements(&names)
        )
        .expect("String writes");
        for (hook, match_bridge) in [
            ("prerouting", "ibrname"),
            ("input", "ibrname"),
            ("forward", "ibrname"),
            ("output", "obrname"),
        ] {
            writeln!(rules, " chain {hook}_guard {{ type filter hook {hook} priority -300; policy accept;\n  meta {match_bridge} \"{b}\" jump {hook}_ports\n }}\n chain {hook}_ports {{").expect("String writes");
            for (port, _, until) in &ports {
                let name = &port.name;
                let address = port.endpoint.address;
                let mac = &port.mac;
                let [ip, arp] = source(mac, address);
                match hook {
                    "prerouting" => {
                        writeln!(rules, "  iifname \"{name}\" iifname @live{until} {arp} accept\n  iifname \"{name}\" iifname @live{until} {ip} accept").expect("String writes");
                    }
                    "input" => {
                        writeln!(rules, "  iifname \"{name}\" iifname @live{until} {arp} arp daddr ip {gateway} accept\n  iifname \"{name}\" iifname @live{until} {ip} accept").expect("String writes");
                    }
                    "forward" => {
                        for (destination, _, destination_until) in &ports {
                            let out = &destination.name;
                            let target = destination.endpoint.address;
                            writeln!(rules, "  iifname \"{name}\" oifname \"{out}\" iifname @live oifname @live{until}{destination_until} {arp} arp daddr ip {target} accept").expect("String writes");
                            let target_mac = &destination.mac;
                            writeln!(rules, "  iifname \"{name}\" oifname \"{out}\" iifname @live oifname @live{until}{destination_until} {ip} ether daddr {target_mac} ip daddr {target} accept").expect("String writes");
                        }
                    }
                    _ => {
                        writeln!(rules, "  oifname \"{name}\" oifname @live{until} ether type arp arp saddr ip {gateway} arp daddr ip {address} accept\n  oifname \"{name}\" oifname @live{until} ether type ip ether daddr {mac} ip daddr {address} accept").expect("String writes");
                    }
                }
            }
            writeln!(rules, "  drop\n }}").expect("String writes");
        }
        writeln!(rules, "}}\ntable inet {b} {{\n comment \"{}\"", self.owner)
            .expect("String writes");
        let denied = self
            .denied
            .iter()
            .map(|address| format!(", {address}"))
            .collect::<String>();
        writeln!(rules, " set denied {{ type ipv4_addr; flags interval; auto-merge; elements = {{ {INTERNAL}{denied} }}; }}").expect("String writes");
        let addresses = ports
            .iter()
            .filter(|(port, _, _)| port.endpoint.spec.egress == Egress::Outbound)
            .map(|(port, time, _)| format!("{}{time}", port.endpoint.address))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(
            rules,
            " set outbound {{ type ipv4_addr; flags timeout;{} }}",
            elements(&addresses)
        )
        .expect("String writes");
        let subnet = format!("{}/{}", self.subnet.base, self.subnet.prefix);
        let mut mesh_ingress = String::new();
        let mut mesh_forwarding = String::new();
        if let Some(mesh) = self.mesh {
            let project = project_prefix(self.subnet);
            let project = format!("{}/{}", project.base, project.prefix);
            mesh_ingress = format!("  iifname \"{mesh}\" ip saddr {project} ip saddr != {subnet} ip daddr {subnet} accept\n");
            mesh_forwarding = format!("  iifname \"{b}\" oifname \"{mesh}\" ip saddr {subnet} ip daddr {project} ip daddr != {subnet} accept\n  iifname \"{mesh}\" oifname \"{b}\" ip saddr {project} ip saddr != {subnet} ip daddr {subnet} accept\n");
        }
        writeln!(rules, " chain address_guard {{ type filter hook prerouting priority raw; policy accept;\n{mesh_ingress}  iifname != \"{b}\" ip saddr {subnet} drop\n  iifname != \"{b}\" ip daddr {subnet} drop\n }}").expect("String writes");
        let dns = self.dns_port;
        // Per-source DNS limits run in the kernel, before a datagram or
        // connection reaches the resolver's socket, so one querier cannot
        // fill the receive queue or the accept backlog the other queriers
        // share. The query rate matches the resolver's own per-attachment
        // budget; TCP is a fallback with one query per connection.
        // A full set makes `update` and `add` skip the rest of their rule,
        // drop included, so a source the set does not hold is refused by the
        // rule after each one rather than reaching accept.
        writeln!(rules, " set dns_queries {{ type ipv4_addr; size {DNS_SOURCES}; flags dynamic,timeout; timeout 10s; }}\n set dns_connects {{ type ipv4_addr; size {DNS_SOURCES}; flags dynamic,timeout; timeout 10s; }}\n set dns_connections {{ type ipv4_addr; size {DNS_SOURCES}; flags dynamic; }}").expect("String writes");
        writeln!(rules, " chain input_guard {{ type filter hook input priority -100; policy accept;\n  iifname != \"{b}\" ip daddr {gateway} meta l4proto {{ udp, tcp }} th dport {dns} drop\n  iifname \"{b}\" ip daddr {gateway} udp dport {dns} update @dns_queries {{ ip saddr limit rate over {DNS_QUERY_RATE}/second burst {DNS_QUERY_RATE} packets }} counter drop\n  iifname \"{b}\" ip daddr {gateway} udp dport {dns} ip saddr != @dns_queries counter drop\n  iifname \"{b}\" ip daddr {gateway} tcp dport {dns} ct state new update @dns_connects {{ ip saddr limit rate over {DNS_CONNECT_RATE}/second burst {DNS_CONNECT_BURST} packets }} counter drop\n  iifname \"{b}\" ip daddr {gateway} tcp dport {dns} ct state new ip saddr != @dns_connects counter drop\n  iifname \"{b}\" ip daddr {gateway} tcp dport {dns} ct state new add @dns_connections {{ ip saddr ct count over {DNS_CONNECTIONS} }} counter drop\n  iifname \"{b}\" ip daddr {gateway} tcp dport {dns} ct state new ip saddr != @dns_connections counter drop\n  iifname \"{b}\" ip daddr {gateway} meta l4proto {{ udp, tcp }} th dport {dns} accept\n  iifname \"{b}\" drop\n }}").expect("String writes");
        writeln!(rules, " chain forward_guard {{ type filter hook forward priority -100; policy accept;\n{mesh_forwarding}  iifname \"{b}\" ip daddr @denied drop\n  iifname \"{b}\" oifname \"{uplink}\" ip saddr @outbound ct state new,established,related accept\n  oifname \"{b}\" iifname \"{uplink}\" ip daddr @outbound ip saddr != @denied ct state established,related accept\n  iifname \"{b}\" drop\n  oifname \"{b}\" drop\n }}").expect("String writes");
        writeln!(rules, " chain snat_egress {{ type nat hook postrouting priority srcnat; policy accept;\n  iifname \"{b}\" oifname \"{uplink}\" ip saddr @outbound ip daddr != @denied masquerade\n }}\n}}").expect("String writes");
        rules
    }
}

/// The routed namespace's project boundary: no host process talks to the
/// project range over the mesh, and mesh traffic in that range only passes
/// between the mesh and a project bridge. Like the slice's mesh rules it
/// matches addresses and interfaces only, so a peer's leftover conntrack
/// entry for a withdrawn remote address can neither admit nor redirect.
pub(crate) fn boundary_table(table: &str, owner: &str, mesh: &str) -> String {
    format!(
        "table inet {table} {{
  comment \"{owner}\"
  chain host_input {{
    type filter hook input priority -110; policy accept;
    iifname \"{mesh}\" ip saddr 10.128.0.0/12 drop
  }}
  chain host_output {{
    type filter hook output priority -110; policy accept;
    oifname \"{mesh}\" ip daddr 10.128.0.0/12 drop
  }}
  chain boundary {{
    type filter hook forward priority -110; policy accept;
    iifname \"{mesh}\" ip saddr 10.128.0.0/12 ip daddr != 10.128.0.0/12 drop
    iifname \"{mesh}\" ip saddr 10.128.0.0/12 oifname != \"cb*\" drop
    oifname \"{mesh}\" ip daddr 10.128.0.0/12 iifname != \"cb*\" drop
  }}
}}\n"
    )
}

pub(crate) fn public(address: Ipv4Addr) -> bool {
    !INTERNAL.split(", ").any(|entry| {
        let (network, prefix) = entry.split_once('/').expect("CIDR");
        let network = u32::from(network.parse::<Ipv4Addr>().expect("IPv4"));
        let prefix: u32 = prefix.parse().expect("prefix length");
        (u32::from(address) ^ network) >> (32 - prefix) == 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AttachmentHandle, AttachmentSpec, Network};
    use std::num::NonZeroU64;
    use uuid::Uuid;

    fn port(number: u8, egress: Egress, deadline: Option<Deadline>) -> Port {
        let n = u128::from(number);
        let id = Uuid::from_u128(n);
        let network = Network {
            project: Uuid::from_u128(1).try_into().unwrap(),
            generation: NonZeroU64::MIN,
        };
        let spec = AttachmentSpec {
            network,
            attachment: id.try_into().unwrap(),
            assignment: id.try_into().unwrap(),
            service: "web".to_owned().try_into().unwrap(),
            replica: format!("web-{number}").try_into().unwrap(),
            egress,
            deadline,
        };
        Port {
            endpoint: Endpoint {
                address: Ipv4Addr::new(10, 161, 0, number),
                state: EndpointState::Ready,
                handle: AttachmentHandle {
                    network,
                    attachment: spec.attachment,
                    assignment: spec.assignment,
                    token: id,
                },
                spec,
            },
            name: format!("cv{number}"),
            mac: format!("02:00:00:00:00:{number:02x}"),
        }
    }

    fn clock(ms: u64) -> Deadline {
        Deadline {
            clock: Uuid::from_u128(19),
            millis: NonZeroU64::new(ms).unwrap(),
        }
    }

    fn render(ports: &[Port]) -> String {
        Filter {
            name: "cbtest",
            owner: "fixture",
            subnet: Subnet {
                base: Ipv4Addr::new(10, 161, 0, 0),
                prefix: 24,
            },
            uplink: "fixturewan",
            denied: &[Ipv4Addr::new(93, 184, 216, 36)],
            dns_port: 5353,
            mesh: None,
            ports,
            now: clock(1000),
            wall: 1_800_000_000,
        }
        .render(true)
    }

    /// The exact mesh rules of a routed slice: mesh ingress and forwarding
    /// admit only the project's own /20 from outside the local slice, towards
    /// the slice, and the local slice only towards the rest of the /20.
    #[test]
    fn mesh_rules_bind_both_directions_to_the_project_and_local_slice() {
        let text = Filter {
            name: "cbtest",
            owner: "fixture",
            subnet: Subnet {
                base: Ipv4Addr::new(10, 128, 16, 64),
                prefix: 26,
            },
            uplink: "",
            denied: &[],
            dns_port: 53,
            mesh: Some("cnvwg0"),
            ports: &[],
            now: clock(1000),
            wall: 1_800_000_000,
        }
        .render(false);
        assert!(text.contains(concat!(
            "chain address_guard { type filter hook prerouting priority raw; policy accept;\n",
            "  iifname \"cnvwg0\" ip saddr 10.128.16.0/20 ip saddr != 10.128.16.64/26 ip daddr 10.128.16.64/26 accept\n",
            "  iifname != \"cbtest\" ip saddr 10.128.16.64/26 drop\n",
            "  iifname != \"cbtest\" ip daddr 10.128.16.64/26 drop\n",
        )));
        assert!(text.contains(concat!(
            "chain forward_guard { type filter hook forward priority -100; policy accept;\n",
            "  iifname \"cbtest\" oifname \"cnvwg0\" ip saddr 10.128.16.64/26 ip daddr 10.128.16.0/20 ip daddr != 10.128.16.64/26 accept\n",
            "  iifname \"cnvwg0\" oifname \"cbtest\" ip saddr 10.128.16.0/20 ip saddr != 10.128.16.64/26 ip daddr 10.128.16.64/26 accept\n",
        )));
        // Nothing else admits the mesh link: no input, egress or NAT rule.
        assert_eq!(text.matches("\"cnvwg0\"").count(), 3);
    }

    /// Peers keep no per-address state for remote slices: every rule on the
    /// mesh path matches addresses and interfaces only, so a leftover
    /// conntrack entry for a withdrawn remote address cannot admit or
    /// redirect a packet, and peers need no flow drain on withdrawal.
    #[test]
    fn mesh_path_rules_keep_no_connection_state_or_address_rewrite() {
        let slice = Filter {
            name: "cbtest",
            owner: "fixture",
            subnet: Subnet {
                base: Ipv4Addr::new(10, 128, 16, 64),
                prefix: 26,
            },
            uplink: "wan0",
            denied: &[],
            dns_port: 53,
            mesh: Some("cnvwg0"),
            ports: &[],
            now: clock(1000),
            wall: 1_800_000_000,
        }
        .render(false);
        let boundary = boundary_table("cnv_project_boundary", "fixture", "cnvwg0");
        assert_eq!(boundary.matches("\"cnvwg0\"").count(), 5);
        let mesh_lines: Vec<_> = slice
            .lines()
            .chain(boundary.lines())
            .filter(|line| line.contains("\"cnvwg0\""))
            .collect();
        assert_eq!(mesh_lines.len(), 8);
        for line in mesh_lines {
            for stateful in [" ct ", "nat", "masquerade", "snat", "dnat", "redirect"] {
                assert!(
                    !line.contains(stateful),
                    "{stateful} on the mesh path: {line}"
                );
            }
        }
        // Connection state is read only on the uplink path.
        assert!(slice
            .lines()
            .filter(|line| line.contains(" ct "))
            .all(|line| line.contains("\"wan0\"") || line.contains("dport 53")));
        assert!(!boundary.contains(" ct "));
    }

    #[test]
    fn bridge_guards_bind_ingress_source_and_forward_destination() {
        let text = render(&[port(2, Egress::None, None), port(3, Egress::None, None)]);
        assert!(text.starts_with("delete table bridge cbtest\ndelete table inet cbtest\n"));
        assert!(text.contains("iifname \"cv2\" iifname @live ether type ip ether saddr 02:00:00:00:00:02 ip saddr 10.161.0.2 accept"));
        assert!(text.contains("iifname \"cv2\" iifname @live ether type arp ether saddr 02:00:00:00:00:02 arp saddr ether 02:00:00:00:00:02 arp saddr ip 10.161.0.2 accept"));
        assert!(text.contains("iifname \"cv2\" oifname \"cv3\" iifname @live oifname @live ether type ip ether saddr 02:00:00:00:00:02 ip saddr 10.161.0.2 ether daddr 02:00:00:00:00:03 ip daddr 10.161.0.3 accept"));
        assert!(text.contains("iifname \"cv2\" oifname \"cv3\" iifname @live oifname @live ether type arp ether saddr 02:00:00:00:00:02 arp saddr ether 02:00:00:00:00:02 arp saddr ip 10.161.0.2 arp daddr ip 10.161.0.3 accept"));
        assert!(text.contains("arp saddr ip 10.161.0.2 arp daddr ip 10.161.0.1 accept"));
        assert!(text.contains("oifname \"cv3\" oifname @live ether type arp arp saddr ip 10.161.0.1 arp daddr ip 10.161.0.3 accept"));
        assert!(text.contains("oifname \"cv3\" oifname @live ether type ip ether daddr 02:00:00:00:00:03 ip daddr 10.161.0.3 accept"));
        assert!(!text.contains("ether type ip6"));
        assert_eq!(text.matches("\n  drop\n").count(), 4);
    }

    /// Without the project route a workload on a routed slice has only its
    /// connected /26, so a connection to another host's replica fails in
    /// its own namespace before a packet leaves it.
    #[test]
    fn routed_workloads_route_the_project_prefix_through_their_gateway() {
        let routed = Subnet {
            base: Ipv4Addr::new(10, 128, 16, 64),
            prefix: 26,
        };
        assert_eq!(guest_routes(routed, Egress::None), ["10.128.16.0/20"]);
        assert_eq!(
            guest_routes(routed, Egress::Outbound),
            ["10.128.16.0/20", "default"]
        );
        let local = Subnet {
            base: Ipv4Addr::new(10, 161, 0, 0),
            prefix: 24,
        };
        assert!(guest_routes(local, Egress::None).is_empty());
        assert_eq!(guest_routes(local, Egress::Outbound), ["default"]);
        // A /26 outside the routing pool is a local subnet.
        let pool_shaped = Subnet {
            base: Ipv4Addr::new(10, 161, 0, 64),
            prefix: 26,
        };
        assert!(guest_routes(pool_shaped, Egress::None).is_empty());
    }

    #[test]
    fn project_links_never_generate_ipv6_addresses() {
        assert_eq!(
            ipv4_only("cv0123456789ab"),
            [
                "link",
                "set",
                "dev",
                "cv0123456789ab",
                "addrgenmode",
                "none"
            ]
        );
    }

    #[test]
    fn dns_limits_meter_each_source_before_the_resolver_accepts() {
        let text = render(&[port(2, Egress::None, None)]);
        assert!(text.contains(" set dns_queries { type ipv4_addr; size 256; flags dynamic,timeout; timeout 10s; }\n set dns_connects { type ipv4_addr; size 256; flags dynamic,timeout; timeout 10s; }\n set dns_connections { type ipv4_addr; size 256; flags dynamic; }\n"));
        let guard = text
            .split("table inet cbtest {")
            .nth(1)
            .and_then(|inet| inet.split(" chain input_guard ").nth(1))
            .and_then(|rest| rest.split("\n }").next())
            .unwrap();
        assert_eq!(
            guard,
            "{ type filter hook input priority -100; policy accept;\n  iifname != \"cbtest\" ip daddr 10.161.0.1 meta l4proto { udp, tcp } th dport 5353 drop\n  iifname \"cbtest\" ip daddr 10.161.0.1 udp dport 5353 update @dns_queries { ip saddr limit rate over 32/second burst 32 packets } counter drop\n  iifname \"cbtest\" ip daddr 10.161.0.1 udp dport 5353 ip saddr != @dns_queries counter drop\n  iifname \"cbtest\" ip daddr 10.161.0.1 tcp dport 5353 ct state new update @dns_connects { ip saddr limit rate over 4/second burst 8 packets } counter drop\n  iifname \"cbtest\" ip daddr 10.161.0.1 tcp dport 5353 ct state new ip saddr != @dns_connects counter drop\n  iifname \"cbtest\" ip daddr 10.161.0.1 tcp dport 5353 ct state new add @dns_connections { ip saddr ct count over 2 } counter drop\n  iifname \"cbtest\" ip daddr 10.161.0.1 tcp dport 5353 ct state new ip saddr != @dns_connections counter drop\n  iifname \"cbtest\" ip daddr 10.161.0.1 meta l4proto { udp, tcp } th dport 5353 accept\n  iifname \"cbtest\" drop"
        );
    }

    #[test]
    fn routed_guards_allow_only_dns_and_explicit_public_egress() {
        let text = render(&[port(2, Egress::None, None), port(3, Egress::Outbound, None)]);
        assert!(text.contains("iifname != \"cbtest\" ip daddr 10.161.0.1 meta l4proto { udp, tcp } th dport 5353 drop"));
        assert!(text.contains("iifname \"cbtest\" ip daddr 10.161.0.1 meta l4proto { udp, tcp } th dport 5353 accept\n  iifname \"cbtest\" drop"));
        assert!(text.contains("elements = { 10.161.0.3 }; }"));
        assert!(text.contains(", 93.184.216.36 }"));
        assert!(text.contains("iifname \"cbtest\" ip daddr @denied drop"));
        assert!(text.contains("iifname \"cbtest\" oifname \"fixturewan\" ip saddr @outbound ct state new,established,related accept"));
        assert!(text.contains("oifname \"cbtest\" iifname \"fixturewan\" ip daddr @outbound ip saddr != @denied ct state established,related accept"));
        assert!(text.contains("iifname \"cbtest\" drop\n  oifname \"cbtest\" drop"));
        assert!(text.contains("ip saddr @outbound ip daddr != @denied masquerade"));
        for address in [
            "10.1.1.1",
            "127.0.1.1",
            "169.254.1.1",
            "100.72.1.1",
            "172.20.1.1",
            "192.168.1.1",
        ] {
            assert!(!public(address.parse().unwrap()), "{address}");
        }
        assert!(public("93.184.216.34".parse().unwrap()));
        let empty = render(&[]);
        assert!(empty.contains("set live { type ifname; flags timeout; }"));
        assert!(empty.contains("set outbound { type ipv4_addr; flags timeout; }"));
        assert!(empty.contains("chain snat_egress { type nat hook postrouting"));
    }

    #[test]
    fn kernel_deadlines_reserve_dispatch_time_and_drop_fenced_ports() {
        let mut fenced = port(5, Egress::Outbound, Some(clock(7000)));
        fenced.endpoint.state = EndpointState::Fenced;
        let mut wrong_clock = clock(7000);
        wrong_clock.clock = Uuid::from_u128(20);
        let text = render(&[
            port(2, Egress::Outbound, Some(clock(8500))),
            port(3, Egress::None, Some(clock(3900))),
            port(4, Egress::None, Some(wrong_clock)),
            fenced,
        ]);
        assert!(text.contains("\"cv2\" timeout 5s"));
        assert!(text.contains("10.161.0.2 timeout 5s"));
        assert!(text.contains("meta time < 1800000007"));
        for denied in ["cv3", "cv4", "cv5", "10.161.0.5"] {
            assert!(!text.contains(denied));
        }
    }
}
