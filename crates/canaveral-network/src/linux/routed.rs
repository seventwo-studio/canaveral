use super::*;
use rustix::thread::{move_into_link_name_space, LinkNameSpaceType};
use std::os::fd::AsFd;

const GUARD: &str = "cnv_project_boundary";

/// Network syscalls use the mesh namespace. Control TLS, image pulls and
/// runtime supervision stay in the executor's original namespace.
pub(super) struct RoutedNamespace {
    pub(super) namespace: NetNamespace,
    pub(super) interface: String,
    pub(super) fixture: bool,
}

impl RoutedNamespace {
    pub(super) fn new(
        namespace: NetNamespace,
        interface: String,
        fixture: bool,
    ) -> Result<Self, Error> {
        if interface.is_empty()
            || interface.len() > 15
            || !interface
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(Error::Engine);
        }
        Ok(Self {
            namespace,
            interface,
            fixture,
        })
    }

    pub(super) fn run_tool(
        &self,
        nsenter: &Tool,
        tool: &Tool,
        args: &[&str],
        input: Option<&[u8]>,
    ) -> Result<Vec<u8>, Error> {
        self.namespace.identity()?;
        tool.verify()?;
        let access = format!("--net={}", self.namespace.proc_path());
        let executable = tool.path.to_str().ok_or(Error::Engine)?;
        let mut command = vec![access.as_str(), "--", executable];
        command.extend_from_slice(args);
        nsenter.run(&command, input)
    }

    pub(super) fn enter<T: Send + 'static>(
        &self,
        operation: impl FnOnce() -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let namespace = self.namespace.0.try_clone()?;
        // Never change a runtime thread's namespace. The returned sockets
        // remember the namespace where they were created.
        std::thread::Builder::new()
            .name("project-network-namespace".into())
            .spawn(move || {
                move_into_link_name_space(namespace.as_fd(), Some(LinkNameSpaceType::Network))
                    .map_err(std::io::Error::from)?;
                operation()
            })?
            .join()
            .map_err(|_| Error::Engine)?
    }

    pub(super) fn install_guard(&self, engine: &Linux) -> Result<(), Error> {
        let links = engine.links()?;
        if !links.iter().any(|link| {
            link.ifname == self.interface
                && (link.is_kind("wireguard") || (self.fixture && link.is_kind("veth")))
        }) {
            return Err(Error::Engine);
        }
        let existing = engine.nft(&["-j", "list", "ruleset"], None)?;
        let json: serde_json::Value =
            serde_json::from_slice(&existing).map_err(|_| Error::Engine)?;
        let owner = format!("canaveral:project-boundary:{}", self.interface);
        let mut present = false;
        for entry in json["nftables"].as_array().ok_or(Error::Engine)? {
            let table = &entry["table"];
            if table["family"] == "inet" && table["name"] == GUARD {
                if table["comment"] != owner || present {
                    return Err(Error::Engine);
                }
                present = true;
            }
        }
        let mesh = &self.interface;
        let mut rules = String::new();
        if present {
            rules.push_str(&format!("delete table inet {GUARD}\n"));
        }
        rules.push_str(&format!(
            "table inet {GUARD} {{
  comment \"{owner}\"
  chain host_input {{
    type filter hook input priority -110; policy accept;
    iifname \"{mesh}\" ip saddr 10.128.0.0/12 drop
  }}
  chain host_output {{
    type filter hook output priority -110; policy accept;
    oifname \"{mesh}\" ip daddr 10.128.0.0/12 drop
  }}
  chain boundary {{
    type filter hook forward priority -110; policy accept;
    iifname \"{mesh}\" ip saddr 10.128.0.0/12 ip daddr != 10.128.0.0/12 drop
    iifname \"{mesh}\" ip saddr 10.128.0.0/12 oifname != \"cb*\" drop
    oifname \"{mesh}\" ip daddr 10.128.0.0/12 iifname != \"cb*\" drop
  }}
}}\n"
        ));
        engine.nft(&["-f", "-"], Some(rules.as_bytes()))?;
        let read_back = engine.nft(&["-j", "list", "table", "inet", GUARD], None)?;
        let json: serde_json::Value =
            serde_json::from_slice(&read_back).map_err(|_| Error::Engine)?;
        let entries = json["nftables"].as_array().ok_or(Error::Engine)?;
        let owned = entries
            .iter()
            .any(|entry| entry["table"]["comment"] == owner);
        let rules = entries
            .iter()
            .filter(|entry| entry.get("rule").is_some())
            .count();
        if !owned || rules != 5 {
            return Err(Error::Engine);
        }
        Ok(())
    }
}
