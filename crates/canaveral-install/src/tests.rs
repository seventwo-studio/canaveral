use super::*;
#[cfg(test)]
use crate::host::scratch_path;
use crate::layout::{ENABLED, LABEL, LAUNCH_TARGET, UNIT};
#[cfg(all(unix, test))]
use std::process::Command;
use std::{cell::RefCell, collections::BTreeMap, fs, path::Path};

const MARKER: &str = "1e1394fc-1558-478a-939c-457a9c5e0cb9";
const OLD: &[u8] = b"working daemon image";
#[cfg(test)]
const NEW: &[u8] = b"replacement daemon image";
const FIXTURE_SECRET: &[u8] = b"fixture setup handoff, intentionally fake";
const INSTALLATION: &str = "Helios";

pub struct Fake {
    #[cfg(feature = "testing")]
    daemon: Option<Box<dyn FixtureDaemon>>,
    layout: Layout,
    disk: tempfile::TempDir,
    state: RefCell<FakeState>,
}

#[cfg(feature = "testing")]
pub trait FixtureDaemon {
    fn start(&self, host: &Fake) -> Result<()>;
    fn stop(&self);
    fn status(&self, program: &Path, args: &[&str]) -> Result<Output>;
    fn state_format(&self, program: Option<&Path>) -> Option<StateFormat>;
    fn api_ready(&self, deadline: std::time::Instant) -> bool;
    fn confirm(&self, name: &str) -> Result<bool>;
}

#[derive(Default)]
struct FakeState {
    entries: BTreeMap<String, Entry>,
    links: BTreeMap<String, PathBuf>,
    commands: Vec<Vec<String>>,
    account: bool,
    group: bool,
    incomplete_import: bool,
    /// useradd committed passwd but not shadow.
    shadow_missing: bool,
    /// dsimport created the user or group record without its attributes.
    partial_user: bool,
    partial_group: bool,
    /// Inject an interruption inside the next useradd or dsimport.
    interrupt_useradd: bool,
    /// `Some(true)` interrupts the group import, `Some(false)` the user's.
    interrupt_import: Option<bool>,
    unsupported: bool,
    candidate_format: Option<StateFormat>,
    /// The state format of each binary the fake has offered, by digest.
    formats: BTreeMap<String, StateFormat>,
    /// The started release cannot open state a newer release migrated.
    unopenable: bool,
    foreign_account: bool,
    loaded: bool,
    running: bool,
    foreign_service: bool,
    systemd_drop_ins: String,
    image: Vec<u8>,
    fail_health: Vec<u8>,
    fail_after: Option<usize>,
    mutations: usize,
    consent: bool,
}

impl Fake {
    pub fn new(platform: Platform) -> Self {
        Self {
            layout: platform.layout(),
            disk: tempfile::tempdir().unwrap(),
            state: RefCell::new(FakeState {
                image: OLD.into(),
                candidate_format: Some(format(1)),
                ..FakeState::default()
            }),
            #[cfg(feature = "testing")]
            daemon: None,
        }
    }

    #[cfg(feature = "testing")]
    pub fn with_daemon(mut self, image: Vec<u8>, daemon: impl FixtureDaemon + 'static) -> Self {
        self.state.get_mut().image = image;
        self.daemon = Some(Box::new(daemon));
        self
    }

    pub fn installer(&self) -> Installer<'_, Self> {
        Installer::new(self, self.layout.platform)
    }

    pub fn path(&self, logical: &str) -> PathBuf {
        self.disk.path().join(logical.trim_start_matches('/'))
    }

    fn uid(&self) -> u32 {
        match self.layout.platform {
            Platform::Linux => 600,
            Platform::MacOs => 400,
        }
    }

    fn gid(&self) -> u32 {
        self.uid()
    }

    fn account(&self) -> Account {
        Account {
            uid: self.uid(),
            gid: self.gid(),
            marker: MARKER.into(),
        }
    }

    fn failed(&self) -> Result<()> {
        let mut state = self.state.borrow_mut();
        state.mutations += 1;
        if state.fail_after == Some(state.mutations) {
            state.fail_after = None;
            Err(io::Error::other("simulated interruption after effect").into())
        } else {
            Ok(())
        }
    }

    fn file(&self, path: &str, data: &[u8], mode: u32, uid: u32, gid: u32) {
        let actual = self.path(path);
        fs::create_dir_all(actual.parent().unwrap()).unwrap();
        fs::write(&actual, data).unwrap();
        self.set_fixture_mode(&actual, mode);
        self.state.borrow_mut().entries.insert(
            path.into(),
            Entry {
                kind: Kind::File,
                uid,
                gid,
                mode,
            },
        );
    }

    fn directory(&self, path: &str, mode: u32, uid: u32, gid: u32) {
        let actual = self.path(path);
        fs::create_dir_all(&actual).unwrap();
        self.set_fixture_mode(&actual, mode);
        self.state.borrow_mut().entries.insert(
            path.into(),
            Entry {
                kind: Kind::Directory,
                uid,
                gid,
                mode,
            },
        );
    }

    fn set_fixture_mode(&self, _path: &Path, _mode: u32) {
        #[cfg(all(feature = "testing", unix))]
        if self.daemon.is_some() {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(_path, fs::Permissions::from_mode(_mode)).unwrap();
        }
    }

    #[cfg(test)]
    fn snapshot(&self) -> (BTreeMap<String, Entry>, BTreeMap<String, Vec<u8>>) {
        let entries = self.state.borrow().entries.clone();
        let contents = entries
            .iter()
            .filter(|(_, entry)| entry.kind == Kind::File)
            .map(|(name, _)| (name.clone(), fs::read(self.path(name)).unwrap()))
            .collect();
        (entries, contents)
    }

    /// Offer a new candidate image with its compiled-in state format.
    #[cfg(test)]
    fn offer(&self, image: &[u8], format: Option<StateFormat>) {
        let mut state = self.state.borrow_mut();
        state.image = image.into();
        state.candidate_format = format;
    }

    #[cfg(test)]
    fn stored_schema(&self) -> Option<u32> {
        let path = format!("{}/store/state.sqlite3", self.layout.state);
        self.entry(&path).unwrap()?;
        schema_of(&fs::read(self.path(&path)).unwrap())
    }

    fn start(&self) -> Result<()> {
        let mut state = self.state.borrow_mut();
        assert!(state.account && state.group);
        assert!(!state.shadow_missing && !state.partial_user && !state.partial_group);
        assert!(state.entries.contains_key(self.layout.binary));
        state.loaded = true;
        state.running = true;
        drop(state);
        if self.layout.platform == Platform::Linux {
            self.directory(self.layout.runtime, 0o700, self.uid(), self.gid());
        }
        #[cfg(feature = "testing")]
        if let Some(daemon) = &self.daemon {
            return daemon.start(self);
        }
        let directory = format!("{}/store", self.layout.state);
        let path = format!("{directory}/state.sqlite3");
        let binary = fs::read(self.path(self.layout.binary))?;
        let schema = self
            .state
            .borrow()
            .formats
            .get(&hash(&binary))
            .map_or(1, |format| format.schema);
        if self.entry(&path).unwrap().is_none() {
            self.directory(&directory, 0o700, self.uid(), self.gid());
            self.file(&path, &store(schema), 0o600, self.uid(), self.gid());
            let token = format!("{}/{}", self.layout.state, SETUP_FILE);
            self.file(&token, FIXTURE_SECRET, 0o600, self.uid(), self.gid());
        } else {
            // Like the daemon, migrate older state forward and refuse newer state.
            let stored = schema_of(&fs::read(self.path(&path))?).expect("fixture store");
            if stored < schema {
                self.file(&path, &store(schema), 0o600, self.uid(), self.gid());
            } else if stored > schema {
                self.state.borrow_mut().unopenable = true;
            }
        }
        Ok(())
    }

    fn stop(&self) {
        #[cfg(feature = "testing")]
        if let Some(daemon) = &self.daemon {
            daemon.stop();
        }
        self.state.borrow_mut().running = false;
        self.state.borrow_mut().unopenable = false;
        if self.layout.platform == Platform::MacOs {
            self.state.borrow_mut().loaded = false;
        } else {
            self.state.borrow_mut().entries.remove(self.layout.runtime);
            let _ = fs::remove_dir_all(self.path(self.layout.runtime));
        }
    }
}

