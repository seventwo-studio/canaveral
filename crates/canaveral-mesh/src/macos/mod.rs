#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod filter;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod native;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod system;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod wire;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use filter::{block_rules, FilterRefusal, PacketFilterStatus, BLOCK_ANCHOR};
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use native::{DataPlaneHealth, MacosAdapter, MacosClock, MacosConfig, OutputHealth};

use crate::{AppliedRevision, EnforcedPeer, Enforcement, Gate, PublicKey, Tick};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::IpAddr;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OverlayPrefix {
    network: IpAddr,
    length: u8,
}

impl OverlayPrefix {
    pub fn new(network: IpAddr, length: u8) -> io::Result<Self> {
        let bits = if network.is_ipv4() { 32 } else { 128 };
        if !(1..bits).contains(&length) || mask(network, length) != network {
            return Err(invalid("expected a canonical non-host overlay prefix"));
        }
        Ok(Self { network, length })
    }

    pub fn contains(self, address: IpAddr) -> bool {
        address.is_ipv4() == self.network.is_ipv4() && mask(address, self.length) == self.network
    }
}

fn mask(address: IpAddr, length: u8) -> IpAddr {
    match address {
        IpAddr::V4(address) => (u32::from(address) & (u32::MAX << (32 - length)))
            .to_be_bytes()
            .into(),
        IpAddr::V6(address) => (u128::from(address) & (u128::MAX << (128 - length)))
            .to_be_bytes()
            .into(),
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[derive(Default)]
struct Admission {
    stamp: Option<AppliedRevision>,
    grant: Option<Gate>,
    /// The route generation the grant's full route scan was taken at. The
    /// native adapter admits only while it is still current.
    #[cfg_attr(
        not(all(target_os = "macos", target_arch = "aarch64")),
        allow(dead_code)
    )]
    routes: u64,
    /// The packet filter epoch the grant was verified at. The native
    /// adapter admits only while it is still current.
    #[cfg_attr(
        not(all(target_os = "macos", target_arch = "aarch64")),
        allow(dead_code)
    )]
    filter: u64,
}

impl Admission {
    fn admits(&self, now: Tick) -> bool {
        #[cfg(all(test, feature = "macos-wire-tests"))]
        let (now, grant) = mutation::apply(now, self.grant);
        #[cfg(not(all(test, feature = "macos-wire-tests")))]
        let grant = self.grant;
        crate::admits(now, self.stamp, grant)
    }

    fn relay(&self, now: Tick, stamp: AppliedRevision, gate: Gate, deadline: Tick) -> bool {
        self.stamp == Some(stamp)
            && self.admits(now)
            && crate::admits(now, Some(stamp), Some(gate))
            && now < deadline
    }
}

/// Test-only: `MESH_MACOS_MUTATION=deadline|revision` disables that one
/// admission check, so the hosted fixture shows that its designated
/// assertion fails because the check is gone.
#[cfg(all(test, feature = "macos-wire-tests"))]
mod mutation {
    use crate::{Gate, Tick};
    use std::sync::OnceLock;

    pub(super) fn apply(now: Tick, grant: Option<Gate>) -> (Tick, Option<Gate>) {
        static MUTATION: OnceLock<Option<String>> = OnceLock::new();
        match MUTATION
            .get_or_init(|| std::env::var("MESH_MACOS_MUTATION").ok())
            .as_deref()
        {
            Some("deadline") => (Tick::ZERO, grant),
            Some("revision") => (
                now,
                grant.map(|gate| Gate {
                    required_revision: 0,
                    ..gate
                }),
            ),
            _ => (now, grant),
        }
    }
}

type Routes = BTreeMap<IpAddr, PublicKey>;

fn routes(
    enforcement: &Enforcement,
    prefixes: &[OverlayPrefix],
    local: &BTreeSet<IpAddr>,
) -> io::Result<Routes> {
    let mut routes = BTreeMap::new();
    for (key, peer) in &enforcement.peers {
        if !peer.project_prefixes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "routed project networks require a Linux host",
            ));
        }
        if peer.grace.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "macOS WireGuard requires zero key overlap",
            ));
        }
        for address in &peer.allowed_addresses {
            if local.contains(address) || !prefixes.iter().any(|prefix| prefix.contains(*address)) {
                return Err(invalid("peer route falls outside the remote overlay"));
            }
            if routes.insert(*address, *key).is_some() {
                return Err(invalid("two WireGuard keys own the same host route"));
            }
        }
    }
    Ok(routes)
}

