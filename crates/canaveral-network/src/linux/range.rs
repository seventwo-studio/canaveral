use crate::{Error, Range, Subnet};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::net::Ipv4Addr;

#[derive(Clone, Copy)]
struct Prefix {
    address: Ipv4Addr,
    length: u8,
}

impl Prefix {
    fn parse(value: &str) -> Result<Self, Error> {
        let (address, length) = value.split_once('/').unwrap_or((value, "32"));
        Ok(Self {
            address: address.parse().map_err(|_| Error::Engine)?,
            length: length.parse().map_err(|_| Error::Engine)?,
        })
    }

    fn overlaps(self, other: Self) -> Result<bool, Error> {
        if self.length > 32 || other.length > 32 {
            return Err(Error::Engine);
        }
        let length = self.length.min(other.length);
        Ok(length == 0
            || (u32::from(self.address) ^ u32::from(other.address)) >> (32 - length) == 0)
    }
}

/// Every route read-back. `-N` prints the protocol, scope, table and type as
/// numbers: protocol, scope, table and realm names come from the host's
/// `/etc/iproute2` tables, which may alias any number to any name (Ubuntu
/// maps 99, the mesh's route protocol, to `openr`). iproute2 has had `-N`
/// since 2019 (Ubuntu 24.04 and Debian 12 ship 6.1); an `ip` without it
/// fails the read and the check refuses.
pub(crate) const ROUTE_LIST: [&str; 7] = ["-N", "-j", "-4", "route", "show", "table", "all"];

const RTPROT_KERNEL: u32 = 2;
/// The protocol canaveral-mesh installs its peer routes with.
const MESH_ROUTE_PROTOCOL: u32 = 99;
const RTN_UNICAST: u32 = 1;
const RTN_LOCAL: u32 = 2;
const RTN_BROADCAST: u32 = 3;

/// A numeric route field: a JSON number or a string of digits. A name is
/// kept as unknown, so a route reported by an alias is never owned.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Code(Option<u32>);

impl<'de> Deserialize<'de> for Code {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Number(number) => {
                number.as_u64().and_then(|value| u32::try_from(value).ok())
            }
            serde_json::Value::String(text) => text.parse().ok(),
            _ => None,
        }))
    }
}

#[derive(Deserialize)]
struct Route {
    dst: String,
    dev: Option<String>,
    protocol: Option<Code>,
    /// Omitted for unicast routes.
    #[serde(rename = "type")]
    kind: Option<Code>,
}

impl Route {
    fn protocol(&self, expected: u32) -> bool {
        self.protocol == Some(Code(Some(expected)))
    }

    fn kind(&self) -> Option<u32> {
        self.kind.map_or(Some(RTN_UNICAST), |Code(kind)| kind)
    }

    fn owned(&self, prefix: Prefix, known: &BTreeMap<String, Subnet>) -> bool {
        let Some(subnet) = self.dev.as_ref().and_then(|dev| known.get(dev)) else {
            return false;
        };
        if !self.protocol(RTPROT_KERNEL) {
            return false;
        }
        match self.kind() {
            Some(RTN_UNICAST) => prefix.address == subnet.base && prefix.length == subnet.prefix,
            Some(RTN_LOCAL) => prefix.address == subnet.gateway() && prefix.length == 32,
            Some(RTN_BROADCAST) => {
                let last = Ipv4Addr::from(u32::from(subnet.base) | (u32::MAX >> subnet.prefix));
                prefix.length == 32 && (prefix.address == subnet.base || prefix.address == last)
            }
            _ => false,
        }
    }
}

#[derive(Deserialize)]
struct Interface {
    ifname: String,
    #[serde(default)]
    addr_info: Vec<Address>,
}

#[derive(Deserialize)]
struct Address {
    local: Ipv4Addr,
    prefixlen: u8,
}

pub(crate) fn check(
    range: Range,
    denied: &[Ipv4Addr],
    known: &BTreeMap<String, Subnet>,
    routes: &[u8],
    addresses: &[u8],
) -> Result<(), Error> {
    check_prefix(
        Prefix {
            address: range.base,
            length: range.prefix,
        },
        None,
        denied,
        known,
        routes,
        addresses,
    )
}

