use crate::{ErrorCode, Fingerprint, NodeActor, Object, ProjectScope, Timestamp, Version};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use uuid::Uuid;

pub const HOSTNAME_PROOF_MAX_AGE: u64 = 30;
pub const HOSTNAME_FAILED_PROOF_INTERVAL: u64 = 5;
pub const HOSTNAME_PROOF_PREFIX: &str = "_canaveral.";
pub const MAX_INGRESS_HOSTNAME_BYTES: usize = 253 - HOSTNAME_PROOF_PREFIX.len();
const RESERVED_ZONES: &[&str] = &[
    "cnv",
    "localhost",
    "invalid",
    "local",
    "internal",
    "home.arpa",
    "onion",
    "test",
    "example",
    "in-addr.arpa",
    "ip6.arpa",
];
pub const MAX_HOSTNAME_ORDERS_PER_DAY: u16 = 1024;

/// DNS uses absolute names. The project resolver owns the entire .cnv zone.
pub fn canonical_hostname(name: &str) -> Result<String, ErrorCode> {
    let invalid = ErrorCode::HostnameInvalid;
    if name.len() > 1024 {
        return Err(invalid);
    }
    use idna::uts46::{AsciiDenyList, DnsLength, Hyphens, Uts46};
    let ascii = Uts46::new()
        .to_ascii(
            name.as_bytes(),
            AsciiDenyList::STD3,
            Hyphens::Check,
            DnsLength::VerifyAllowRootDot,
        )
        .map_err(|_| invalid)?;
    let name = ascii.strip_suffix('.').unwrap_or(&ascii);
    if RESERVED_ZONES.iter().any(|zone| {
        name == *zone
            || name
                .strip_suffix(zone)
                .is_some_and(|prefix| prefix.ends_with('.'))
    }) {
        return Err(ErrorCode::HostnameReserved);
    }
    if name.len() > MAX_INGRESS_HOSTNAME_BYTES
        || !name.contains('.')
        || name.parse::<IpAddr>().is_ok()
        || ipv4_number_name(name)
        || name.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return Err(invalid);
    }
    Ok(name.to_ascii_lowercase())
}

fn ipv4_number_name(name: &str) -> bool {
    let labels = name.split('.');
    labels.clone().count() <= 4
        && labels.into_iter().all(|label| {
            !label.is_empty()
                && (label.bytes().all(|byte| byte.is_ascii_digit())
                    || label.strip_prefix("0x").is_some_and(|digits| {
                        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
                    }))
        })
}

pub fn hostname_proof_token(
    installation: Uuid,
    project: ProjectScope,
    hostname: &str,
    generation: Version,
) -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    let identity = serde_json::to_vec(&(installation, project, hostname, generation))
        .expect("hostname proof identity");
    format!(
        "canaveral-v1={}",
        URL_SAFE_NO_PAD.encode(Fingerprint::of(&identity).bytes())
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostnameLimits {
    pub project_hostnames: u16,
    pub hostname_connections_per_node: u16,
    pub project_orders_per_day: u16,
    pub installation_orders_per_day: u16,
}

impl Default for HostnameLimits {
    fn default() -> Self {
        Self {
            project_hostnames: 16,
            hostname_connections_per_node: 256,
            project_orders_per_day: 4,
            installation_orders_per_day: 20,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SharedWebListeners {
    pub addresses: Vec<IpAddr>,
    pub ports: Vec<u16>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostnameState {
    Pending,
    Verified,
    Active,
    Withdrawing,
    Released,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostnameProofResult {
    Matched,
    TokenMissing,
    LookupFailed,
    LookupTimedOut,
    AnswerLimitExceeded,
    InvalidAnswer,
    HostnameUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostnameVerification {
    pub generation: Version,
    pub result: HostnameProofResult,
    pub observed_at: Timestamp,
    pub verifier: NodeActor,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostnameNode {
    pub node: NodeActor,
    pub ready: bool,
    pub withdrawn: bool,
    pub grant_deadline: Option<Timestamp>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostnameClaim {
    pub route: Object,
    pub route_generation: Version,
    pub hostname: String,
    pub generation: Version,
    pub nodes: Vec<HostnameNode>,
    pub state: HostnameState,
    pub verification: Option<HostnameVerification>,
    // Each new order consumes one fresh verification. The order ID pins the
    // external intent until reconciliation resolves its outcome.
    #[serde(default)]
    pub last_failed_proof_at: Option<Timestamp>,
    pub proof_revision: Version,
    pub ordered_proof_revision: Version,
    pub order_attempt: Option<Uuid>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostnameStatus {
    pub route_id: Uuid,
    pub hostname: String,
    pub generation: Version,
    pub state: HostnameState,
    pub verification: Option<HostnameVerification>,
    pub txt_name: String,
    pub txt_value: String,
    pub nodes: Vec<Uuid>,
    pub ready_nodes: Vec<Uuid>,
    #[serde(default)]
    pub certificate: crate::HostnameCertificateStatus,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum HostnameQuery {
    Limits,
    SharedListeners {
        node_id: Uuid,
    },
    Status {
        route: Object,
    },
    /// Internal progress view for resuming a committed certificate order.
    Order {
        route: Object,
    },
    Work {
        after: Option<Uuid>,
    },
    AcmeAccount {
        environment: crate::AcmeEnvironment,
    },
    WrappingKey,
    IngressCertificate {
        route: Object,
        generation: Version,
        identity_revision: Version,
    },
    /// Control-side preflight for an authorized DNS lookup.
    Verification {
        route: Object,
        operation_id: Option<Uuid>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_hostname_accepts_exact_names_and_refuses_non_dns_inputs() {
        for (input, expected) in [
            ("APP.Example.COM.", "app.example.com"),
            ("bücher.example.com", "xn--bcher-kva.example.com"),
            ("bücher。example。com。", "xn--bcher-kva.example.com"),
            ("xn--bcher-kva.example.com", "xn--bcher-kva.example.com"),
            ("example.com", "example.com"),
        ] {
            assert_eq!(canonical_hostname(input).unwrap(), expected);
        }
        for input in [
            "",
            ".",
            "single",
            "example.com..",
            "127.0.0.1",
            "0x7f.0x1",
            "::1",
            "[2001:db8::1]",
            "*.example.com",
            "a..com",
            "a_b.example",
            "-a.example",
            "a-.example",
            "https://a.example",
            "a.example:443",
            "xn--.example",
            "a.example ",
            "a.example\n",
        ] {
            assert_eq!(
                canonical_hostname(input),
                Err(ErrorCode::HostnameInvalid),
                "{input}"
            );
        }
        for name in [
            "localhost",
            "a.localhost",
            "a.invalid",
            "a.local",
            "a.internal",
            "home.arpa",
            "a.home.arpa",
            "a.onion",
            "a.test",
            "a.example",
            "example",
            "1.in-addr.arpa",
            "1.ip6.arpa",
            "a.cnv",
            "a.b.CNV.",
        ] {
            assert_eq!(canonical_hostname(name), Err(ErrorCode::HostnameReserved));
        }
        let max = [
            "x".repeat(63),
            "x".repeat(63),
            "x".repeat(63),
            "x".repeat(50),
        ]
        .join(".");
        assert_eq!(
            canonical_hostname(&max).unwrap().len(),
            MAX_INGRESS_HOSTNAME_BYTES
        );
        assert!(canonical_hostname(&format!("{max}x")).is_err());
        assert!(canonical_hostname(&format!("{}.example", "x".repeat(64))).is_err());
    }
}