fn read_back(
    stamp: AppliedRevision,
    loaded_keys: impl IntoIterator<Item = PublicKey>,
    routes: &Routes,
) -> io::Result<Enforcement> {
    let mut peers: BTreeMap<_, _> = loaded_keys
        .into_iter()
        .map(|key| {
            (
                key,
                EnforcedPeer {
                    project_prefixes: Default::default(),
                    allowed_addresses: BTreeSet::new(),
                    grace: None,
                },
            )
        })
        .collect();
    for (address, key) in routes {
        peers
            .get_mut(key)
            .ok_or_else(|| io::Error::other("overlay route has no loaded WireGuard peer"))?
            .allowed_addresses
            .insert(*address);
    }
    Ok(Enforcement { stamp, peers })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn checks_deadline_revision_epoch_and_relay_at_release() {
        let stamp = AppliedRevision {
            epoch: 5,
            revision: 3,
        };
        let now = Duration::from_secs(3);
        let gate = Gate {
            deadline: now + Duration::from_secs(1),
            required_revision: 3,
            epoch: 5,
        };
        let mut admission = Admission::default();
        assert!(!admission.admits(now));
        admission.stamp = Some(stamp);
        admission.grant = Some(Gate {
            required_revision: 4,
            ..gate
        });
        assert!(!admission.admits(now));
        admission.grant = Some(Gate { epoch: 4, ..gate });
        assert!(!admission.admits(now));
        admission.grant = Some(gate);
        assert!(admission.admits(now));
        assert!(!admission.admits(gate.deadline));
        assert!(admission.relay(now, stamp, gate, gate.deadline));
        assert!(!admission.relay(now, stamp, gate, now));
        assert!(!admission.relay(
            now,
            AppliedRevision {
                revision: 2,
                ..stamp
            },
            gate,
            gate.deadline
        ));
        assert!(!admission.relay(
            now,
            stamp,
            Gate {
                deadline: now,
                ..gate
            },
            gate.deadline
        ));
    }

    #[test]
    fn exact_routes_and_loaded_keys_define_read_back_across_rotation() {
        let prefix = OverlayPrefix::new("10.42.0.0".parse().unwrap(), 24).unwrap();
        let other = OverlayPrefix::new("fd42::".parse().unwrap(), 64).unwrap();
        let address = "10.42.0.3".parse().unwrap();
        let ipv6 = "fd42::3".parse().unwrap();
        let peer = EnforcedPeer {
            project_prefixes: Default::default(),
            allowed_addresses: [address, ipv6].into(),
            grace: None,
        };
        let stamp = AppliedRevision {
            epoch: 1,
            revision: 2,
        };
        let plan = Enforcement {
            stamp,
            peers: [([2; 32], peer.clone())].into(),
        };
        let rotated = Enforcement {
            stamp,
            peers: [([3; 32], peer.clone())].into(),
        };
        let prefixes = [prefix, other];
        let installed = routes(&rotated, &prefixes, &BTreeSet::new()).unwrap();
        assert_eq!(installed, [(address, [3; 32]), (ipv6, [3; 32])].into());
        assert_eq!(read_back(stamp, [[3; 32]], &installed).unwrap(), rotated);
        assert!(read_back(stamp, [[2; 32]], &installed).is_err());
        assert_ne!(
            read_back(stamp, [[3; 32]], &BTreeMap::new()).unwrap(),
            rotated
        );
        assert!(routes(&plan, &[prefix], &BTreeSet::new()).is_err());
        assert!(routes(&plan, &prefixes, &[address].into()).is_err());

        let mut mixed = plan;
        mixed.peers.insert([3; 32], peer);
        assert!(routes(&mixed, &prefixes, &BTreeSet::new()).is_err());
        mixed.peers.remove(&[2; 32]);
        mixed.peers.get_mut(&[3; 32]).unwrap().grace = Some(crate::Grace {
            previous_key: [2; 32],
            deadline: Duration::from_secs(1),
        });
        assert!(routes(&mixed, &prefixes, &BTreeSet::new()).is_err());
    }
}
