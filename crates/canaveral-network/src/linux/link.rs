use serde::Deserialize;

#[derive(Deserialize)]
pub(crate) struct Link {
    pub(crate) ifname: String,
    pub(crate) address: Option<String>,
    pub(crate) ifalias: Option<String>,
    pub(crate) master: Option<String>,
    pub(crate) flags: Vec<String>,
    linkinfo: Option<LinkKind>,
}

#[derive(Deserialize)]
struct LinkKind {
    info_kind: Option<String>,
}

impl Link {
    pub(crate) fn is_kind(&self, kind: &str) -> bool {
        self.linkinfo
            .as_ref()
            .and_then(|link| link.info_kind.as_deref())
            == Some(kind)
    }

    pub(crate) fn is_up(&self) -> bool {
        self.flags.iter().any(|flag| flag == "UP")
    }

    // Only the pending creation can use this proof. A normal audit or detach
    // needs the final ownership alias.
    pub(crate) fn matches_creation(&self, name: &str, kind: &str, address: &str) -> bool {
        self.ifname == name
            && self.ifalias.is_none()
            && self.master.is_none()
            && !self.is_up()
            && self.is_kind(kind)
            && self.address.as_deref() == Some(address)
    }
}

#[cfg(test)]
#[test]
fn pending_creation_requires_a_down_unlabelled_link_with_the_expected_mac() {
    let mut link: Link = serde_json::from_str(
        r#"{"ifname":"cbfixture","address":"02:00:00:00:00:01","flags":["BROADCAST"],
            "linkinfo":{"info_kind":"bridge"}}"#,
    )
    .unwrap();
    let mac = "02:00:00:00:00:01";
    assert!(link.matches_creation("cbfixture", "bridge", mac));
    assert!(!link.matches_creation("cbfixture", "bridge", "02:00:00:00:00:02"));
    assert!(!link.matches_creation("cbfixture", "veth", mac));
    assert!(!link.matches_creation("other", "bridge", mac));
    link.flags.push("UP".into());
    assert!(!link.matches_creation("cbfixture", "bridge", mac));
    link.flags.pop();
    link.master = Some("foreign".into());
    assert!(!link.matches_creation("cbfixture", "bridge", mac));
    link.master = None;
    link.ifalias = Some("foreign".into());
    assert!(!link.matches_creation("cbfixture", "bridge", mac));
}