fn format(schema: u32) -> StateFormat {
    StateFormat {
        schema,
        raft: canaveral_store::RAFT_FORMAT_VERSION,
        snapshot: canaveral_store::SNAPSHOT_FORMAT.into(),
    }
}

fn store(schema: u32) -> Vec<u8> {
    format!("durable daemon state, schema {schema}").into_bytes()
}

fn schema_of(bytes: &[u8]) -> Option<u32> {
    std::str::from_utf8(bytes)
        .ok()?
        .strip_prefix("durable daemon state, schema ")?
        .parse()
        .ok()
}

fn interrupted(step: &str) -> Error {
    io::Error::other(format!("simulated interruption inside {step}")).into()
}

fn output(status: i32, stdout: impl Into<Vec<u8>>) -> Output {
    Output {
        status: Some(status),
        stdout: stdout.into(),
        stderr: Vec::new(),
    }
}

impl Host for Fake {
    type Lock = ();

    fn preflight(&self, _layout: Layout, _install: bool) -> Result<()> {
        if self.state.borrow().unsupported {
            Err(Error::Unsupported)
        } else {
            Ok(())
        }
    }

    fn lock(&self, path: &str) -> Result<()> {
        assert_eq!(
            path,
            format!(
                "{}/.canaveral-core-installer-lock",
                parent(self.layout.manifest)
            )
        );
        Ok(())
    }

    fn entry(&self, path: &str) -> Result<Option<Entry>> {
        Ok(self.state.borrow().entries.get(path).copied())
    }

    fn read(&self, path: &str, limit: usize) -> Result<Vec<u8>> {
        let bytes = fs::read(self.path(path))?;
        assert!(bytes.len() <= limit);
        Ok(bytes)
    }

    fn link_target(&self, path: &str) -> Result<PathBuf> {
        Ok(self.state.borrow().links[path].clone())
    }

    fn create_link(&self, path: &str, target: &str) -> Result<()> {
        let mut state = self.state.borrow_mut();
        assert!(!state.entries.contains_key(path));
        state.links.insert(path.into(), target.into());
        state.entries.insert(
            path.into(),
            Entry {
                kind: Kind::Symlink,
                uid: 0,
                gid: 0,
                mode: 0o777,
            },
        );
        drop(state);
        self.failed()
    }

    fn atomic_write(&self, path: &str, bytes: &[u8], mode: u32) -> Result<()> {
        self.file(path, bytes, mode, 0, 0);
        self.failed()
    }

    fn create_directory(&self, path: &str) -> Result<()> {
        assert!(self.entry(path)?.is_none());
        self.directory(path, 0o700, 0, 0);
        self.failed()
    }

    fn set_directory(&self, path: &str, mode: u32, owner: (u32, u32)) -> Result<()> {
        assert!(self.entry(path)?.is_some());
        self.directory(path, mode, owner.0, owner.1);
        self.failed()
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        let mut state = self.state.borrow_mut();
        let Some(entry) = state.entries.remove(path) else {
            return Ok(());
        };
        if entry.kind == Kind::Symlink {
            state.links.remove(path);
        } else {
            fs::remove_file(self.path(path))?;
        }
        drop(state);
        self.failed()
    }

    fn remove_directory(&self, path: &str, recursive: bool) -> Result<()> {
        if self.entry(path)?.is_none() {
            return Ok(());
        }
        if recursive {
            fs::remove_dir_all(self.path(path))?;
        } else {
            fs::remove_dir(self.path(path))?;
        }
        let prefix = format!("{path}/");
        let mut state = self.state.borrow_mut();
        state
            .entries
            .retain(|name, _| name != path && !name.starts_with(&prefix));
        state
            .links
            .retain(|name, _| name != path && !name.starts_with(&prefix));
        drop(state);
        self.failed()
    }

    // Each copied entry is a separate effect, so a crash can stop the copy
    // after any of them.
    fn copy_tree(&self, source: &str, destination: &str, service_uid: u32) -> Result<()> {
        assert_eq!(service_uid, self.uid());
        assert!(self.entry(destination)?.is_none());
        let prefix = format!("{source}/");
        let entries: Vec<(String, Entry)> = self
            .state
            .borrow()
            .entries
            .iter()
            .filter(|(name, _)| *name == source || name.starts_with(&prefix))
            .map(|(name, entry)| (name.clone(), *entry))
            .collect();
        assert_eq!(
            entries.first().map(|(_, entry)| entry.kind),
            Some(Kind::Directory)
        );
        for (name, entry) in entries {
            let target = format!("{destination}{}", &name[source.len()..]);
            match entry.kind {
                Kind::Directory => self.directory(&target, entry.mode, entry.uid, entry.gid),
                Kind::File => self.file(
                    &target,
                    &fs::read(self.path(&name))?,
                    entry.mode,
                    entry.uid,
                    entry.gid,
                ),
                Kind::Symlink => {
                    let mut state = self.state.borrow_mut();
                    let link = state.links[&name].clone();
                    state.links.insert(target.clone(), link);
                    state.entries.insert(target, entry);
                }
                Kind::Other => continue,
            }
            self.failed()?;
        }
        Ok(())
    }

    fn children(&self, path: &str) -> Result<Vec<String>> {
        Ok(self
            .state
            .borrow()
            .entries
            .keys()
            .filter(|child| parent(child) == path)
            .map(|child| child.rsplit_once('/').unwrap().1.to_owned())
            .collect())
    }

