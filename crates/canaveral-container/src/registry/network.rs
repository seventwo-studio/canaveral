use super::PullError;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::net::IpAddr;
#[cfg(any(test, feature = "native-fixture"))]
use std::net::Ipv4Addr;
use std::sync::Arc;

#[derive(Clone, Default)]
pub(super) struct AccessPolicy {
    private: Arc<[IpAddr]>,
    #[cfg(any(test, feature = "native-fixture"))]
    loopback: bool,
}

impl AccessPolicy {
    pub(super) fn with_private(addresses: &[IpAddr]) -> Result<Self, PullError> {
        if addresses.len() > 64 || !addresses.iter().copied().all(private) {
            return Err(PullError::Limits);
        }
        Ok(Self {
            private: Arc::from(addresses),
            #[cfg(any(test, feature = "native-fixture"))]
            loopback: false,
        })
    }

    #[cfg(any(test, feature = "native-fixture"))]
    pub(super) fn loopback_fixture() -> Self {
        Self {
            loopback: true,
            ..Self::default()
        }
    }

    pub(super) fn permits(&self, address: IpAddr) -> bool {
        #[cfg(any(test, feature = "native-fixture"))]
        if self.loopback && address == IpAddr::V4(Ipv4Addr::LOCALHOST) {
            return true;
        }
        self.private.contains(&address) || public(address)
    }
}

impl Resolve for AccessPolicy {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = self.clone();
        Box::pin(async move {
            let answers = tokio::net::lookup_host((name.as_str(), 0)).await?;
            // Return the filtered addresses directly to the connector. A
            // preflight lookup followed by a second DNS lookup would race.
            let addresses: Vec<_> = answers
                .filter(|address| policy.permits(address.ip()))
                .collect();
            if addresses.is_empty() {
                return Err(
                    std::io::Error::other("registry DNS returned no permitted addresses").into(),
                );
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn private(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => v6.octets()[0] & 0xfe == 0xfc,
    }
}

fn public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [a, b, c, _] = address.octets();
            !address.is_private()
                && !matches!(
                    (a, b, c),
                    (0 | 127 | 224..=255, _, _)
                        | (100, 64..=127, _)
                        | (169, 254, _)
                        | (192, 0, 0 | 2)
                        | (192, 88, 99)
                        | (198, 18 | 19, _)
                        | (198, 51, 100)
                        | (203, 0, 113)
                )
        }
        IpAddr::V6(address) => {
            let [a, b, ..] = address.segments();
            // Global unicast only. Exclude transition, documentation and
            // protocol-assignment blocks, including NAT64 and mapped IPv4.
            (0x2000..=0x3fff).contains(&a)
                && !(a == 0x2001 && (b <= 0x1ff || b == 0xdb8))
                && a != 0x2002
                && a != 0x3fff
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_policy_keeps_only_public_or_exact_operator_private_answers() {
        let allowed = ["10.0.0.2".parse().unwrap(), "fd00::2".parse().unwrap()];
        let defaults = AccessPolicy::default();
        let operator = AccessPolicy::with_private(&allowed).unwrap();
        for address in [
            "0.0.0.0",
            "127.0.0.1",
            "169.254.169.254",
            "10.0.0.1",
            "100.64.0.1",
            "192.0.0.8",
            "192.0.2.1",
            "198.18.0.1",
            "224.1.1.1",
            "240.0.0.1",
            "::",
            "::1",
            "::ffff:8.8.8.8",
            "64:ff9b::a00:1",
            "2002:a00:1::",
            "fe80::1",
            "2001:db8::1",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2", // Teredo
            "ff00::1",
        ] {
            let address = address.parse().unwrap();
            assert!(!defaults.permits(address));
            assert!(!operator.permits(address));
            assert!(AccessPolicy::with_private(&[address]).is_err() || private(address));
        }
        for address in allowed {
            assert!(!defaults.permits(address));
            assert!(operator.permits(address));
        }
        for address in ["8.8.8.8", "2606:4700::1111"] {
            assert!(defaults.permits(address.parse().unwrap()));
        }
    }

    #[test]
    fn connector_resolver_filters_localhost_answers() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let name: Name = "localhost".parse().unwrap();
            assert!(AccessPolicy::default()
                .resolve("localhost".parse().unwrap())
                .await
                .is_err());
            let addresses: Vec<_> = AccessPolicy::loopback_fixture()
                .resolve(name)
                .await
                .unwrap()
                .collect();
            assert!(!addresses.is_empty());
            assert!(addresses
                .iter()
                .all(|address| address.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST)));
        });
    }
}