pub(crate) fn check_project_pool(
    slice: Subnet,
    mesh: &str,
    denied: &[Ipv4Addr],
    known: &BTreeMap<String, Subnet>,
    routes: &[u8],
    addresses: &[u8],
) -> Result<(), Error> {
    let pool = crate::PROJECT_ROUTING_POOL;
    check_prefix(
        Prefix {
            address: pool.base,
            length: pool.prefix,
        },
        Some((slice, mesh)),
        denied,
        known,
        routes,
        addresses,
    )
}

fn check_prefix(
    candidate: Prefix,
    routed: Option<(Subnet, &str)>,
    denied: &[Ipv4Addr],
    known: &BTreeMap<String, Subnet>,
    routes: &[u8],
    addresses: &[u8],
) -> Result<(), Error> {
    for address in denied {
        if candidate.overlaps(Prefix {
            address: *address,
            length: 32,
        })? {
            return Err(Error::InvalidRange);
        }
    }
    let routes: Vec<Route> = serde_json::from_slice(routes).map_err(|_| Error::Engine)?;
    for route in routes {
        if route.dst == "default" || route.dst == "0.0.0.0/0" {
            continue;
        }
        let prefix = Prefix::parse(&route.dst)?;
        let mesh_owned = routed.is_some_and(|(local, mesh)| {
            route.dev.as_deref() == Some(mesh)
                && route.protocol(MESH_ROUTE_PROTOCOL)
                && route.kind() == Some(RTN_UNICAST)
                && Subnet {
                    base: prefix.address,
                    prefix: prefix.length,
                }
                .routed()
                && prefix.address != local.base
        });
        if candidate.overlaps(prefix)? && !route.owned(prefix, known) && !mesh_owned {
            return Err(Error::InvalidRange);
        }
    }
    let interfaces: Vec<Interface> =
        serde_json::from_slice(addresses).map_err(|_| Error::Engine)?;
    for interface in interfaces {
        for address in interface.addr_info {
            let prefix = Prefix {
                address: address.local,
                length: address.prefixlen,
            };
            if candidate.overlaps(prefix)?
                && !known.get(&interface.ifname).is_some_and(|subnet| {
                    subnet.gateway() == prefix.address && subnet.prefix == prefix.length
                })
            {
                return Err(Error::InvalidRange);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Route read-back in the shape `ip -N -j -4 route show table all` prints
    // (iproute2 6.1): numeric fields are JSON strings, and unicast routes
    // omit `type`.
    const OWNED: &[u8] = br#"[
      {"dst":"default","gateway":"192.0.2.1","dev":"uplink","protocol":"4","flags":[]},
      {"dst":"10.161.0.0/27","dev":"cbowned","protocol":"2","scope":"253","prefsrc":"10.161.0.1","flags":[]},
      {"type":"2","dst":"10.161.0.1","table":"255","dev":"cbowned","protocol":"2","scope":"254","prefsrc":"10.161.0.1","flags":[]},
      {"type":"3","dst":"10.161.0.31","table":"255","dev":"cbowned","protocol":"2","scope":"253","prefsrc":"10.161.0.1","flags":[]}
    ]"#;

    fn range() -> Range {
        Range {
            base: "10.161.0.0".parse().unwrap(),
            prefix: 24,
            project_prefix: 27,
        }
    }

    fn known() -> BTreeMap<String, Subnet> {
        BTreeMap::from([(
            "cbowned".into(),
            Subnet {
                base: range().base,
                prefix: 27,
            },
        )])
    }

    #[test]
    fn rejects_denied_addresses_routes_and_uplink_subnets() {
        let (range, known) = (range(), known());
        let addresses =
            br#"[{"ifname":"cbowned","addr_info":[{"local":"10.161.0.1","prefixlen":27}]}]"#;
        assert!(check(range, &[], &known, OWNED, addresses).is_ok());
        assert!(matches!(
            check(
                range,
                &["10.161.0.3".parse().unwrap()],
                &known,
                OWNED,
                addresses
            ),
            Err(Error::InvalidRange)
        ));
        for conflict in [
            br#"[{"dst":"10.160.0.0/15","dev":"mesh"}]"#.as_slice(),
            br#"[{"dst":"10.161.0.0/27","dev":"other","protocol":"2"}]"#.as_slice(),
            br#"[{"dst":"10.161.0.2","dev":"cbowned","protocol":"4"}]"#.as_slice(),
            br#"[{"type":"7","dst":"10.161.0.0/27","dev":"cbowned","protocol":"2"}]"#.as_slice(),
        ] {
            assert!(matches!(
                check(range, &[], &known, conflict, addresses),
                Err(Error::InvalidRange)
            ));
        }
        let address =
            br#"[{"ifname":"uplink","addr_info":[{"local":"10.161.1.1","prefixlen":23}]}]"#;
        assert!(matches!(
            check(range, &[], &known, OWNED, address),
            Err(Error::InvalidRange)
        ));
    }

    /// Every route read uses numeric output, and a route the host reports by
    /// a name from its own tables is never owned: the lab's Ubuntu 24.04
    /// probe printed the mesh's protocol 99 as `openr`.
    #[test]
    fn route_ownership_reads_numbers_and_never_trusts_host_aliases() {
        assert_eq!(&ROUTE_LIST[..2], ["-N", "-j"]);
        let (range, known) = (range(), known());
        let addresses =
            br#"[{"ifname":"cbowned","addr_info":[{"local":"10.161.0.1","prefixlen":27}]}]"#;
        let numbers = br#"[
          {"dst":"10.161.0.0/27","dev":"cbowned","protocol":2},
          {"type":2,"dst":"10.161.0.1","dev":"cbowned","protocol":2}
        ]"#;
        assert!(check(range, &[], &known, numbers, addresses).is_ok());
        for named in [
            br#"[{"dst":"10.161.0.0/27","dev":"cbowned","protocol":"kernel"}]"#.as_slice(),
            br#"[{"type":"local","dst":"10.161.0.1","dev":"cbowned","protocol":"2"}]"#,
            br#"[{"dst":"10.161.0.0/27","dev":"cbowned","protocol":"2x"}]"#,
            br#"[{"dst":"10.161.0.0/27","dev":"cbowned","protocol":null}]"#,
        ] {
            assert!(matches!(
                check(range, &[], &known, named, addresses),
                Err(Error::InvalidRange)
            ));
        }

        let slice = Subnet {
            base: Ipv4Addr::new(10, 128, 0, 0),
            prefix: 26,
        };
        let pool = |routes| check_project_pool(slice, "d0", &[], &BTreeMap::new(), routes, b"[]");
        assert!(pool(
            br#"[{"dst":"10.128.0.64/26","gateway":"198.18.9.2","dev":"d0","protocol":"99","flags":[]}]"#
        )
        .is_ok());
        assert!(matches!(
            pool(br#"[{"dst":"10.128.0.64/26","gateway":"198.18.9.2","dev":"d0","protocol":"openr","flags":[]}]"#),
            Err(Error::InvalidRange)
        ));
    }

    #[test]
    fn routed_pool_accepts_owned_prefixes_and_rejects_foreign_routes_and_addresses() {
        let slice = Subnet {
            base: Ipv4Addr::new(10, 128, 0, 0),
            prefix: 26,
        };
        let known = BTreeMap::new();
        let route = |routes| check_project_pool(slice, "cnvmesh", &[], &known, routes, b"[]");
        assert!(route(br#"[{"dst":"10.128.0.64/26","dev":"cnvmesh","protocol":"99"}]"#).is_ok());
        for unwanted in [
            br#"[{"dst":"10.128.0.0/26","dev":"cnvmesh","protocol":"99"}]"#.as_slice(),
            br#"[{"dst":"10.128.0.64/26","dev":"eth0","protocol":"99"}]"#,
            br#"[{"dst":"10.128.0.64/26","dev":"cnvmesh","protocol":"2"}]"#,
            br#"[{"type":"6","dst":"10.128.0.64/26","dev":"cnvmesh","protocol":"99"}]"#,
            br#"[{"dst":"10.128.0.0/16","dev":"cnvmesh","protocol":"99"}]"#,
        ] {
            assert!(matches!(route(unwanted), Err(Error::InvalidRange)));
        }
        let ambiguous_overlay =
            br#"[{"ifname":"cnvmesh","addr_info":[{"local":"10.128.1.1","prefixlen":32}]}]"#;
        assert!(matches!(
            check_project_pool(slice, "cnvmesh", &[], &known, b"[]", ambiguous_overlay),
            Err(Error::InvalidRange)
        ));
    }
}
