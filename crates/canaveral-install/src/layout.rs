use crate::{Error, Result};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Platform {
    Linux,
    MacOs,
}

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub platform: Platform,
    pub account: &'static str,
    pub binary: &'static str,
    pub definition: &'static str,
    pub service: &'static str,
    pub state: &'static str,
    pub runtime: &'static str,
    pub logs: Option<&'static str>,
    pub config: &'static str,
    pub manifest: &'static str,
    pub assets: &'static str,
}

pub const UNIT: &str = "canaveral-core.service";
pub const ENABLED: &str = "/etc/systemd/system/multi-user.target.wants/canaveral-core.service";
pub const LABEL: &str = "com.canaveral.core";
pub const LAUNCH_TARGET: &str = "system/com.canaveral.core";
pub const BIND: &str = "127.0.0.1:8080";
pub const SETUP_FILE: &str = "operator-setup.token";

impl Platform {
    pub fn native() -> Result<Self> {
        if cfg!(target_os = "linux") {
            Ok(Self::Linux)
        } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            Ok(Self::MacOs)
        } else {
            Err(Error::Unsupported)
        }
    }

    pub const fn layout(self) -> Layout {
        match self {
            Self::Linux => Layout {
                platform: self,
                account: "canaveral-core",
                binary: "/usr/lib/canaveral-core/canaverald",
                definition: "/etc/systemd/system/canaveral-core.service",
                service: UNIT,
                state: "/var/lib/canaveral-core",
                runtime: "/run/canaveral-core",
                logs: None,
                config: "/etc/canaveral-core/config.json",
                manifest: "/var/lib/.canaveral-core-install.json",
                assets: "/var/lib/.canaveral-core-install-assets",
            },
            Self::MacOs => Layout {
                platform: self,
                account: "_canaveral_core",
                binary: "/Library/Application Support/Canaveral Core/canaverald",
                definition: "/Library/LaunchDaemons/com.canaveral.core.plist",
                service: LABEL,
                state: "/Library/Application Support/Canaveral Core/state",
                runtime: "/Library/Application Support/Canaveral Core/runtime",
                logs: Some("/Library/Application Support/Canaveral Core/logs"),
                config: "/Library/Application Support/Canaveral Core/config.json",
                manifest: "/Library/Application Support/.canaveral-core-install.json",
                assets: "/Library/Application Support/.canaveral-core-install-assets",
            },
        }
    }
}

impl Layout {
    pub(crate) fn serve_args(self) -> [&'static str; 13] {
        [
            self.binary,
            "serve",
            "--system",
            "--config",
            self.config,
            "--bind",
            BIND,
            "--state-dir",
            self.state,
            "--runtime-dir",
            self.runtime,
            "--origin",
            "http://127.0.0.1:8080",
        ]
    }

    pub(crate) fn definition(self) -> String {
        match self.platform {
            Platform::Linux => format!(
                "[Unit]\nDescription=Canaveral Core\nAfter=network.target\n\n\
                 [Service]\nType=exec\nUser={}\nExecStart={}\nRestart=on-failure\nRestartSec=2s\n\
                 UMask=0077\nStateDirectory=canaveral-core\nStateDirectoryMode=0700\n\
                 RuntimeDirectory=canaveral-core\nRuntimeDirectoryMode=0700\n\
                 NoNewPrivileges=yes\nProtectSystem=strict\nProtectHome=yes\nPrivateTmp=yes\n\
                 PrivateDevices=yes\nProtectKernelTunables=yes\nProtectKernelModules=yes\n\
                 ProtectControlGroups=yes\nRestrictSUIDSGID=yes\nRestrictNamespaces=yes\nLimitCORE=0\n\
                 RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6\n\
                 CapabilityBoundingSet=\nAmbientCapabilities=\n\n\
                 [Install]\nWantedBy=multi-user.target\n",
                self.account,
                self.serve_args().join(" "),
            ),
            Platform::MacOs => {
                let args: String = self
                    .serve_args()
                    .iter()
                    .map(|arg| format!("        <string>{arg}</string>\n"))
                    .collect();
                let logs = self.logs.expect("macOS log directory");
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                     <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
                     <plist version=\"1.0\">\n<dict>\n\
                     \x20   <key>Label</key><string>{LABEL}</string>\n\
                     \x20   <key>ProgramArguments</key>\n\
                     \x20   <array>\n{args}\x20   </array>\n\
                     \x20   <key>UserName</key><string>{}</string>\n\
                     \x20   <key>Umask</key><integer>63</integer>\n\
                     \x20   <key>StandardOutPath</key><string>{logs}/stdout.log</string>\n\
                     \x20   <key>StandardErrorPath</key><string>{logs}/stderr.log</string>\n\
                     \x20   <key>RunAtLoad</key><true/>\n\
                     \x20   <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n\
                     \x20   <key>AbandonProcessGroup</key><false/>\n\
                     \x20   <key>HardResourceLimits</key><dict><key>Core</key><integer>0</integer></dict>\n\
                     </dict>\n</plist>\n",
                    self.account,
                )
            }
        }
    }
}
