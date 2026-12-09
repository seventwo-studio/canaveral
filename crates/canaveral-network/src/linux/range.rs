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

#[derive(Deserialize)]
struct Route {
    dst: String,
    dev: Option<String>,
    protocol: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

impl Route {
    fn owned(&self, prefix: Prefix, known: &BTreeMap<String, Subnet>) -> bool {
        let Some(subnet) = self.dev.as_ref().and_then(|dev| known.get(dev)) else {
            return false;
        };
        if self.protocol.as_deref() != Some("kernel") {
            return false;
        }
        match self.kind.as_deref() {
            None | Some("unicast") => {
                prefix.address == subnet.base && prefix.length == subnet.prefix
            }
            Some("local") => prefix.address == subnet.gateway() && prefix.length == 32,
            Some("broadcast") => {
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
                && route.protocol.as_deref() == Some("99")
                && matches!(route.kind.as_deref(), None | Some("unicast"))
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
#[test]
fn rejects_denied_addresses_routes_and_uplink_subnets() {
    let range = Range {
        base: "10.161.0.0".parse().unwrap(),
        prefix: 24,
        project_prefix: 27,
    };
    let known = BTreeMap::from([(
        "cbowned".into(),
        Subnet {
            base: range.base,
            prefix: 27,
        },
    )]);
    let routes = br#"[
      {"dst":"default","dev":"uplink"},
      {"dst":"10.161.0.0/27","protocol":"kernel","dev":"cbowned"},
      {"dst":"10.161.0.1","type":"local","protocol":"kernel","dev":"cbowned"},
      {"dst":"10.161.0.31","type":"broadcast","protocol":"kernel","dev":"cbowned"}
    ]"#;
    let addresses =
        br#"[{"ifname":"cbowned","addr_info":[{"local":"10.161.0.1","prefixlen":27}]}]"#;
    assert!(check(range, &[], &known, routes, addresses).is_ok());
    assert!(matches!(
        check(
            range,
            &["10.161.0.3".parse().unwrap()],
            &known,
            routes,
            addresses
        ),
        Err(Error::InvalidRange)
    ));
    for conflict in [
        br#"[{"dst":"10.160.0.0/15","dev":"mesh"}]"#.as_slice(),
        br#"[{"dst":"10.161.0.0/27","dev":"other","protocol":"kernel"}]"#.as_slice(),
        br#"[{"dst":"10.161.0.2","dev":"cbowned","protocol":"static"}]"#.as_slice(),
    ] {
        assert!(matches!(
            check(range, &[], &known, conflict, addresses),
            Err(Error::InvalidRange)
        ));
    }
    let address = br#"[{"ifname":"uplink","addr_info":[{"local":"10.161.1.1","prefixlen":23}]}]"#;
    assert!(matches!(
        check(range, &[], &known, routes, address),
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
        br#"[{"dst":"10.128.0.64/26","dev":"cnvmesh","protocol":"kernel"}]"#,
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