    // Every subprocess is matched against its complete argument vector.
    // These are the only commands fixtures can observe.
    fn run(&self, program: &str, args: &[&str]) -> Result<Output> {
        let mut state = self.state.borrow_mut();
        state.commands.push(
            std::iter::once(program)
                .chain(args.iter().copied())
                .map(str::to_owned)
                .collect(),
        );
        let present = state.account || state.foreign_account;
        let account = self.layout.account;
        let uid = self.uid().to_string();
        let gid = self.gid().to_string();
        let marker = if state.foreign_account {
            "foreign-account"
        } else {
            MARKER
        };
        let comment = format!("Canaveral Core {marker}");
        let record = format!("/Users/{account}");
        let import = format!("{}/account.import", self.layout.assets);
        let group = self.account().group();
        let group_record = format!("/Groups/{group}");
        let group_import = format!("{}/group.import", self.layout.assets);
        match (program, args) {
            ("/usr/bin/getent", ["passwd", name]) if *name == account || *name == uid => {
                return Ok(if present {
                    output(
                        0,
                        format!(
                            "{account}:x:{uid}:{gid}:{comment}:/nonexistent:/usr/sbin/nologin\n"
                        ),
                    )
                } else {
                    output(2, "")
                });
            }
            ("/usr/bin/getent", ["shadow", name]) if *name == account => {
                return Ok(if present && !state.shadow_missing {
                    output(0, format!("{account}:!:1::::::\n"))
                } else {
                    output(2, "")
                });
            }
            ("/usr/bin/getent", ["group", key]) if *key == group || *key == gid => {
                return Ok(if state.group {
                    output(0, format!("{group}:x:{gid}:\n"))
                } else {
                    output(2, "")
                });
            }
            ("/usr/bin/id", ["-G", name]) if *name == account => {
                return Ok(output(0, format!("{gid}\n")));
            }
            ("/usr/bin/dscacheutil", ["-q", "user", "-a", field, key])
                if (*field == "name" && *key == account) || (*field == "uid" && *key == uid) =>
            {
                return Ok(output(
                    0,
                    if present {
                        include_str!("../fixtures/dscacheutil-user.txt")
                    } else {
                        ""
                    },
                ));
            }
            ("/usr/bin/dscacheutil", ["-q", "group", "-a", field, key])
                if (*field == "name" && *key == group) || (*field == "gid" && *key == gid) =>
            {
                return Ok(output(
                    0,
                    if state.group {
                        format!("name: {group}\npassword: *\ngid: {gid}\n\n")
                    } else {
                        String::new()
                    },
                ));
            }
            ("/usr/bin/dscl", ["-plist", "/Local/Default", "-read", file]) if *file == record => {
                if !present {
                    return Ok(output(185, "DS Error: -14136 (eDSRecordNotFound)"));
                }
                if state.partial_user {
                    return Ok(output(0, partial_record(account)));
                }
                let mut record = serde_json::json!({
                    "dsAttrTypeStandard:GeneratedUID": [marker.to_ascii_uppercase()],
                    "dsAttrTypeNative:IsHidden": ["1"],
                    "dsAttrTypeStandard:NFSHomeDirectory": ["/nonexistent"],
                    "dsAttrTypeStandard:Password": ["*"],
                    "dsAttrTypeStandard:PrimaryGroupID": [gid],
                    "dsAttrTypeStandard:RealName": [comment],
                    "dsAttrTypeStandard:RecordName": [account],
                    "dsAttrTypeStandard:UniqueID": [uid],
                    "dsAttrTypeStandard:UserShell": ["/usr/bin/false"],
                });
                if state.incomplete_import {
                    record
                        .as_object_mut()
                        .unwrap()
                        .remove("dsAttrTypeNative:IsHidden");
                }
                return Ok(output(0, serde_json::to_vec(&record).unwrap()));
            }
            ("/usr/bin/dscl", ["-plist", "/Local/Default", "-read", file])
                if *file == group_record =>
            {
                if !state.group {
                    return Ok(output(185, "DS Error: -14136 (eDSRecordNotFound)"));
                }
                if state.partial_group {
                    return Ok(output(0, partial_record(&group)));
                }
                return Ok(output(
                    0,
                    serde_json::to_vec(&serde_json::json!({
                        "dsAttrTypeStandard:RecordName": [group],
                        "dsAttrTypeStandard:GeneratedUID": [self.account().group_marker()],
                        "dsAttrTypeStandard:PrimaryGroupID": [gid],
                        "dsAttrTypeStandard:GroupMembers": [],
                    }))
                    .unwrap(),
                ));
            }
            ("/usr/sbin/groupadd", ["--system", "--gid", id, name])
                if *id == gid && *name == group =>
            {
                assert!(!state.group);
                state.group = true;
            }
            ("/usr/sbin/groupdel", [name]) if *name == group => {
                assert!(!state.account);
                state.group = false;
            }
            ("/usr/sbin/useradd", _) if state.interrupt_useradd => {
                // useradd commits passwd before shadow.
                assert!(!present);
                state.interrupt_useradd = false;
                state.account = true;
                state.shadow_missing = true;
                return Err(interrupted("useradd"));
            }
            ("/usr/sbin/useradd", options) => {
                assert_eq!(
                    options,
                    [
                        "--system",
                        "--uid",
                        &uid,
                        "--gid",
                        &gid,
                        "--no-user-group",
                        "--no-create-home",
                        "--home-dir",
                        "/nonexistent",
                        "--shell",
                        "/usr/sbin/nologin",
                        "--comment",
                        &comment,
                        "--password",
                        "!",
                        "--no-log-init",
                        account,
                    ]
                );
                assert!(!present);
                state.account = true;
            }
            ("/usr/bin/dsimport", [path, "/Local/Default", "I"])
                if (*path == import || *path == group_import)
                    && state.interrupt_import == Some(*path == group_import) =>
            {
                // The record exists before its attributes, with a generated UID.
                state.interrupt_import = None;
                if *path == import {
                    assert!(!present && state.group);
                    state.account = true;
                    state.partial_user = true;
                } else {
                    assert!(!state.group);
                    state.group = true;
                    state.partial_group = true;
                }
                return Err(interrupted("dsimport"));
            }
            ("/usr/bin/dsimport", [path, "/Local/Default", "I"]) if *path == import => {
                let file = fs::read_to_string(self.path(path)).unwrap();
                assert_eq!(
                    file,
                    account::import_document(self.layout, &self.account(), false)
                );
                assert!(!present && state.group);
                state.account = true;
            }
            ("/usr/bin/dsimport", [path, "/Local/Default", "I"]) if *path == group_import => {
                let file = fs::read_to_string(self.path(path)).unwrap();
                assert_eq!(
                    file,
                    account::import_document(self.layout, &self.account(), true)
                );
                assert!(!state.group);
                state.group = true;
            }
            ("/usr/sbin/userdel", [name]) if *name == account => {
                state.account = false;
                state.shadow_missing = false;
            }
            ("/usr/bin/dscl", ["/Local/Default", "-delete", path]) if *path == record => {
                state.account = false;
                state.incomplete_import = false;
                state.partial_user = false;
            }
            ("/usr/bin/dscl", ["/Local/Default", "-delete", path]) if *path == group_record => {
                assert!(!state.account);
                state.group = false;
                state.partial_group = false;
            }
            (
                "/usr/bin/systemctl",
                ["show", "--all", "--property=LoadState,FragmentPath,DropInPaths,ActiveState,MainPID", UNIT],
            ) => {
                let (status, body) = if state.foreign_service {
                    (0, "LoadState=loaded\nFragmentPath=/run/systemd/system/canaveral-core.service\nDropInPaths=\nActiveState=active\nMainPID=1\n".into())
                } else if state.running {
                    (0, include_str!("../fixtures/systemctl-show.txt").into())
                } else if state.loaded {
                    (0, format!("LoadState=loaded\nFragmentPath={}\nDropInPaths=\nActiveState=inactive\nMainPID=0\n", self.layout.definition))
                } else {
                    (1, "LoadState=not-found\nFragmentPath=\nDropInPaths=\nActiveState=inactive\nMainPID=0\n".into())
                };
                let body: String = body;
                return Ok(output(
                    status,
                    body.replacen(
                        "DropInPaths=",
                        &format!("DropInPaths={}", state.systemd_drop_ins),
                        1,
                    ),
                ));
            }
            ("/usr/bin/systemctl", ["daemon-reload"]) => {
                state.loaded = state.entries.contains_key(self.layout.definition)
            }
            ("/usr/bin/systemctl", ["enable", UNIT]) => {
                assert!(state.loaded);
                drop(state);
                if self.entry(parent(ENABLED))?.is_none() {
                    self.directory(parent(ENABLED), 0o755, 0, 0);
                }
                state = self.state.borrow_mut();
                state
                    .links
                    .insert(ENABLED.into(), self.layout.definition.into());
                state.entries.insert(
                    ENABLED.into(),
                    Entry {
                        kind: Kind::Symlink,
                        uid: 0,
                        gid: 0,
                        mode: 0o777,
                    },
                );
            }
            ("/bin/launchctl", ["print-disabled", "system"]) => {
                return Ok(output(0, "disabled services = {}"))
            }
            ("/bin/launchctl", ["print", LAUNCH_TARGET]) => {
                return Ok(if state.foreign_service {
                    output(
                        0,
                        format!("state = running\npath = /foreign/{LABEL}.plist\npid = 100\n"),
                    )
                } else if state.running {
                    output(0, include_str!("../fixtures/launchctl-print.txt"))
                } else if state.loaded {
                    let pid = if state.running { "pid = 100\n" } else { "" };
                    output(0, format!("path = {}\n{pid}", self.layout.definition))
                } else {
                    output(113, "")
                });
            }
            ("/usr/bin/systemctl", ["start", UNIT])
            | ("/bin/launchctl", ["kickstart", LAUNCH_TARGET]) => {
                drop(state);
                self.start()?;
                self.failed()?;
                return Ok(output(0, ""));
            }
            ("/bin/launchctl", ["bootstrap", "system", definition])
                if *definition == self.layout.definition =>
            {
                drop(state);
                self.start()?;
                self.failed()?;
                return Ok(output(0, ""));
            }
            ("/usr/bin/systemctl", ["stop", UNIT])
            | ("/bin/launchctl", ["bootout", LAUNCH_TARGET]) => {
                assert!(!state.foreign_service);
                drop(state);
                self.stop();
                self.failed()?;
                return Ok(output(0, ""));
            }
            _ => panic!("unexpected OS command {program} {args:?}"),
        }
        drop(state);
        self.failed()?;
        Ok(output(0, ""))
    }

