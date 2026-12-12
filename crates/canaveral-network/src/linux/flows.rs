use crate::{Error, Subnet};
use std::collections::BTreeSet;
use std::net::Ipv4Addr;

const TUPLE_FIELDS: [&str; 4] = ["--orig-src", "--orig-dst", "--reply-src", "--reply-dst"];
const MAX_DELETES: usize = 16;

#[derive(Debug)]
pub(crate) enum DrainFailure {
    ListRefused(Error),
    ReadBackRefused(Error),
    InvalidListing,
    StillPresent,
}

pub(crate) fn drain(
    subnet: Subnet,
    mut list: impl FnMut() -> Result<Vec<u8>, Error>,
    mut delete: impl FnMut(&str, Ipv4Addr),
) -> Result<(), DrainFailure> {
    let matches = selectors(subnet, &list().map_err(DrainFailure::ListRefused)?)?;
    if matches.is_empty() {
        return Ok(());
    }
    for (field, address) in matches.into_iter().take(MAX_DELETES) {
        delete(TUPLE_FIELDS[field], address);
    }
    // Deletes can race expiry and report no match. Only a successful listing
    // with no matching tuple can release the reservation.
    let remaining = selectors(subnet, &list().map_err(DrainFailure::ReadBackRefused)?)?;
    if !remaining.is_empty() {
        return Err(DrainFailure::StillPresent);
    }
    Ok(())
}

fn selectors(subnet: Subnet, listing: &[u8]) -> Result<BTreeSet<(usize, Ipv4Addr)>, DrainFailure> {
    let listing = std::str::from_utf8(listing).map_err(|_| DrainFailure::InvalidListing)?;
    let mut matches = BTreeSet::new();
    for line in listing.lines().filter(|line| !line.trim().is_empty()) {
        // conntrack's default listing prints the original src/dst pair first,
        // followed by the reply pair. Other columns depend on the protocol.
        let mut tuples = line
            .split_ascii_whitespace()
            .filter_map(|column| column.split_once('='))
            .filter(|(key, _)| matches!(*key, "src" | "dst"));
        let mut matched = None;
        for (index, expected) in ["src", "dst", "src", "dst"].into_iter().enumerate() {
            let (key, address) = tuples.next().ok_or(DrainFailure::InvalidListing)?;
            let address: Ipv4Addr = address.parse().map_err(|_| DrainFailure::InvalidListing)?;
            if key != expected {
                return Err(DrainFailure::InvalidListing);
            }
            if matched.is_none()
                && (u32::from(address) ^ u32::from(subnet.base)) >> (32 - subnet.prefix) == 0
            {
                matched = Some((index, address));
            }
        }
        if tuples.next().is_some() {
            return Err(DrainFailure::InvalidListing);
        }
        matches.extend(matched);
    }
    Ok(matches)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn subnet() -> Subnet {
        Subnet {
            base: Ipv4Addr::new(10, 161, 0, 0),
            prefix: 27,
        }
    }

    fn row(index: usize, address: Ipv4Addr) -> String {
        let mut tuple = [Ipv4Addr::new(192, 0, 2, 1); 4];
        tuple[index] = address;
        let [source, destination, reply_source, reply_destination] = tuple;
        format!("udp 17 29 src={source} dst={destination} sport=42 dport=53 [UNREPLIED] src={reply_source} dst={reply_destination} sport=53 dport=42 mark=0 use=1\n")
    }

    #[test]
    fn all_conntrack_directions_require_empty_readback() {
        let address = Ipv4Addr::new(10, 161, 0, 3);
        let matching: String = (0..4).map(|index| row(index, address)).collect();
        let other = row(0, Ipv4Addr::new(10, 161, 0, 32));
        let initial = format!("{matching}{other}");
        let mut snapshots = [initial.as_bytes().to_vec(), other.into_bytes()].into_iter();
        let mut deleted = Vec::new();
        assert!(drain(
            subnet(),
            || Ok(snapshots.next().unwrap()),
            |field, ip| {
                deleted.push((field.to_owned(), ip.to_string()));
            }
        )
        .is_ok());
        assert_eq!(
            deleted,
            [
                ("--orig-src".into(), "10.161.0.3".into()),
                ("--orig-dst".into(), "10.161.0.3".into()),
                ("--reply-src".into(), "10.161.0.3".into()),
                ("--reply-dst".into(), "10.161.0.3".into()),
            ]
        );

        assert!(matches!(
            drain(subnet(), || Ok(matching.as_bytes().to_vec()), |_, _| {}),
            Err(DrainFailure::StillPresent)
        ));
        assert!(matches!(
            drain(
                subnet(),
                || Ok(b"udp 17 src=10.161.0.3 dst=192.0.2.1".to_vec()),
                |_, _| unreachable!()
            ),
            Err(DrainFailure::InvalidListing)
        ));
        assert!(matches!(
            drain(subnet(), || Err(Error::Engine), |_, _| unreachable!()),
            Err(DrainFailure::ListRefused(Error::Engine))
        ));
        let first = Cell::new(true);
        assert!(matches!(
            drain(
                subnet(),
                || if first.replace(false) {
                    Ok(matching.as_bytes().to_vec())
                } else {
                    Err(Error::Engine)
                },
                |_, _| {}
            ),
            Err(DrainFailure::ReadBackRefused(Error::Engine))
        ));
        let exact = Subnet {
            base: address,
            prefix: 32,
        };
        let mut output = [row(3, address).into_bytes(), Vec::new()].into_iter();
        assert!(drain(
            exact,
            || Ok(output.next().unwrap()),
            |field, ip| {
                assert_eq!((field, ip), ("--reply-dst", address));
            }
        )
        .is_ok());
    }

    #[test]
    fn large_drain_does_a_bounded_batch_and_keeps_remaining_flows_held() {
        let rows: Vec<_> = (1..=MAX_DELETES as u8 + 1)
            .map(|host| row(0, Ipv4Addr::new(10, 161, 0, host)))
            .collect();
        let rows = RefCell::new(rows);
        let mut deletions = 0;
        assert!(matches!(
            drain(
                subnet(),
                || Ok(rows.borrow().concat().into_bytes()),
                |_, _| {
                    deletions += 1;
                    rows.borrow_mut().remove(0);
                }
            ),
            Err(DrainFailure::StillPresent)
        ));
        assert_eq!(deletions, MAX_DELETES);
        assert!(drain(
            subnet(),
            || Ok(rows.borrow().concat().into_bytes()),
            |_, _| {
                rows.borrow_mut().clear();
            }
        )
        .is_ok());
    }
}
