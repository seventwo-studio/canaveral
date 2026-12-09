use crate::EndpointName;
use std::net::Ipv4Addr;

const HEADER: usize = 12;
pub(crate) const MAX_QUERY: usize = 512;
#[cfg(any(target_os = "linux", test))]
pub(crate) const MAX_TCP_REPLY: usize = 800;

#[derive(Debug, Eq, PartialEq)]
pub struct DnsQuestion {
    end: usize,
    r#type: u16,
    name: Option<EndpointName>,
    project_zone: bool,
}

impl DnsQuestion {
    /// Accept one uncompressed IN question and optionally one EDNS(0) OPT.
    pub fn parse(query: &[u8]) -> Option<Self> {
        if !(HEADER + 5..=MAX_QUERY).contains(&query.len())
            || query[2] & 0xfe != 0
            || query[3] & !0x30 != 0
            || query[4..11] != [0, 1, 0, 0, 0, 0, 0]
        {
            return None;
        }
        let mut labels = Vec::new();
        let mut position = HEADER;
        loop {
            let count = usize::from(*query.get(position)?);
            position += 1;
            if count == 0 {
                break;
            }
            if count > 63 || position + count > HEADER + 254 {
                return None;
            }
            let label = query.get(position..position + count)?;
            if !label
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
            {
                return None;
            }
            labels.push(label.to_ascii_lowercase());
            position += count;
        }
        if labels.is_empty() || query.get(position + 2..position + 4)? != [0, 1] {
            return None;
        }
        let end = position + 4;
        match (query[11], &query[end..]) {
            (0, []) => {}
            (1, opt) if valid_opt(opt) => {}
            _ => return None,
        }
        let r#type = u16::from_be_bytes(query[position..position + 2].try_into().ok()?);
        let project_zone = labels.last().is_some_and(|label| label == b"cnv");
        let name = if project_zone && labels.len() == 2 {
            String::from_utf8(labels.remove(0)).ok()?.try_into().ok()
        } else {
            None
        };
        Some(Self {
            end,
            r#type,
            name,
            project_zone,
        })
    }
}

fn valid_opt(opt: &[u8]) -> bool {
    if opt.len() < 11
        || opt[..3] != [0, 0, 41]
        || opt[5..7] != [0, 0]
        || usize::from(u16::from_be_bytes([opt[9], opt[10]])) != opt.len() - 11
    {
        return false;
    }
    let mut options = &opt[11..];
    while let [_, _, high, low, rest @ ..] = options {
        let length = usize::from(u16::from_be_bytes([*high, *low]));
        let Some(next) = rest.get(length..) else {
            return false;
        };
        options = next;
    }
    options.is_empty()
}

#[derive(Debug, Eq, PartialEq)]
pub enum DnsAction {
    Reply(Vec<u8>),
    Forward,
    Drop,
}

/// Project answers have TTL zero so cached readiness does not extend an
/// attachment's lifetime. Outbound forwarding is separately authenticated.
pub fn resolve(
    query: &[u8],
    outbound: bool,
    lookup: impl FnOnce(&EndpointName) -> Vec<Ipv4Addr>,
) -> DnsAction {
    resolve_checked(query, outbound, |name| Some(lookup(name)))
}