    fn run_as(
        &self,
        program: &str,
        args: &[&str],
        owner: (u32, u32),
        timeout: std::time::Duration,
    ) -> Result<Output> {
        assert_eq!(program, self.layout.binary);
        assert_eq!(owner, (self.uid(), self.gid()));
        assert!(timeout <= service::STATUS_TIMEOUT);
        assert_eq!(
            args,
            [
                "status",
                "--local",
                "--system",
                "--state-dir",
                self.layout.state,
                "--runtime-dir",
                self.layout.runtime,
                "--output",
                "json",
            ]
        );
        let state = self.state.borrow();
        assert!(state.account && state.group);
        #[cfg(feature = "testing")]
        if let Some(daemon) = &self.daemon {
            return daemon.status(&self.path(program), args);
        }
        Ok(output(0, serde_json::to_vec(&serde_json::json!({
            "daemonRunning": state.running, "raftRunning": state.running, "installationName": INSTALLATION
        })).unwrap()))
    }

    fn plist_json(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        Ok(bytes.into())
    }

    fn state_format(&self, installed: Option<(&str, (u32, u32))>) -> Option<StateFormat> {
        #[cfg(feature = "testing")]
        if let Some(daemon) = &self.daemon {
            return daemon.state_format(installed.map(|(path, _)| self.path(path)).as_deref());
        }
        if let Some((binary, owner)) = installed {
            assert_eq!(binary, self.layout.binary);
            assert_eq!(owner, self.account().owner());
            return Some(format(1));
        }
        let mut state = self.state.borrow_mut();
        let candidate = state.candidate_format.clone();
        let digest = hash(&state.image);
        if let Some(format) = &candidate {
            state.formats.insert(digest, format.clone());
        }
        candidate
    }

    fn source_image(&self) -> Result<Vec<u8>> {
        Ok(self.state.borrow().image.clone())
    }

    fn new_marker(&self) -> String {
        MARKER.into()
    }

    fn api_ready(&self, _deadline: std::time::Instant) -> bool {
        #[cfg(feature = "testing")]
        if let Some(daemon) = &self.daemon {
            return daemon.api_ready(_deadline);
        }
        let state = self.state.borrow();
        !state.unopenable
            && fs::read(self.path(self.layout.binary)).is_ok_and(|bytes| bytes != state.fail_health)
    }

    fn pause(&self) {
        #[cfg(feature = "testing")]
        if self.daemon.is_some() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn confirm(&self, name: &str) -> Result<bool> {
        #[cfg(feature = "testing")]
        if let Some(daemon) = &self.daemon {
            return daemon.confirm(name);
        }
        assert_eq!(name, INSTALLATION);
        Ok(self.state.borrow().consent)
    }

    fn setup_file(&self, layout: Layout, owner: (u32, u32)) -> Result<bool> {
        let path = format!("{}/{SETUP_FILE}", layout.state);
        #[cfg(all(feature = "testing", unix))]
        if self.daemon.is_some() {
            use std::os::unix::fs::MetadataExt;
            return match fs::symlink_metadata(self.path(&path)) {
                Ok(metadata) => Ok(metadata.is_file()
                    && metadata.mode() & 0o777 == 0o600
                    && metadata.uid() == rustix::process::geteuid().as_raw()
                    && metadata.nlink() == 1),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error.into()),
            };
        }
        Ok(self.entry(&path)?
            == Some(Entry {
                kind: Kind::File,
                uid: owner.0,
                gid: owner.1,
                mode: 0o600,
            }))
    }
}

fn partial_record(name: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "dsAttrTypeStandard:RecordName": [name],
        "dsAttrTypeStandard:GeneratedUID": ["6F1F7AE2-0E5B-4C38-9C55-7C1C5B6D2A11"],
        "dsAttrTypeNative:recordtype": ["dsRecTypeStandard:Users"],
    }))
    .unwrap()
}

#[cfg(test)]
const PLATFORMS: [Platform; 2] = [Platform::Linux, Platform::MacOs];

/// Installs 1.0.0 with a service definition that differs from the current
/// template, so each definition identifies exactly one release.
#[cfg(test)]
fn install_previous_release(platform: Platform) -> Fake {
    let host = Fake::new(platform);
    {
        let installer = host.installer();
        installer.install("1.0.0").unwrap();
        let mut previous = installer.load().unwrap().unwrap();
        let release = previous.release.as_mut().unwrap();
        let old_digest = release.definition_sha256.clone();
        let old_path = installer.asset(&old_digest);
        let mut definition = host.read(host.layout.definition, DOCUMENT_LIMIT).unwrap();
        definition.extend_from_slice(match platform {
            Platform::Linux => b"# previous service definition\n",
            Platform::MacOs => b"<!-- previous service definition -->\n",
        });
        let digest = hash(&definition);
        release.definition_sha256 = digest.clone();
        previous.blobs.retain(|entry| entry != &old_digest);
        previous.blobs.push(digest.clone());
        host.remove_file(&old_path).unwrap();
        host.file(&installer.asset(&digest), &definition, 0o600, 0, 0);
        host.file(host.layout.definition, &definition, 0o644, 0, 0);
        installer.save(&previous).unwrap();
    }
    host
}

/// The executable and definition digests boot would start, if any.
#[cfg(test)]
fn boot_release(host: &Fake) -> Option<(String, String)> {
    let layout = host.layout;
    host.entry(layout.definition).unwrap()?;
    let binary = match host.entry(layout.binary).unwrap() {
        Some(_) => hash(&host.read(layout.binary, MAX_BINARY).unwrap()),
        None => "missing executable".into(),
    };
    let definition = hash(&host.read(layout.definition, DOCUMENT_LIMIT).unwrap());
    Some((binary, definition))
}

#[cfg(test)]
fn new_release(host: &Fake) -> (String, String) {
    (hash(NEW), hash(host.layout.definition().as_bytes()))
}

/// Invariant II: boot starts nothing, or one listed release whose state
/// format can open the state on disk.
#[cfg(test)]
fn assert_boot_consistent(host: &Fake, releases: &[(String, String)], context: &str) {
    let Some(release) = boot_release(host) else {
        return;
    };
    assert!(
        releases.contains(&release),
        "{context}: boot would pair a service definition with another release's executable"
    );
    let format = host.state.borrow().formats.get(&release.0).cloned();
    if let (Some(format), Some(stored)) = (format, host.stored_schema()) {
        assert!(
            stored <= format.schema,
            "{context}: boot would start a release that cannot open its state"
        );
    }
}

