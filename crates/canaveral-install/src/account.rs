use crate::{
    host::{command, output_text},
    Error, Host, Layout, Platform, Result,
};
use serde::{Deserialize, Serialize};

const GETENT: &str = "/usr/bin/getent";
const DSCL: &str = "/usr/bin/dscl";
const LOCAL: &str = "/Local/Default";
const ID: &str = "/usr/bin/id";
const HOME: &str = "/nonexistent";
const LINUX_SHELL: &str = "/usr/sbin/nologin";
const MAC_SHELL: &str = "/usr/bin/false";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Account {
    pub uid: u32,
    pub gid: u32,
    pub marker: String,
}

impl Account {
    pub fn owner(&self) -> (u32, u32) {
        (self.uid, self.gid)
    }

    fn comment(&self) -> String {
        format!("Canaveral Core {}", self.marker)
    }
}

fn foreign(layout: Layout) -> Error {
    Error::Foreign(format!("service account {}", layout.account))
}

fn getent(host: &impl Host, db: &str, key: &str) -> Result<Option<String>> {
    let output = host.run(GETENT, &[db, key])?;
    match output.status {
        Some(0) => Ok(Some(output_text(&output)?.trim_end().to_owned())),
        Some(2) => Ok(None),
        _ => Err(Error::Command(format!("{GETENT} {db}"))),
    }
}

fn mac_find(host: &impl Host, attribute: &str, value: &str) -> Result<String> {
    let output = command(
        host,
        "/usr/bin/dscacheutil",
        &["-q", "user", "-a", attribute, value],
    )?;
    Ok(output_text(&output)?.trim().to_owned())
}

fn name_exists(host: &impl Host, layout: Layout) -> Result<bool> {
    match layout.platform {
        Platform::Linux => Ok(getent(host, "passwd", layout.account)?.is_some()),
        Platform::MacOs => Ok(!mac_find(host, "name", layout.account)?.is_empty()),
    }
}

fn uid_exists(host: &impl Host, layout: Layout, uid: u32) -> Result<bool> {
    let key = uid.to_string();
    match layout.platform {
        Platform::Linux => Ok(getent(host, "passwd", &key)?.is_some()),
        Platform::MacOs => Ok(!mac_find(host, "uid", &key)?.is_empty()),
    }
}

pub(crate) fn plan(host: &impl Host, layout: Layout) -> Result<Account> {
    if name_exists(host, layout)? {
        return Err(foreign(layout));
    }
    let (group_user, candidates) = match layout.platform {
        Platform::Linux => ("nobody", 600..1000),
        Platform::MacOs => ("daemon", 400..500),
    };
    let gid = output_text(&command(host, ID, &["-g", group_user])?)?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|gid| *gid != 0 && *gid != u32::MAX)
        .ok_or(Error::Invalid(
            "could not select an unprivileged primary group",
        ))?;
    for uid in candidates {
        if !uid_exists(host, layout, uid)? {
            return Ok(Account {
                uid,
                gid,
                marker: host.new_marker(),
            });
        }
    }
    Err(Error::Invalid(
        "no unused service UID in the system account range",
    ))
}

