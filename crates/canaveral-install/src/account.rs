use crate::{
    host::{command, output_text},
    Error, Host, Layout, Platform, Result,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const GETENT: &str = "/usr/bin/getent";
const DSCL: &str = "/usr/bin/dscl";
const LOCAL: &str = "/Local/Default";
const DSIMPORT: &str = "/usr/bin/dsimport";
const ID: &str = "/usr/bin/id";
const HOME: &str = "/nonexistent";
const LINUX_SHELL: &str = "/usr/sbin/nologin";
const MAC_SHELL: &str = "/usr/bin/false";
pub(crate) const MAC_ATTRIBUTES: &[&str] = &[
    "RecordName",
    "GeneratedUID",
    "UniqueID",
    "PrimaryGroupID",
    "RealName",
    "NFSHomeDirectory",
    "UserShell",
    "Password",
    "IsHidden",
    "AuthenticationAuthority",
    "GroupMembership",
    "GroupMembers",
    "NestedGroups",
];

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

    pub(crate) fn group(&self) -> String {
        // Linux group records have no comment or UUID attribute. Encode the
        // transaction's marker in the name, within the OS name length limit.
        format!(
            "cnv-{}",
            self.marker
                .replace('-', "")
                .chars()
                .take(26)
                .collect::<String>()
        )
    }

    pub(crate) fn group_marker(&self) -> String {
        let marker = uuid::Uuid::parse_str(&self.marker).expect("validated account marker");
        uuid::Uuid::from_u128(marker.as_u128() ^ (1 << 127))
            .to_string()
            .to_ascii_uppercase()
    }
}

fn foreign(layout: Layout) -> Error {
    Error::Foreign(format!("service account or group for {}", layout.account))
}

fn getent(host: &impl Host, db: &str, key: &str) -> Result<Option<String>> {
    let output = host.run(GETENT, &[db, key])?;
    match output.status {
        Some(0) => Ok(Some(output_text(&output)?.trim_end().to_owned())),
        Some(2) => Ok(None),
        _ => Err(Error::Command(format!("{GETENT} {db}"))),
    }
}

fn mac_find(host: &impl Host, db: &str, attribute: &str, value: &str) -> Result<String> {
    let output = command(
        host,
        "/usr/bin/dscacheutil",
        &["-q", db, "-a", attribute, value],
    )?;
    Ok(output_text(&output)?.trim().to_owned())
}

fn name_exists(host: &impl Host, layout: Layout) -> Result<bool> {
    match layout.platform {
        Platform::Linux => Ok(getent(host, "passwd", layout.account)?.is_some()),
        Platform::MacOs => Ok(!mac_find(host, "user", "name", layout.account)?.is_empty()
            || mac_record(host, &format!("/Users/{}", layout.account))?.is_some()),
    }
}

fn id_exists(host: &impl Host, layout: Layout, number: u32, group: bool) -> Result<bool> {
    let key = number.to_string();
    match (layout.platform, group) {
        (Platform::Linux, false) => Ok(getent(host, "passwd", &key)?.is_some()),
        (Platform::Linux, true) => Ok(getent(host, "group", &key)?.is_some()),
        (Platform::MacOs, false) => Ok(!mac_find(host, "user", "uid", &key)?.is_empty()),
        (Platform::MacOs, true) => Ok(!mac_find(host, "group", "gid", &key)?.is_empty()),
    }
}

pub(crate) fn plan(host: &impl Host, layout: Layout) -> Result<Account> {
    refuse_existing(host, layout)?;
    let candidates = match layout.platform {
        Platform::Linux => 600..1000,
        Platform::MacOs => 400..500,
    };
    for number in candidates {
        if !id_exists(host, layout, number, false)? && !id_exists(host, layout, number, true)? {
            let account = Account {
                uid: number,
                gid: number,
                marker: host.new_marker(),
            };
            if group_status(host, layout, &account)?.is_some() {
                return Err(foreign(layout));
            }
            return Ok(account);
        }
    }
    Err(Error::Invalid(
        "no unused UID and GID pair in the system account range",
    ))
}

/// Directory Services plists contain arrays, even for single-valued attributes.
struct Record(BTreeMap<String, serde_json::Value>);

impl Record {
    fn values(&self, attr: &str) -> Option<&[serde_json::Value]> {
        self.0
            .get(&format!("dsAttrTypeStandard:{attr}"))
            .or_else(|| self.0.get(&format!("dsAttrTypeNative:{attr}")))
            .or_else(|| self.0.get(attr))
            .and_then(serde_json::Value::as_array)
            .map(Vec::as_slice)
    }

    fn exact(&self, attr: &str, expected: &str) -> bool {
        matches!(self.values(attr), Some([value]) if value.as_str() == Some(expected))
    }

    fn empty(&self, attr: &str) -> bool {
        let present = self
            .0
            .keys()
            .any(|key| key.rsplit(':').next() == Some(attr));
        !present || self.values(attr).is_some_and(<[_]>::is_empty)
    }
}