#[test]
fn fresh_install() {
    for platform in PLATFORMS {
        let host = Fake::new(platform);
        let l = host.layout;
        let report = host.installer().install("1.0.0").unwrap();
        assert_eq!(report.change, InstallChange::Installed);
        assert_eq!(
            report.setup_credential_file,
            Some(Path::new(l.state).join(SETUP_FILE))
        );
        let unit = match platform {
            Platform::Linux => include_str!("../fixtures/canaveral-core.service"),
            Platform::MacOs => include_str!("../fixtures/com.canaveral.core.plist"),
        };
        // Git may check out the fixture with CRLF on Windows. The installer
        // must always write canonical LF bytes.
        let unit = unit.replace("\r\n", "\n");
        let unit = unit.as_bytes();
        let mut expected = BTreeMap::new();
        for (path, data, mode, uid, gid) in [
            (l.binary, OLD, 0o755, 0, 0),
            (l.definition, unit, 0o644, 0, 0),
            (l.config, CONFIG, 0o644, 0, 0),
        ] {
            expected.insert(
                path.to_owned(),
                Entry {
                    kind: Kind::File,
                    mode,
                    uid,
                    gid,
                },
            );
            assert_eq!(host.read(path, MAX_BINARY).unwrap(), data);
        }
        for (path, mode, uid, gid) in [
            (parent(l.binary), 0o755, 0, 0),
            (parent(l.config), 0o755, 0, 0),
            (l.assets, 0o700, 0, 0),
            (l.state, 0o700, host.uid(), host.gid()),
            (l.runtime, 0o700, host.uid(), host.gid()),
        ] {
            expected.insert(
                path.into(),
                Entry {
                    kind: Kind::Directory,
                    mode,
                    uid,
                    gid,
                },
            );
        }
        for path in [
            l.manifest.to_owned(),
            format!("{}/{}", l.assets, hash(OLD)),
            format!("{}/{}", l.assets, hash(unit)),
        ] {
            expected.insert(
                path,
                Entry {
                    kind: Kind::File,
                    mode: 0o600,
                    uid: 0,
                    gid: 0,
                },
            );
        }
        expected.insert(
            format!("{}/store", l.state),
            Entry {
                kind: Kind::Directory,
                mode: 0o700,
                uid: host.uid(),
                gid: host.gid(),
            },
        );
        for filename in ["store/state.sqlite3", SETUP_FILE] {
            expected.insert(
                format!("{}/{filename}", l.state),
                Entry {
                    kind: Kind::File,
                    mode: 0o600,
                    uid: host.uid(),
                    gid: host.gid(),
                },
            );
        }
        if platform == Platform::Linux {
            expected.insert(
                parent(ENABLED).into(),
                Entry {
                    kind: Kind::Directory,
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                },
            );
            expected.insert(
                ENABLED.into(),
                Entry {
                    kind: Kind::Symlink,
                    mode: 0o777,
                    uid: 0,
                    gid: 0,
                },
            );
        }
        if let Some(logs) = l.logs {
            expected.insert(
                logs.into(),
                Entry {
                    kind: Kind::Directory,
                    mode: 0o700,
                    uid: host.uid(),
                    gid: host.gid(),
                },
            );
        }
        expected.insert(
            host.installer().owner_path(),
            Entry {
                kind: Kind::Symlink,
                uid: 0,
                gid: 0,
                mode: 0o777,
            },
        );
        assert_eq!(host.state.borrow().entries, expected);
        assert!(host.state.borrow().running);
    }
}

#[test]
fn install_twice_is_noop() {
    for platform in PLATFORMS {
        let host = Fake::new(platform);
        let installer = host.installer();
        installer.install("1.0.0").unwrap();
        let mutations = host.state.borrow().mutations;
        let snapshot = host.snapshot();
        assert_eq!(
            installer.install("1.0.0").unwrap().change,
            InstallChange::Verified
        );
        assert_eq!(host.state.borrow().mutations, mutations);
        assert!(host.snapshot() == snapshot);
    }
}

#[test]
fn interrupted_install_retry() {
    for platform in PLATFORMS {
        let expected = Fake::new(platform);
        expected.installer().install("1.0.0").unwrap();
        let steps = expected.state.borrow().mutations;
        let snapshot = expected.snapshot();
        let releases = [boot_release(&expected).unwrap()];
        for step in 1..=steps {
            let host = Fake::new(platform);
            host.state.borrow_mut().fail_after = Some(step);
            assert!(
                host.installer().install("1.0.0").is_err(),
                "{platform:?} step {step}"
            );
            assert_boot_consistent(&host, &releases, &format!("{platform:?} step {step}"));
            host.installer()
                .install("1.0.0")
                .unwrap_or_else(|error| panic!("{platform:?} step {step}: {error}"));
            assert!(host.state.borrow().running);
            assert!(
                host.snapshot() == snapshot,
                "{platform:?} step {step} did not converge"
            );
        }
    }
}

#[test]
fn upgrade_rolls_back_on_failed_health_check() {
    for platform in PLATFORMS {
        // An earlier installer's service template differs from this one.
        let host = install_previous_release(platform);
        let installer = host.installer();
        let snapshot = host.snapshot();
        host.state.borrow_mut().image = NEW.into();
        host.state.borrow_mut().fail_health = NEW.into();
        assert!(matches!(installer.install("1.1.0"), Err(Error::RolledBack)));
        assert_eq!(host.snapshot(), snapshot);
        assert!(host.state.borrow().running);
    }
}

#[test]
fn foreign_service_refusal() {
    for platform in PLATFORMS {
        let host = Fake::new(platform);
        host.state.borrow_mut().foreign_service = true;
        assert!(matches!(
            host.installer().install("1.0.0"),
            Err(Error::Foreign(_))
        ));
        assert!(matches!(
            host.installer().uninstall(Removal::KeepState),
            Err(Error::Foreign(_))
        ));
        assert_eq!(host.state.borrow().mutations, 0);
    }
}

#[test]
fn foreign_file_refusal() {
    for platform in PLATFORMS {
        let host = Fake::new(platform);
        let legacy = match platform {
            Platform::Linux => "/etc/systemd/system/canaverald.service",
            Platform::MacOs => "/Library/LaunchDaemons/com.canaveral.canaverald.plist",
        };
        host.file(legacy, b"release 0.9", 0o644, 0, 0);
        host.file(host.layout.definition, b"operator service", 0o644, 0, 0);
        assert!(matches!(
            host.installer().install("1.0.0"),
            Err(Error::Foreign(_))
        ));
        assert_eq!(host.state.borrow().mutations, 0);
        host.remove_file(host.layout.definition).unwrap();
        host.installer().install("1.0.0").unwrap();
        host.file(host.layout.binary, b"tampered binary", 0o755, 0, 0);
        assert!(matches!(
            host.installer().uninstall(Removal::DeleteAllState),
            Err(Error::Foreign(_))
        ));
        assert_eq!(host.read(legacy, MAX_BINARY).unwrap(), b"release 0.9");
    }
}

#[test]
fn uninstall_keeps_state() {
    for platform in PLATFORMS {
        let host = Fake::new(platform);
        let l = host.layout;
        let installer = host.installer();
        installer.install("1.0.0").unwrap();
        installer.uninstall(Removal::KeepState).unwrap();
        assert!(host.entry(l.binary).unwrap().is_none());
        assert!(host.entry(l.definition).unwrap().is_none());
        assert!(host.entry(l.assets).unwrap().is_none());
        assert!(host.entry(l.config).unwrap().is_some());
        assert!(host.entry(l.state).unwrap().is_some());
        assert!(!host.state.borrow().running);
        assert!(host.state.borrow().account);
        assert_eq!(
            installer.install("1.0.0").unwrap().change,
            InstallChange::Installed
        );
    }
}

#[test]
fn purge_requires_confirmation() {
    for platform in PLATFORMS {
        for removal in [Removal::ConfirmName, Removal::DeleteAllState] {
            let host = Fake::new(platform);
            let installer = host.installer();
            installer.install("1.0.0").unwrap();
            let snapshot = host.snapshot();
            assert!(matches!(
                installer.uninstall(Removal::ConfirmName),
                Err(Error::ConfirmationRequired)
            ));
            assert_eq!(host.snapshot(), snapshot);
            host.state.borrow_mut().consent = true;
            installer.uninstall(removal).unwrap();
            assert!(host.snapshot().0.is_empty());
            assert!(!host.state.borrow().account);
        }
    }
}