/// Verifies the record inside the account database, independently of its name.
pub(crate) fn owned(host: &impl Host, layout: Layout, expected: &Account) -> Result<bool> {
    if !name_exists(host, layout)? {
        if uid_exists(host, layout, expected.uid)? {
            return Err(foreign(layout));
        }
        return Ok(false);
    }
    let uid = expected.uid.to_string();
    let gid = expected.gid.to_string();
    match layout.platform {
        Platform::Linux => {
            let actual = getent(host, "passwd", layout.account)?.ok_or_else(|| foreign(layout))?;
            let fields: Vec<_> = actual.split(':').collect();
            let canonical = [
                layout.account,
                "x",
                &uid,
                &gid,
                &expected.comment(),
                HOME,
                LINUX_SHELL,
            ];
            if fields != canonical || getent(host, "passwd", &uid)?.as_deref() != Some(&actual) {
                return Err(foreign(layout));
            }
            let shadow = getent(host, "shadow", layout.account)?.ok_or_else(|| foreign(layout))?;
            let groups = command(host, ID, &["-G", layout.account])?;
            if !shadow
                .split(':')
                .nth(1)
                .is_some_and(|field| matches!(field, "!" | "!!" | "*"))
                || output_text(&groups)?.trim() != gid
            {
                return Err(foreign(layout));
            }
        }
        Platform::MacOs => {
            let path = format!("/Users/{}", layout.account);
            let output = command(host, DSCL, &[LOCAL, "-read", &path])?;
            let record = output_text(&output)?;
            let marker = expected.marker.to_ascii_uppercase();
            let comment = expected.comment();
            let fields = [
                ("RecordName", layout.account),
                ("UniqueID", uid.as_str()),
                ("PrimaryGroupID", gid.as_str()),
                ("GeneratedUID", marker.as_str()),
                ("RealName", comment.as_str()),
                ("NFSHomeDirectory", HOME),
                ("UserShell", MAC_SHELL),
                ("Password", "*"),
                ("IsHidden", "1"),
            ];
            let has_field = |key: &str, value: &str| {
                record
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .any(|(attr, data)| attr == key && data.trim().eq_ignore_ascii_case(value))
            };
            let groups = command(host, ID, &["-G", layout.account])?;
            let uid_match = mac_find(host, "uid", &uid)?;
            let uid_names: Vec<_> = uid_match
                .lines()
                .filter_map(|line| line.strip_prefix("name: "))
                .collect();
            if fields
                .into_iter()
                .any(|(key, value)| !has_field(key, value))
                || record
                    .lines()
                    .filter_map(|line| line.strip_prefix("AuthenticationAuthority:"))
                    .any(|value| value.trim() != ";DisabledUser;")
                || output_text(&groups)?
                    .split_whitespace()
                    .any(|group| matches!(group, "0" | "80"))
                || uid_names != [layout.account]
            {
                return Err(foreign(layout));
            }
        }
    }
    Ok(true)
}

pub(crate) fn create(host: &impl Host, layout: Layout, account: &Account) -> Result<()> {
    if owned(host, layout, account)? {
        return Ok(());
    }
    let uid = account.uid.to_string();
    let gid = account.gid.to_string();
    let comment = account.comment();
    match layout.platform {
        Platform::Linux => {
            command(
                host,
                "/usr/sbin/useradd",
                &[
                    "--system",
                    "--uid",
                    &uid,
                    "--gid",
                    &gid,
                    "--no-user-group",
                    "--no-create-home",
                    "--home-dir",
                    HOME,
                    "--shell",
                    LINUX_SHELL,
                    "--comment",
                    &comment,
                    "--password",
                    "!",
                    "--no-log-init",
                    layout.account,
                ],
            )?;
        }
        Platform::MacOs => {
            let path = format!("{}/account.import", layout.assets);
            let bytes = import_document(layout, account);
            host.atomic_write(&path, bytes.as_bytes(), 0o600)?;
            // Ignore mode never edits a conflicting name, UID or GID.
            command(host, "/usr/bin/dsimport", &[&path, LOCAL, "I"])?;
        }
    }
    if !owned(host, layout, account)? {
        return Err(Error::Invalid(
            "service account creation did not produce the expected record",
        ));
    }
    Ok(())
}

pub(crate) fn import_document(layout: Layout, account: &Account) -> String {
    let uid = account.uid;
    let gid = account.gid;
    let comment = account.comment();
    format!(
                "0x0A 0x5C 0x3A 0x2C dsRecTypeStandard:Users 9 dsAttrTypeStandard:RecordName \
                 dsAttrTypeStandard:Password dsAttrTypeStandard:UniqueID dsAttrTypeStandard:PrimaryGroupID \
                 dsAttrTypeStandard:RealName dsAttrTypeStandard:NFSHomeDirectory dsAttrTypeStandard:UserShell \
                 dsAttrTypeStandard:GeneratedUID dsAttrTypeStandard:IsHidden\n{}:*:{uid}:{gid}:{comment}:{HOME}:{MAC_SHELL}:{}:1\n",
                layout.account, account.marker.to_ascii_uppercase(),
            )
}

pub(crate) fn remove(host: &impl Host, layout: Layout, account: &Account) -> Result<()> {
    if !owned(host, layout, account)? {
        return Ok(());
    }
    match layout.platform {
        Platform::Linux => {
            command(host, "/usr/sbin/userdel", &[layout.account])?;
        }
        Platform::MacOs => {
            let path = format!("/Users/{}", layout.account);
            command(host, DSCL, &[LOCAL, "-delete", &path])?;
        }
    }
    if owned(host, layout, account)? {
        return Err(Error::Invalid("service account was not removed"));
    }
    Ok(())
}

pub(crate) fn refuse_existing(host: &impl Host, layout: Layout) -> Result<()> {
    if name_exists(host, layout)? {
        return Err(foreign(layout));
    }
    Ok(())
}