pub(crate) fn resolve_checked(
    query: &[u8],
    outbound: bool,
    lookup: impl FnOnce(&EndpointName) -> Option<Vec<Ipv4Addr>>,
) -> DnsAction {
    resolve_with_limit(query, outbound, MAX_QUERY, lookup)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn resolve_tcp(
    query: &[u8],
    lookup: impl FnOnce(&EndpointName) -> Option<Vec<Ipv4Addr>>,
) -> DnsAction {
    resolve_with_limit(query, false, MAX_TCP_REPLY, lookup)
}

fn resolve_with_limit(
    query: &[u8],
    outbound: bool,
    max_reply: usize,
    lookup: impl FnOnce(&EndpointName) -> Option<Vec<Ipv4Addr>>,
) -> DnsAction {
    let Some(question) = DnsQuestion::parse(query) else {
        if query.len() < HEADER || query[2] & 0x80 != 0 {
            return DnsAction::Drop;
        }
        let mut reply = vec![0; HEADER];
        reply[..2].copy_from_slice(&query[..2]);
        reply[2] = 0x80 | (query[2] & 0x79);
        reply[3] = 1;
        return DnsAction::Reply(reply);
    };
    if !question.project_zone && outbound && matches!(question.r#type, 1 | 28) {
        return DnsAction::Forward;
    }
    let addresses = question
        .name
        .as_ref()
        .map_or_else(|| Some(Vec::new()), lookup);
    let code = if !question.project_zone {
        5
    } else if addresses.is_none() {
        2
    } else if addresses.as_ref().is_some_and(Vec::is_empty) {
        3
    } else {
        0
    };
    let mut answer = query[..question.end].to_vec();
    answer[2] = 0x80 | (query[2] & 1);
    answer[3] = code;
    answer[11] = 0;
    let mut count = 0u16;
    if question.r#type == 1 {
        if let Some(addresses) = addresses {
            if addresses.len() > (max_reply - answer.len()) / 16 {
                answer[2] |= 0x02; // TC: retry over TCP for the full set.
            } else {
                for address in addresses {
                    answer.extend([0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 0, 0, 4]);
                    answer.extend(address.octets());
                    count += 1;
                }
            }
        }
    }
    answer[6..8].copy_from_slice(&count.to_be_bytes());
    DnsAction::Reply(answer)
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn matching_response(query: &[u8], reply: &[u8]) -> bool {
    let Some(question) = DnsQuestion::parse(query) else {
        return false;
    };
    reply.len() >= question.end
        && reply.len() <= MAX_QUERY
        && reply[..2] == query[..2]
        && reply[2] & 0xf8 == 0x80
        && reply[4..6] == [0, 1]
        && reply[HEADER..question.end] == query[HEADER..question.end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(labels: &[&str], kind: u16) -> Vec<u8> {
        let mut bytes = vec![1, 2, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in labels {
            bytes.push(label.len() as u8);
            bytes.extend(label.as_bytes());
        }
        bytes.push(0);
        bytes.extend(kind.to_be_bytes());
        bytes.extend([0, 1]);
        bytes
    }

    #[test]
    fn large_service_answers_use_tcp_for_all_32_addresses() {
        let query = query(&["svc-01234567-0123-4567-89ab-0123456789ab", "cnv"], 1);
        let addresses: Vec<_> = (2..34)
            .map(|host| Ipv4Addr::new(10, 128, 0, host))
            .collect();
        let DnsAction::Reply(udp) = resolve(&query, false, |_| addresses.clone()) else {
            panic!("expected truncation");
        };
        assert_eq!(udp[2] & 0x02, 0x02);
        assert_eq!(&udp[6..8], &[0, 0]);
        assert!(udp.len() <= MAX_QUERY);
        let DnsAction::Reply(tcp) = resolve_tcp(&query, |_| Some(addresses.clone())) else {
            panic!("expected TCP answer");
        };
        assert_eq!(tcp[2] & 0x02, 0);
        assert_eq!(&tcp[6..8], &[0, 32]);
        assert!(tcp.len() <= MAX_TCP_REPLY);
        for (record, address) in tcp[query.len()..].as_chunks::<16>().0.iter().zip(addresses) {
            assert_eq!(record[6..10], [0, 0, 0, 0]);
            assert_eq!(record[12..], address.octets());
        }
    }

    #[test]
    fn project_queries_are_scoped_authoritative_and_never_forwarded() {
        let request = query(&["WeB", "CnV"], 1);
        let address = Ipv4Addr::new(10, 1, 2, 3);
        let DnsAction::Reply(reply) = resolve(&request, true, |name| {
            assert_eq!(name.as_str(), "web");
            vec![address]
        }) else {
            panic!("expected answer")
        };
        assert_eq!(reply[6..8], [0, 1]);
        assert_eq!(reply[reply.len() - 4..], address.octets());
        assert_eq!(reply[reply.len() - 10..reply.len() - 6], [0; 4]);
        let DnsAction::Reply(missing) = resolve(&request, true, |_| Vec::new()) else {
            panic!("expected NXDOMAIN")
        };
        assert_eq!(missing[3], 3);
        let other = query(&["example", "invalid"], 1);
        assert_eq!(
            resolve(&other, true, |_| unreachable!()),
            DnsAction::Forward
        );
        let DnsAction::Reply(denied) = resolve(&other, false, |_| unreachable!()) else {
            panic!("expected REFUSED")
        };
        assert_eq!(denied[3], 5);
    }

    #[test]
    fn unavailable_project_evidence_is_distinct_from_an_empty_answer() {
        let request = query(&["web", "cnv"], 1);
        let DnsAction::Reply(stale) = resolve_checked(&request, false, |_| None) else {
            panic!("expected SERVFAIL");
        };
        let DnsAction::Reply(empty) = resolve_checked(&request, false, |_| Some(Vec::new())) else {
            panic!("expected NXDOMAIN");
        };
        assert_eq!((stale[3], empty[3]), (2, 3));
        assert_eq!(&stale[6..8], [0, 0]);
        assert_eq!(&empty[6..8], [0, 0]);
    }

    #[test]
    fn stub_flags_edns_and_format_errors() {
        let request = query(&["web", "cnv"], 1);
        let mut edns = request.clone();
        edns[3] = 0x30;
        edns[11] = 1;
        edns.extend([0, 0, 41, 4, 208, 0, 0, 0, 0, 0, 0]);
        let lookup = |_: &EndpointName| vec![Ipv4Addr::new(10, 1, 2, 3)];
        assert_eq!(
            resolve(&edns, true, lookup),
            resolve(&request, true, lookup)
        );
        edns.push(0);
        let DnsAction::Reply(error) = resolve(&edns, true, |_| unreachable!()) else {
            panic!("expected FORMERR");
        };
        assert_eq!(error, [1, 2, 0x81, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn rejects_non_query_flags() {
        let request = query(&["web", "cnv"], 1);
        for (byte, bit) in [(2, 0x02), (3, 0x80)] {
            let mut invalid = request.clone();
            invalid[byte] |= bit;
            assert_eq!(
                resolve(&invalid, true, |_| unreachable!()),
                DnsAction::Reply(vec![1, 2, 0x81, 1, 0, 0, 0, 0, 0, 0, 0, 0])
            );
        }
    }

    #[test]
    fn resolver_seeded_hostile_packets_are_bounded() {
        let mut state = 0xa43f_9b6c_1945_885d_u64;
        println!("network DNS seed {state:#x}");
        let mut random = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let valid = query(&["web", "cnv"], 1);
        for case in 0..10_000 {
            let input: Vec<u8> = if case % 2 == 0 {
                (0..random() % 600).map(|_| random() as u8).collect()
            } else {
                let mut packet = valid.clone();
                let offset = random() as usize % packet.len();
                packet[offset] = random() as u8;
                packet
            };
            if let DnsAction::Reply(reply) =
                resolve(&input, true, |_| vec![Ipv4Addr::LOCALHOST; 100])
            {
                assert!(reply.len() <= MAX_QUERY && reply[..2] == input[..2]);
            }
        }
        let mut compressed = valid.clone();
        compressed[12] = 0xc0;
        assert_eq!(
            resolve(&compressed, true, |_| unreachable!()),
            DnsAction::Reply(vec![1, 2, 0x81, 1, 0, 0, 0, 0, 0, 0, 0, 0])
        );
    }
}

/// Records supplied in canonical replica order. Rotation never moves a
/// remote replica ahead of a local replica.
#[cfg(any(target_os = "linux", test))]
#[derive(Default)]
pub(crate) struct AddressGroups {
    pub local: Vec<Ipv4Addr>,
    pub remote: Vec<Ipv4Addr>,
}

#[cfg(any(target_os = "linux", test))]
mod rotation {
    use super::*;
    use crate::AttachmentId;
    use std::collections::BTreeMap;

    pub(crate) const NAMES_PER_CLIENT: usize = 64;

    #[derive(Default)]
    pub(crate) struct Rotation(BTreeMap<AttachmentId, BTreeMap<EndpointName, usize>>);

    impl Rotation {
        pub(crate) fn retain(&mut self, live: impl Fn(AttachmentId) -> bool) {
            self.0.retain(|client, _| live(*client));
        }

        pub(crate) fn order(
            &mut self,
            client: AttachmentId,
            name: &EndpointName,
            mut addresses: AddressGroups,
        ) -> Vec<Ipv4Addr> {
            let names = self.0.entry(client).or_default();
            if !names.contains_key(name) && names.len() == NAMES_PER_CLIENT {
                names.pop_first();
            }
            let turn = names.entry(name.clone()).or_default();
            for group in [&mut addresses.local, &mut addresses.remote] {
                if !group.is_empty() {
                    let offset = *turn % group.len();
                    group.rotate_left(offset);
                }
            }
            *turn = turn.wrapping_add(1);
            addresses.local.extend(addresses.remote);
            addresses.local
        }
    }

    #[test]
    fn rotates_groups_independently_per_querier_and_name() {
        let mut rotation = Rotation::default();
        let name: EndpointName = String::from("svc-test").try_into().unwrap();
        let other: EndpointName = String::from("svc-other").try_into().unwrap();
        let first = uuid::Uuid::from_u128(1).try_into().unwrap();
        let second = uuid::Uuid::from_u128(2).try_into().unwrap();
        let addresses = |group: &[u8]| {
            group
                .iter()
                .map(|&last| Ipv4Addr::new(10, 128, 0, last))
                .collect::<Vec<_>>()
        };
        let mut order = |client, name: &EndpointName| {
            rotation.order(
                client,
                name,
                AddressGroups {
                    local: addresses(&[2, 3]),
                    remote: addresses(&[4, 5, 6]),
                },
            )
        };
        assert_eq!(order(first, &name), addresses(&[2, 3, 4, 5, 6]));
        assert_eq!(order(first, &name), addresses(&[3, 2, 5, 6, 4]));
        assert_eq!(order(first, &other), addresses(&[2, 3, 4, 5, 6]));
        assert_eq!(order(second, &name), addresses(&[2, 3, 4, 5, 6]));
        assert_eq!(order(first, &name), addresses(&[2, 3, 6, 4, 5]));
        for index in 0..=NAMES_PER_CLIENT {
            order(first, &format!("svc-{index}").try_into().unwrap());
        }
        assert_eq!(order(second, &name), addresses(&[3, 2, 5, 6, 4]));
        rotation.retain(|client| client != first);
        assert_eq!(rotation.0.len(), 1);
    }
}

#[cfg(target_os = "linux")]
pub(crate) use rotation::Rotation;