#[test]
fn setup_credential_not_logged() {
    for platform in PLATFORMS {
        let host = Fake::new(platform);
        let report = host.installer().install("1.0.0").unwrap();
        let path = report.setup_credential_file.as_ref().unwrap();
        let secret = String::from_utf8_lossy(FIXTURE_SECRET);
        assert_eq!(
            fs::read(host.path(path.to_str().unwrap())).unwrap(),
            FIXTURE_SECRET
        );
        let commands = format!("{:?}", host.state.borrow().commands);
        let report = format!("{report:?}");
        let journal = fs::read_to_string(host.path(host.layout.manifest)).unwrap();
        for text in [commands, report, journal] {
            assert!(!text.contains(secret.as_ref()));
        }
    }
}

#[test]
#[cfg(unix)]
fn service_definitions_lint_when_available() {
    let dir = tempfile::tempdir().unwrap();
    let plist = dir.path().join("com.canaveral.core.plist");
    fs::write(
        &plist,
        include_bytes!("../fixtures/com.canaveral.core.plist"),
    )
    .unwrap();
    if cfg!(target_os = "macos") {
        let result = Command::new("plutil")
            .arg("-lint")
            .arg(&plist)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        return;
    }
    if !cfg!(target_os = "linux") {
        return;
    }
    let result = match Command::new("systemd-analyze").arg("--version").output() {
        Ok(result) => result,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound && std::env::var_os("CI").is_none() =>
        {
            return
        }
        Err(error) => panic!("systemd-analyze: {error}"),
    };
    assert!(result.status.success());

    // Verify against a private root with a placeholder at the exact ExecStart
    // path. The validator parses definitions and never starts a service.
    let layout = Platform::Linux.layout();
    let unit_dir = dir.path().join("etc/systemd/system");
    fs::create_dir_all(&unit_dir).unwrap();
    let unit = unit_dir.join(UNIT);
    fs::write(&unit, include_bytes!("../fixtures/canaveral-core.service")).unwrap();
    for target in ["sysinit", "basic", "shutdown", "network", "multi-user"] {
        fs::write(
            unit_dir.join(format!("{target}.target")),
            "[Unit]\nDescription=Test target\nDefaultDependencies=no\n",
        )
        .unwrap();
    }
    fs::write(
        unit_dir.join("system.slice"),
        "[Unit]\nDescription=Test slice\n",
    )
    .unwrap();
    fs::write(
        unit_dir.join("systemd-journald.socket"),
        "[Socket]\nListenStream=/run/systemd/journal/stdout\n",
    )
    .unwrap();
    let executable = dir.path().join(layout.binary.trim_start_matches('/'));
    fs::create_dir_all(executable.parent().unwrap()).unwrap();
    fs::write(&executable, b"fixture").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(executable, fs::Permissions::from_mode(0o755)).unwrap();
    let mut validator = Command::new("systemd-analyze");
    validator
        .env_remove("SYSTEMD_UNIT_PATH")
        .arg(format!("--root={}", dir.path().display()));
    let version = String::from_utf8_lossy(&result.stdout)
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse::<u32>().ok());
    if version.is_some_and(|v| v >= 250) {
        validator.arg("--recursive-errors=no");
    }
    let output = validator.arg("verify").arg(&unit).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn interrupted_upgrade_and_purge_retry() {
    #[derive(Clone, Copy, Debug)]
    enum Run {
        Upgrade,
        Uninstall,
        Purge,
    }
    for platform in PLATFORMS {
        for mode in [Run::Upgrade, Run::Uninstall, Run::Purge] {
            let run = |host: &Fake| -> Result<()> {
                match mode {
                    Run::Upgrade => {
                        host.state.borrow_mut().image = NEW.into();
                        host.installer().install("1.1.0").map(|_| ())
                    }
                    Run::Uninstall => host.installer().uninstall(Removal::KeepState),
                    Run::Purge => host.installer().uninstall(Removal::DeleteAllState),
                }
            };
            let expected = install_previous_release(platform);
            let releases = [boot_release(&expected).unwrap(), new_release(&expected)];
            let start = expected.state.borrow().mutations;
            run(&expected).unwrap();
            let steps = expected.state.borrow().mutations - start;
            let snapshot = expected.snapshot();
            for step in 1..=steps {
                let context = format!("{platform:?} {mode:?} step {step}");
                let host = install_previous_release(platform);
                let next = host.state.borrow().mutations + step;
                host.state.borrow_mut().fail_after = Some(next);
                assert!(run(&host).is_err(), "{context}");
                assert_boot_consistent(&host, &releases, &context);
                run(&host).unwrap_or_else(|error| panic!("{context}: {error}"));
                assert!(host.snapshot() == snapshot, "{context} did not converge");
            }
        }
    }
}

#[test]
fn repairs_missing_files_and_stopped_service() {
    for platform in PLATFORMS {
        let host = Fake::new(platform);
        let installer = host.installer();
        installer.install("1.0.0").unwrap();
        host.state.borrow_mut().running = false;
        assert_eq!(
            installer.install("1.0.0").unwrap().change,
            InstallChange::Repaired
        );
        host.remove_file(host.layout.binary).unwrap();
        assert_eq!(
            installer.install("1.0.0").unwrap().change,
            InstallChange::Repaired
        );
        assert!(host.state.borrow().running);
        assert_eq!(host.read(host.layout.binary, MAX_BINARY).unwrap(), OLD);
    }
}

#[test]
fn foreign_account_and_systemd_drop_in_refusal() {
    for platform in PLATFORMS {
        let host = Fake::new(platform);
        host.state.borrow_mut().foreign_account = true;
        assert!(matches!(
            host.installer().install("1.0.0"),
            Err(Error::Foreign(_))
        ));
        assert_eq!(host.state.borrow().mutations, 0);
    }
    let host = Fake::new(Platform::Linux);
    host.directory("/etc/systemd/system/canaveral-core.service.d", 0o755, 0, 0);
    assert!(matches!(
        host.installer().install("1.0.0"),
        Err(Error::Foreign(_))
    ));
    assert_eq!(host.state.borrow().mutations, 0);
}

#[test]
fn systemd_allows_global_drop_ins_and_refuses_unit_and_alias_drop_ins() {
    let host = Fake::new(Platform::Linux);
    let global = "/usr/lib/systemd/system/service.d/10-timeout-abort.conf";
    host.state.borrow_mut().systemd_drop_ins = global.into();
    assert_eq!(
        host.installer().install("1.0.0").unwrap().change,
        InstallChange::Installed
    );
    let mutations = host.state.borrow().mutations;
    for directory in [
        "canaveral-core.service.d",
        "canaveral-.service.d",
        "x.service.d",
    ] {
        host.state.borrow_mut().systemd_drop_ins =
            format!("{global} /usr/lib/systemd/system/{directory}/20-override.conf");
        assert!(
            matches!(host.installer().install("1.0.0"), Err(Error::Foreign(_))),
            "{directory}"
        );
        assert_eq!(host.state.borrow().mutations, mutations);
    }
}

#[test]
fn incomplete_atomic_write_is_recovered_only_in_owned_namespace() {
    for platform in PLATFORMS {
        let host = Fake::new(platform);
        let scratch = scratch_path(parent(host.layout.manifest));
        host.file(&scratch, b"foreign", 0o600, 0, 0);
        let installer = host.installer();
        assert!(matches!(installer.install("1.0.0"), Err(Error::Foreign(_))));
        assert_eq!(host.read(&scratch, MAX_BINARY).unwrap(), b"foreign");
        host.remove_file(&scratch).unwrap();
        host.state.borrow_mut().fail_after = Some(2);
        // Power loss after publication of the owner marker, during the first journal write.
        assert!(installer.install("1.0.0").is_err());
        host.file(&scratch, b"incomplete journal", 0o600, 0, 0);
        installer.install("1.0.0").unwrap();
        assert!(host.entry(&scratch).unwrap().is_none());
    }
}