fn mac_record(host: &impl Host, path: &str) -> Result<Option<Record>> {
    let output = host.run(DSCL, &["-plist", LOCAL, "-read", path])?;
    if !output.success() {
        let missing = [&output.stdout, &output.stderr].into_iter().any(|bytes| {
            let message = String::from_utf8_lossy(bytes);
            message.contains("eDSRecordNotFound") || message.contains("-14136")
        });
        if missing {
            return Ok(None);
        }
        return Err(Error::Command(format!("{DSCL} -read")));
    }
    let bytes = host.plist_json(&output.stdout, MAC_ATTRIBUTES)?;
    serde_json::from_slice(&bytes)
        .map(Record)
        .map(Some)
        .map_err(|_| Error::Invalid("unexpected Directory Services plist"))
}

fn identity_matches(record: &Record, name: &str, marker: &str) -> bool {
    record.exact("RecordName", name)
        && matches!(record.values("GeneratedUID"), Some([value]) if value.as_str()
            .is_some_and(|guid| guid.eq_ignore_ascii_case(marker)))
}

// Some(true) is verified, Some(false) is an owned but incomplete macOS
// record. Only fresh journal recovery can recreate an incomplete account.
fn group_status(host: &impl Host, layout: Layout, expected: &Account) -> Result<Option<bool>> {
    let name = expected.group();
    let gid = expected.gid.to_string();
    match layout.platform {
        Platform::Linux => {
            if let Some(record) = getent(host, "group", &name)? {
                if record != format!("{name}:x:{gid}:")
                    || getent(host, "group", &gid)?.as_deref() != Some(&record)
                {
                    return Err(foreign(layout));
                }
                Ok(Some(true))
            } else if id_exists(host, layout, expected.gid, true)? {
                Err(foreign(layout))
            } else {
                Ok(None)
            }
        }
        Platform::MacOs => {
            if let Some(record) = mac_record(host, &format!("/Groups/{name}"))? {
                if !identity_matches(&record, &name, &expected.group_marker()) {
                    return Err(foreign(layout));
                }
                Ok(Some(
                    record.exact("PrimaryGroupID", &gid)
                        && record.empty("GroupMembership")
                        && record.empty("GroupMembers")
                        && record.empty("NestedGroups"),
                ))
            } else if id_exists(host, layout, expected.gid, true)?
                || !mac_find(host, "group", "name", &name)?.is_empty()
            {
                Err(foreign(layout))
            } else {
                Ok(None)
            }
        }
    }
}

fn user_status(host: &impl Host, layout: Layout, expected: &Account) -> Result<Option<bool>> {
    let uid = expected.uid.to_string();
    let gid = expected.gid.to_string();
    match layout.platform {
        Platform::Linux => {
            let Some(actual) = getent(host, "passwd", layout.account)? else {
                return if id_exists(host, layout, expected.uid, false)? {
                    Err(foreign(layout))
                } else {
                    Ok(None)
                };
            };
            let canonical = [
                layout.account,
                "x",
                &uid,
                &gid,
                &expected.comment(),
                HOME,
                LINUX_SHELL,
            ];
            if !actual.split(':').eq(canonical)
                || getent(host, "passwd", &uid)?.as_deref() != Some(&actual)
            {
                return Err(foreign(layout));
            }
            let shadow = getent(host, "shadow", layout.account)?.ok_or_else(|| foreign(layout))?;
            if !matches!(shadow.split(':').nth(1), Some("!" | "!!" | "*")) {
                return Err(foreign(layout));
            }
        }
        Platform::MacOs => {
            let Some(record) = mac_record(host, &format!("/Users/{}", layout.account))? else {
                return if id_exists(host, layout, expected.uid, false)?
                    || !mac_find(host, "user", "name", layout.account)?.is_empty()
                {
                    Err(foreign(layout))
                } else {
                    Ok(None)
                };
            };
            if !identity_matches(&record, layout.account, &expected.marker) {
                return Err(foreign(layout));
            }
            let comment = expected.comment();
            let fields = [
                ("UniqueID", uid.as_str()),
                ("PrimaryGroupID", gid.as_str()),
                ("RealName", comment.as_str()),
                ("NFSHomeDirectory", HOME),
                ("UserShell", MAC_SHELL),
                ("Password", "*"),
                ("IsHidden", "1"),
            ];
            if fields
                .into_iter()
                .any(|(key, value)| !record.exact(key, value))
                || !(record.empty("AuthenticationAuthority")
                    || record.exact("AuthenticationAuthority", ";DisabledUser;"))
            {
                return Ok(Some(false));
            }
            let found = mac_find(host, "user", "uid", &uid)?;
            if found
                .lines()
                .filter_map(|line| line.strip_prefix("name: "))
                .ne([layout.account])
            {
                return Err(foreign(layout));
            }
        }
    }
    let groups = command(host, ID, &["-G", layout.account])?;
    let groups = output_text(&groups)?.split_whitespace();
    let verified = match layout.platform {
        Platform::Linux => groups.eq([gid.as_str()]),
        Platform::MacOs => {
            groups.clone().any(|group| group == gid)
                && !groups.clone().any(|group| matches!(group, "0" | "80"))
        }
    };
    if !verified {
        return Err(foreign(layout));
    }
    Ok(Some(true))
}

