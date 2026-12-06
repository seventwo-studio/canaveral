use crate::EndpointName;
use std::net::Ipv4Addr;

const HEADER: usize = 12;
const MAX_QUERY: usize = 512;

#[derive(Debug, Eq, PartialEq)]
pub struct DnsQuestion {
    end: usize,
    r#type: u16,
    name: Option<EndpointName>,
    project_zone: bool,
}

impl DnsQuestion {
    /// Accept one uncompressed IN question and reject trailing records.
    pub fn parse(query: &[u8]) -> Option<Self> {
        if !(HEADER + 5..=MAX_QUERY).contains(&query.len())
            || query[2] & 0xfe != 0
            || query[3] != 0
            || query[4..12] != [0, 1, 0, 0, 0, 0, 0, 0]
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
        if labels.is_empty() || query.len() != position + 4 || query[position + 2..] != [0, 1] {
            return None;
        }
        let r#type = u16::from_be_bytes(query[position..position + 2].try_into().ok()?);
        let project_zone = labels.last().is_some_and(|label| label == b"cnv");
        let name = if project_zone && labels.len() == 2 {
            String::from_utf8(labels.remove(0)).ok()?.try_into().ok()
        } else {
            None
        };
        Some(Self {
            end: position + 4,
            r#type,
            name,
            project_zone,
        })
    }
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
    let Some(question) = DnsQuestion::parse(query) else {
        return DnsAction::Drop;
    };
    if !question.project_zone && outbound && matches!(question.r#type, 1 | 28) {
        return DnsAction::Forward;
    }
    let addresses = question.name.as_ref().map(lookup).unwrap_or_default();
    let code = if !question.project_zone {
        5
    } else if addresses.is_empty() {
        3
    } else {
        0
    };
    let mut answer = query[..question.end].to_vec();
    answer[2] = 0x80 | (query[2] & 1);
    answer[3] = code;
    let mut count = 0u16;
    if question.r#type == 1 {
        for address in addresses.into_iter().take((MAX_QUERY - answer.len()) / 16) {
            answer.extend([0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 0, 0, 4]);
            answer.extend(address.octets());
            count += 1;
        }
    }
    answer[6..8].copy_from_slice(&count.to_be_bytes());
    DnsAction::Reply(answer)
}

#[cfg(target_os = "linux")]
pub(crate) fn matching_response(query: &[u8], reply: &[u8]) -> bool {
    DnsQuestion::parse(query).is_some()
        && reply.len() >= query.len()
        && reply.len() <= MAX_QUERY
        && reply[..2] == query[..2]
        && reply[2] & 0xf8 == 0x80
        && reply[4..6] == [0, 1]
        && reply[12..query.len()] == query[12..]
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
            DnsAction::Drop
        );
    }
}