#[test]
fn failed_first_activation_can_be_replaced() {
    for platform in PLATFORMS {
        let host = Fake::new(platform);
        host.state.borrow_mut().fail_health = OLD.into();
        let installer = host.installer();
        assert!(matches!(installer.install("1.0.0"), Err(Error::Unhealthy)));
        assert!(host.entry(host.layout.definition).unwrap().is_none());
        assert!(host.entry(host.layout.state).unwrap().is_some());
        host.state.borrow_mut().image = NEW.into();
        installer.install("1.1.0").unwrap();
        assert!(host.state.borrow().running);
    }
}

#[test]
fn incomplete_macos_identity_can_be_repaired_or_purged() {
    for purge in [false, true] {
        let host = Fake::new(Platform::MacOs);
        let installer = host.installer();
        host.state.borrow_mut().incomplete_import = true;
        assert!(matches!(installer.install("1.0.0"), Err(Error::Invalid(_))));
        assert!(host.state.borrow().account);
        assert!(host.state.borrow().group);
        assert!(!host.state.borrow().running);
        if purge {
            installer.uninstall(Removal::DeleteAllState).unwrap();
            assert!(!host.state.borrow().account);
            assert!(!host.state.borrow().group);
        } else {
            installer.install("1.0.0").unwrap();
            assert!(host.state.borrow().running);
            assert!(!host.state.borrow().incomplete_import);
        }
    }
}

#[test]
fn state_format_gate_refuses_before_stopping_and_allows_explicit_override() {
    let changes = [
        None,
        Some(format(2)),
        Some(StateFormat {
            raft: 6,
            ..format(1)
        }),
        Some(StateFormat {
            snapshot: "CNVSNP04".into(),
            ..format(1)
        }),
    ];
    for platform in PLATFORMS {
        for candidate in changes.clone() {
            let host = Fake::new(platform);
            let installer = host.installer();
            installer.install("1.0.0").unwrap();
            let snapshot = host.snapshot();
            let mutations = host.state.borrow().mutations;
            host.offer(NEW, candidate.clone());
            assert!(
                matches!(installer.install("1.1.0"), Err(Error::StateFormatChange)),
                "{candidate:?}"
            );
            assert!(host.snapshot() == snapshot);
            assert_eq!(host.state.borrow().mutations, mutations);
            assert!(host.state.borrow().running);
            assert_eq!(
                installer
                    .install_with_options(
                        "1.1.0",
                        InstallOptions {
                            allow_state_format_change: true,
                        }
                    )
                    .unwrap()
                    .change,
                InstallChange::Upgraded
            );
            // A successful upgrade discards its state backup.
            assert!(host.entry(&installer.backup_root()).unwrap().is_none());
        }
    }
}

#[test]
fn rejects_invalid_release_downgrade_and_version_conflict_without_mutation() {
    for platform in PLATFORMS {
        let host = Fake::new(platform);
        let installer = host.installer();
        assert!(matches!(
            installer.install("invalid"),
            Err(Error::Invalid(_))
        ));
        assert_eq!(host.state.borrow().mutations, 0);
        installer.install("1.0.0").unwrap();
        let snapshot = host.snapshot();
        let mutations = host.state.borrow().mutations;
        host.state.borrow_mut().image = NEW.into();
        assert!(matches!(installer.install("0.9.0"), Err(Error::Downgrade)));
        assert!(matches!(
            installer.install("1.0.0"),
            Err(Error::VersionConflict)
        ));
        assert!(host.snapshot() == snapshot);
        assert_eq!(host.state.borrow().mutations, mutations);
        assert!(host.state.borrow().running);
    }
}

#[test]
fn interrupted_rollback_retries_to_the_previous_release() {
    for platform in PLATFORMS {
        let setup = || {
            let host = install_previous_release(platform);
            host.state.borrow_mut().image = NEW.into();
            host.state.borrow_mut().fail_health = NEW.into();
            host
        };
        let baseline = setup();
        let old = baseline.snapshot();
        let releases = [boot_release(&baseline).unwrap(), new_release(&baseline)];
        let start = baseline.state.borrow().mutations;
        assert!(matches!(
            baseline.installer().install("1.1.0"),
            Err(Error::RolledBack)
        ));
        let steps = baseline.state.borrow().mutations - start;
        for step in 1..=steps {
            let context = format!("{platform:?}, effect {step}");
            let host = setup();
            host.state.borrow_mut().fail_after = Some(start + step);
            assert!(
                matches!(host.installer().install("1.1.0"), Err(Error::Io(_))),
                "{context}"
            );
            assert_boot_consistent(&host, &releases, &context);
            assert!(
                matches!(host.installer().install("1.1.0"), Err(Error::RolledBack)),
                "{context}"
            );
            assert!(
                host.snapshot() == old && host.state.borrow().running,
                "{context}"
            );
        }
    }
}

#[test]
fn interrupted_migrating_upgrade_converges_and_rolls_back_with_its_state() {
    let allow = InstallOptions {
        allow_state_format_change: true,
    };
    for platform in PLATFORMS {
        for healthy in [true, false] {
            let setup = || {
                let host = install_previous_release(platform);
                host.offer(NEW, Some(format(2)));
                if !healthy {
                    host.state.borrow_mut().fail_health = NEW.into();
                }
                host
            };
            let run = |host: &Fake| host.installer().install_with_options("1.1.0", allow);
            let baseline = setup();
            let old = baseline.snapshot();
            let releases = [boot_release(&baseline).unwrap(), new_release(&baseline)];
            let start = baseline.state.borrow().mutations;
            let result = run(&baseline);
            if healthy {
                assert_eq!(result.unwrap().change, InstallChange::Upgraded);
                assert_eq!(baseline.stored_schema(), Some(2));
            } else {
                assert!(matches!(result, Err(Error::RolledBack)));
                assert!(baseline.snapshot() == old);
                assert_eq!(baseline.stored_schema(), Some(1));
            }
            let expected = baseline.snapshot();
            let steps = baseline.state.borrow().mutations - start;
            for step in 1..=steps {
                let context = format!("{platform:?} healthy={healthy} step {step}");
                let host = setup();
                host.state.borrow_mut().fail_after = Some(start + step);
                assert!(run(&host).is_err(), "{context}");
                assert_boot_consistent(&host, &releases, &context);
                let retry = run(&host);
                if healthy {
                    retry.unwrap_or_else(|error| panic!("{context}: {error}"));
                } else {
                    assert!(matches!(retry, Err(Error::RolledBack)), "{context}");
                }
                assert!(host.state.borrow().running, "{context}");
                assert!(host.snapshot() == expected, "{context} did not converge");
            }
        }
    }
}

#[test]
fn rollback_restores_state_saved_before_a_migrating_upgrade() {
    let allow = InstallOptions {
        allow_state_format_change: true,
    };
    for platform in PLATFORMS {
        let host = Fake::new(platform);
        let installer = host.installer();
        installer.install("1.0.0").unwrap();
        let before = host.snapshot();
        host.offer(NEW, Some(format(2)));
        host.state.borrow_mut().fail_health = NEW.into();
        assert!(matches!(
            installer.install_with_options("1.1.0", allow),
            Err(Error::RolledBack)
        ));
        // The new release migrated the store before failing its health
        // check. The previous release starts only on the restored copy.
        assert_eq!(host.stored_schema(), Some(1));
        assert!(host.snapshot() == before);
        assert!(host.state.borrow().running && !host.state.borrow().unopenable);

        // Interrupted after the new release may have migrated the state,
        // ordinary uninstall refuses to discard the backup.
        host.state.borrow_mut().fail_health.clear();
        let start = host.state.borrow().mutations;
        for step in 1.. {
            let probe = Fake::new(platform);
            probe.installer().install("1.0.0").unwrap();
            probe.offer(NEW, Some(format(2)));
            let base = probe.state.borrow().mutations;
            probe.state.borrow_mut().fail_after = Some(base + step);
            assert!(probe
                .installer()
                .install_with_options("1.1.0", allow)
                .is_err());
            assert!(probe.state.borrow().fail_after.is_none(), "no Start phase");
            let journal = probe.installer().load().unwrap().unwrap();
            if !matches!(
                journal.operation,
                Some(Operation::Install {
                    phase: Phase::Start,
                    state_backup: StateBackup::Saved,
                    ..
                })
            ) {
                continue;
            }
            assert!(matches!(
                probe.installer().uninstall(Removal::KeepState),
                Err(Error::Invalid(_))
            ));
            assert!(probe
                .entry(&probe.installer().saved_state())
                .unwrap()
                .is_some());
            probe
                .installer()
                .install_with_options("1.1.0", allow)
                .unwrap();
            probe.installer().uninstall(Removal::KeepState).unwrap();
            assert_eq!(probe.stored_schema(), Some(2));
            break;
        }
        assert_eq!(host.state.borrow().mutations, start);
    }
}