pub(crate) fn check(
    host: &impl Host,
    layout: Layout,
    expected: &Account,
    recovering: bool,
) -> Result<()> {
    let user = user_status(host, layout, expected)?;
    let group = group_status(host, layout, expected)?;
    if !recovering
        && (user == Some(false) || group == Some(false) || (user.is_some() && group.is_none()))
    {
        return Err(foreign(layout));
    }
    Ok(())
}

pub(crate) fn create(host: &impl Host, layout: Layout, account: &Account) -> Result<()> {
    let user = user_status(host, layout, account)?;
    let name = account.group();
    let uid = account.uid.to_string();
    let gid = account.gid.to_string();
    let comment = account.comment();
    if user == Some(false) {
        delete_record(host, layout, account, false)?;
    }
    let group = group_status(host, layout, account)?;
    if group == Some(false) {
        delete_record(host, layout, account, true)?;
    }
    if group != Some(true) {
        match layout.platform {
            Platform::Linux => {
                command(
                    host,
                    "/usr/sbin/groupadd",
                    &["--system", "--gid", &gid, &name],
                )?;
            }
            Platform::MacOs => import(host, layout, account, true)?,
        }
    }
    if user != Some(true) {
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
            Platform::MacOs => import(host, layout, account, false)?,
        }
    }
    if user_status(host, layout, account)? != Some(true)
        || group_status(host, layout, account)? != Some(true)
    {
        return Err(Error::Invalid(
            "service account or group creation did not produce the expected record",
        ));
    }
    Ok(())
}

fn import(host: &impl Host, layout: Layout, account: &Account, group: bool) -> Result<()> {
    let file = if group {
        "group.import"
    } else {
        "account.import"
    };
    let path = format!("{}/{file}", layout.assets);
    host.atomic_write(
        &path,
        import_document(layout, account, group).as_bytes(),
        0o600,
    )?;
    // Ignore mode never edits a conflicting name, UID or GID.
    command(host, DSIMPORT, &[&path, LOCAL, "I"])?;
    Ok(())
}

pub(crate) fn import_document(layout: Layout, account: &Account, group: bool) -> String {
    let uid = account.uid;
    let gid = account.gid;
    let comment = account.comment();
    if group {
        return format!(
            "0x0A 0x5C 0x3A 0x2C dsRecTypeStandard:Groups 4 dsAttrTypeStandard:RecordName \
             dsAttrTypeStandard:GeneratedUID dsAttrTypeStandard:PrimaryGroupID dsAttrTypeStandard:Password\n{}:{}:{gid}:*\n",
            account.group(), account.group_marker(),
        );
    }
    format!(
        "0x0A 0x5C 0x3A 0x2C dsRecTypeStandard:Users 9 dsAttrTypeStandard:RecordName \
         dsAttrTypeStandard:GeneratedUID dsAttrTypeStandard:Password dsAttrTypeStandard:UniqueID \
         dsAttrTypeStandard:PrimaryGroupID dsAttrTypeStandard:RealName dsAttrTypeStandard:NFSHomeDirectory \
         dsAttrTypeStandard:UserShell dsAttrTypeNative:IsHidden\n{}:{}:*:{uid}:{gid}:{comment}:{HOME}:{MAC_SHELL}:1\n",
        layout.account, account.marker.to_ascii_uppercase(),
    )
}

fn delete_record(host: &impl Host, layout: Layout, account: &Account, group: bool) -> Result<()> {
    let name = if group {
        account.group()
    } else {
        layout.account.into()
    };
    match (layout.platform, group) {
        (Platform::Linux, false) => {
            command(host, "/usr/sbin/userdel", &[&name])?;
        }
        (Platform::Linux, true) => {
            command(host, "/usr/sbin/groupdel", &[&name])?;
        }
        (Platform::MacOs, _) => {
            let path = format!("/{}/{name}", if group { "Groups" } else { "Users" });
            command(host, DSCL, &[LOCAL, "-delete", &path])?;
        }
    }
    Ok(())
}

pub(crate) fn remove(host: &impl Host, layout: Layout, account: &Account) -> Result<()> {
    let user = user_status(host, layout, account)?;
    let group = group_status(host, layout, account)?;
    if user.is_some() {
        delete_record(host, layout, account, false)?;
    }
    if group.is_some() {
        delete_record(host, layout, account, true)?;
    }
    if user_status(host, layout, account)?.is_some()
        || group_status(host, layout, account)?.is_some()
    {
        return Err(Error::Invalid("service account or group was not removed"));
    }
    Ok(())
}

pub(crate) fn refuse_existing(host: &impl Host, layout: Layout) -> Result<()> {
    if name_exists(host, layout)? {
        return Err(foreign(layout));
    }
    Ok(())
}
