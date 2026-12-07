use crate::Error;

pub(crate) fn drain(
    mut list: impl FnMut(&str) -> Result<bool, Error>,
    mut delete: impl FnMut(&str) -> Result<(), Error>,
) -> Result<(), Error> {
    for tuple in ["--orig-src", "--orig-dst", "--reply-src", "--reply-dst"] {
        if list(tuple)? {
            // Deletion can race expiry and report no match. A successful
            // read-back, rather than the deletion status, proves absence.
            let _ = delete(tuple);
            if list(tuple)? {
                return Err(Error::Engine);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn all_conntrack_directions_require_empty_readback() {
    use std::cell::RefCell;
    use std::collections::BTreeSet;

    let original = BTreeSet::from(["--orig-src", "--orig-dst", "--reply-src", "--reply-dst"]);
    let flows = RefCell::new(original.clone());
    assert!(drain(
        |tuple| Ok(flows.borrow().contains(tuple)),
        |tuple| {
            assert!(flows.borrow_mut().remove(tuple));
            Err(Error::Engine)
        },
    )
    .is_ok());
    assert!(flows.into_inner().is_empty());
    assert!(matches!(
        drain(|tuple| Ok(tuple == "--reply-dst"), |_| Ok(())),
        Err(Error::Engine)
    ));
    assert!(matches!(
        drain(|_| Err(Error::Engine), |_| unreachable!()),
        Err(Error::Engine)
    ));
}