#[test]
fn keep_state_uninstall_refuses_after_upgrade_definition_is_published() {
    let allow = InstallOptions {
        allow_state_format_change: true,
    };
    for platform in PLATFORMS {
        for step in 1.. {
            let host = install_previous_release(platform);
            let installer = host.installer();
            let before = host.snapshot();
            host.offer(NEW, Some(format(2)));
            let start = host.state.borrow().mutations;
            host.state.borrow_mut().fail_after = Some(start + step);
            assert!(
                matches!(
                    installer.install_with_options("1.1.0", allow),
                    Err(Error::Io(_))
                ),
                "{platform:?}: missed the interruption after definition publication"
            );
            let journal = installer.load().unwrap().unwrap();
            if !matches!(
                journal.operation,
                Some(Operation::Install {
                    phase: Phase::Prepare,
                    state_backup: StateBackup::Saved,
                    ..
                })
            ) || boot_release(&host) != Some(new_release(&host))
            {
                continue;
            }

            host.start().unwrap();
            assert_eq!(host.stored_schema(), Some(2));
            let migrated = host.snapshot();
            assert!(matches!(
                installer.uninstall(Removal::KeepState),
                Err(Error::Invalid(_))
            ));
            assert!(host.snapshot() == migrated);

            host.state.borrow_mut().fail_health = NEW.into();
            assert!(matches!(
                installer.install_with_options("1.1.0", allow),
                Err(Error::RolledBack)
            ));
            assert_eq!(host.stored_schema(), Some(1));
            assert!(host.snapshot() == before);
            break;
        }
    }
}

#[test]
fn interrupted_rollback_keeps_writes_made_after_the_restore() {
    let allow = InstallOptions {
        allow_state_format_change: true,
    };
    for platform in PLATFORMS {
        let mut found = false;
        for step in 1.. {
            let host = Fake::new(platform);
            host.installer().install("1.0.0").unwrap();
            host.offer(NEW, Some(format(2)));
            host.state.borrow_mut().fail_health = NEW.into();
            let start = host.state.borrow().mutations;
            host.state.borrow_mut().fail_after = Some(start + step);
            let _ = host.installer().install_with_options("1.1.0", allow);
            if host.state.borrow().fail_after.is_some() {
                // The run completed before reaching this step.
                break;
            }
            let restored = matches!(
                host.installer().load().unwrap().unwrap().operation,
                Some(Operation::Install {
                    phase: Phase::Restore,
                    state_backup: StateBackup::Restored,
                    ..
                })
            );
            if !restored || boot_release(&host).is_none() {
                continue;
            }
            // Power returns and boot starts the previous release on the
            // restored state, which accepts a write before install reruns.
            let written = format!("{}/written-after-boot", host.layout.state);
            host.file(&written, b"acknowledged", 0o600, host.uid(), host.gid());
            assert!(matches!(
                host.installer().install_with_options("1.1.0", allow),
                Err(Error::RolledBack)
            ));
            assert_eq!(host.read(&written, 16).unwrap(), b"acknowledged");
            found = true;
        }
        assert!(found, "{platform:?}: no interruption after the restore");
    }
}

#[test]
fn interrupted_useradd_between_passwd_and_shadow_is_repaired() {
    for purge in [false, true] {
        let host = Fake::new(Platform::Linux);
        let installer = host.installer();
        host.state.borrow_mut().interrupt_useradd = true;
        assert!(matches!(installer.install("1.0.0"), Err(Error::Io(_))));
        assert!(host.state.borrow().account && host.state.borrow().shadow_missing);
        if purge {
            installer.uninstall(Removal::DeleteAllState).unwrap();
            assert!(!host.state.borrow().account && !host.state.borrow().group);
        } else {
            installer.install("1.0.0").unwrap();
            assert!(host.state.borrow().running);
            assert!(!host.state.borrow().shadow_missing);
        }
        assert!(host
            .state
            .borrow()
            .commands
            .iter()
            .any(|command| command == &["/usr/sbin/userdel", host.layout.account]));
    }
}

#[test]
fn interrupted_directory_import_is_recognised_only_with_its_journal() {
    for group in [true, false] {
        for journaled in [true, false] {
            let host = Fake::new(Platform::MacOs);
            let installer = host.installer();
            host.state.borrow_mut().interrupt_import = Some(group);
            assert!(matches!(installer.install("1.0.0"), Err(Error::Io(_))));
            assert!(host.state.borrow().partial_group == group);
            assert!(host.state.borrow().partial_user == !group);
            if !journaled {
                let file = if group {
                    "group.import"
                } else {
                    "account.import"
                };
                host.remove_file(&installer.asset(file)).unwrap();
                assert!(matches!(installer.install("1.0.0"), Err(Error::Foreign(_))));
                continue;
            }
            installer.install("1.0.0").unwrap();
            let state = host.state.borrow();
            assert!(state.running && !state.partial_group && !state.partial_user);
        }
    }
}

#[test]
fn unsupported_preflight_precedes_every_mutation() {
    let host = Fake::new(Platform::Linux);
    host.state.borrow_mut().unsupported = true;
    assert!(matches!(
        host.installer().install("1.0.0"),
        Err(Error::Unsupported)
    ));
    assert!(matches!(
        host.installer().uninstall(Removal::DeleteAllState),
        Err(Error::Unsupported)
    ));
    assert!(host.state.borrow().commands.is_empty());
    assert_eq!(host.state.borrow().mutations, 0);
}

#[test]
fn dedicated_group_is_retained_with_state_and_purged_after_account() {
    for platform in PLATFORMS {
        let host = Fake::new(platform);
        let installer = host.installer();
        installer.install("1.0.0").unwrap();
        assert!(host.state.borrow().group);
        installer.uninstall(Removal::KeepState).unwrap();
        assert!(host.state.borrow().account && host.state.borrow().group);
        installer.uninstall(Removal::DeleteAllState).unwrap();
        assert!(!host.state.borrow().account && !host.state.borrow().group);
    }
}

#[test]
fn macos_logs_are_private_and_removed_with_service() {
    let host = Fake::new(Platform::MacOs);
    let installer = host.installer();
    let logs = host.layout.logs.unwrap();
    installer.install("1.0.0").unwrap();
    assert_eq!(
        host.entry(logs).unwrap(),
        Some(Entry {
            kind: Kind::Directory,
            uid: host.uid(),
            gid: host.gid(),
            mode: 0o700,
        })
    );
    host.file(
        &format!("{logs}/stderr.log"),
        b"fixture diagnostic",
        0o600,
        host.uid(),
        host.gid(),
    );
    installer.uninstall(Removal::KeepState).unwrap();
    assert!(host.entry(logs).unwrap().is_none());
    assert!(host.entry(host.layout.state).unwrap().is_some());
}

#[cfg(not(unix))]
#[test]
fn native_entry_points_report_unsupported() {
    assert!(matches!(
        install_current("1.0.0", format(1)),
        Err(Error::Unsupported)
    ));
    assert!(matches!(
        uninstall_current(Removal::KeepState),
        Err(Error::Unsupported)
    ));
}
