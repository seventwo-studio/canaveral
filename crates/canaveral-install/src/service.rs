use crate::{
    host::{command, output_text},
    layout::{ENABLED, LABEL, LAUNCH_TARGET, UNIT},
    Error, Host, Kind, Layout, Platform, Result,
};
use serde::Deserialize;
use std::{
    path::Path,
    time::{Duration, Instant},
};

const SYSTEMCTL: &str = "/usr/bin/systemctl";
const LAUNCHCTL: &str = "/bin/launchctl";
const UNIT_DROP_IN_DIRECTORIES: [&str; 2] = ["canaveral-core.service.d", "canaveral-.service.d"];

#[derive(Default)]
pub(crate) struct Service {
    pub loaded: bool,
    pub running: bool,
    pub enabled: bool,
}

pub(crate) fn inspect(host: &impl Host, layout: Layout, managed: bool) -> Result<Service> {
    inspect_inner(host, layout, managed, None)
}

fn inspect_inner(
    host: &impl Host,
    layout: Layout,
    managed: bool,
    deadline: Option<Instant>,
) -> Result<Service> {
    let run = |program: &str, args: &[&str]| {
        if let Some(deadline) = deadline {
            let time_left = deadline.saturating_duration_since(Instant::now());
            if time_left.is_zero() {
                return Err(Error::Unhealthy);
            }
            host.run_with_timeout(program, args, time_left.min(Duration::from_secs(5)))
        } else {
            host.run(program, args)
        }
    };
    let foreign = || Error::Foreign(format!("service {}", layout.service));
    match layout.platform {
        Platform::Linux => {
            check_systemd_overrides(host, layout)?;
            let enabled = match host.entry(ENABLED)? {
                None => false,
                Some(entry) if managed && entry.kind == Kind::Symlink && entry.uid == 0 => {
                    if host.link_target(ENABLED)? != Path::new(layout.definition) {
                        return Err(foreign());
                    }
                    true
                }
                Some(_) => return Err(foreign()),
            };
            let output = run(
                SYSTEMCTL,
                &[
                    "show",
                    "--all",
                    "--property=LoadState,FragmentPath,DropInPaths,ActiveState,MainPID",
                    UNIT,
                ],
            )?;
            let body = output_text(&output)?;
            let field = |key| {
                body.lines()
                    .filter_map(|line| line.split_once('='))
                    .find_map(|(name, value)| (name == key).then_some(value))
            };
            if field("DropInPaths").is_some_and(|paths| {
                paths.split_ascii_whitespace().any(|path| {
                    Path::new(path)
                        .parent()
                        .and_then(Path::file_name)
                        .and_then(|directory| directory.to_str())
                        .is_some_and(|directory| UNIT_DROP_IN_DIRECTORIES.contains(&directory))
                })
            }) {
                return Err(foreign());
            }
            if field("LoadState") == Some("not-found")
                && field("FragmentPath") == Some("")
                && matches!(field("ActiveState"), Some("inactive" | "failed"))
            {
                return Ok(Service {
                    enabled,
                    ..Service::default()
                });
            }
            if !output.success() {
                return Err(Error::Command(format!("{SYSTEMCTL} show")));
            }
            if !managed
                || field("LoadState") != Some("loaded")
                || field("FragmentPath") != Some(layout.definition)
            {
                return Err(foreign());
            }
            Ok(Service {
                loaded: true,
                running: field("ActiveState") == Some("active")
                    && field("MainPID")
                        .and_then(|pid| pid.parse::<u32>().ok())
                        .is_some_and(|pid| pid > 0),
                enabled,
            })
        }
        Platform::MacOs => {
            let disabled = run(LAUNCHCTL, &["print-disabled", "system"])?;
            if !disabled.success() {
                return Err(Error::Command(format!("{LAUNCHCTL} print-disabled")));
            }
            if output_text(&disabled)?
                .lines()
                .filter_map(|line| line.split_once(" => "))
                .any(|(label, value)| {
                    label.trim().trim_matches('"') == LABEL
                        && matches!(value.trim(), "disabled" | "true")
                })
            {
                return Err(foreign());
            }
            let output = run(LAUNCHCTL, &["print", LAUNCH_TARGET])?;
            if !output.success() {
                let err = String::from_utf8_lossy(&output.stderr);
                if output.status == Some(113)
                    || err.contains(&format!("Could not find service \"{LABEL}\" in domain"))
                {
                    return Ok(Service::default());
                }
                return Err(Error::Command(format!("{LAUNCHCTL} print")));
            }
            let body = output_text(&output)?;
            if !managed
                || !body.lines().any(|line| {
                    line.trim()
                        .strip_prefix("path = ")
                        .is_some_and(|path| path == layout.definition)
                })
            {
                return Err(foreign());
            }
            Ok(Service {
                loaded: true,
                enabled: true,
                running: body.lines().any(|line| {
                    line.trim()
                        .strip_prefix("pid = ")
                        .and_then(|pid| pid.parse::<u32>().ok())
                        .is_some_and(|pid| pid > 0)
                }),
            })
        }
    }
}

fn check_systemd_overrides(host: &impl Host, layout: Layout) -> Result<()> {
    for base in [
        "/etc/systemd/system.control",
        "/run/systemd/system.control",
        "/run/systemd/transient",
        "/run/systemd/generator.early",
        "/etc/systemd/system",
        "/etc/systemd/system.attached",
        "/run/systemd/system",
        "/run/systemd/system.attached",
        "/run/systemd/generator",
        "/usr/local/lib/systemd/system",
        "/usr/lib/systemd/system",
        "/run/systemd/generator.late",
    ] {
        let path = format!("{base}/{UNIT}");
        if path != layout.definition && host.entry(&path)?.is_some() {
            return Err(Error::Foreign(path));
        }
        for directory in UNIT_DROP_IN_DIRECTORIES {
            let path = format!("{base}/{directory}");
            if host.entry(&path)?.is_some() {
                return Err(Error::Foreign(path));
            }
        }
    }
    Ok(())
}

pub(crate) fn stop(host: &impl Host, layout: Layout) -> Result<()> {
    if !inspect(host, layout, true)?.loaded {
        return Ok(());
    }
    match layout.platform {
        Platform::Linux => {
            command(host, SYSTEMCTL, &["stop", UNIT])?;
        }
        Platform::MacOs => {
            command(host, LAUNCHCTL, &["bootout", LAUNCH_TARGET])?;
        }
    }
    Ok(())
}

pub(crate) fn start(host: &impl Host, layout: Layout) -> Result<()> {
    match layout.platform {
        Platform::Linux => {
            command(host, SYSTEMCTL, &["daemon-reload"])?;
            let service = inspect(host, layout, true)?;
            if !service.loaded {
                return Err(Error::Invalid("systemd did not load the installed unit"));
            }
            if !service.enabled {
                command(host, SYSTEMCTL, &["enable", UNIT])?;
                if !inspect(host, layout, true)?.enabled {
                    return Err(Error::Invalid("systemd did not enable the installed unit"));
                }
            }
            if !service.running {
                command(host, SYSTEMCTL, &["start", UNIT])?;
            }
        }
        Platform::MacOs => {
            let service = inspect(host, layout, true)?;
            if !service.loaded {
                command(host, LAUNCHCTL, &["bootstrap", "system", layout.definition])?;
            } else if !service.running {
                command(host, LAUNCHCTL, &["kickstart", LAUNCH_TARGET])?;
            }
        }
    }
    Ok(())
}

pub(crate) fn disable(host: &impl Host, layout: Layout) -> Result<()> {
    if layout.platform == Platform::Linux && inspect(host, layout, true)?.enabled {
        host.remove_file(ENABLED)?;
    }
    Ok(())
}

pub(crate) fn reload(host: &impl Host, layout: Layout) -> Result<()> {
    if layout.platform == Platform::Linux {
        command(host, SYSTEMCTL, &["daemon-reload"])?;
    }
    Ok(())
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Status {
    pub daemon_running: bool,
    pub raft_running: bool,
    pub installation_name: Option<String>,
}

pub(crate) const STATUS_TIMEOUT: Duration = Duration::from_secs(8);

pub(crate) fn local_status(
    host: &impl Host,
    layout: Layout,
    owner: (u32, u32),
    timeout: Duration,
) -> Result<Status> {
    if owner.0 == 0 || owner.1 == 0 {
        return Err(Error::Invalid(
            "local status requires an unprivileged account",
        ));
    }
    let args = [
        "status",
        "--local",
        "--system",
        "--state-dir",
        layout.state,
        "--runtime-dir",
        layout.runtime,
        "--output",
        "json",
    ];
    let output = host.run_as(layout.binary, &args, owner, timeout)?;
    if !output.success() {
        return Ok(Status::default());
    }
    Ok(serde_json::from_slice(&output.stdout).unwrap_or_default())
}

pub(crate) fn healthy(host: &impl Host, layout: Layout, owner: (u32, u32)) -> Result<bool> {
    if !inspect(host, layout, true)?.running {
        return Ok(false);
    }
    let status = local_status(host, layout, owner, STATUS_TIMEOUT)?;
    Ok(status.daemon_running
        && status.raft_running
        && api_is_ready(host, Instant::now() + Duration::from_millis(300)))
}

pub(crate) fn wait_healthy(host: &impl Host, layout: Layout, owner: (u32, u32)) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    for _ in 0..80 {
        if Instant::now() >= deadline {
            break;
        }
        let service = match inspect_inner(host, layout, true, Some(deadline)) {
            Ok(service) => service,
            Err(Error::Command(_)) if Instant::now() >= deadline => break,
            Err(error) => return Err(error),
        };
        if service.running {
            let time_left = deadline.saturating_duration_since(Instant::now());
            if time_left.is_zero() {
                break;
            }
            match local_status(host, layout, owner, time_left.min(STATUS_TIMEOUT)) {
                Ok(status)
                    if status.daemon_running
                        && status.raft_running
                        && api_is_ready(host, deadline) =>
                {
                    return Ok(())
                }
                Ok(_) | Err(Error::Command(_)) => {}
                Err(error) => return Err(error),
            }
        }
        if deadline.saturating_duration_since(Instant::now()) <= Duration::from_millis(250) {
            break;
        }
        host.pause();
    }
    Err(Error::Unhealthy)
}

fn api_is_ready(host: &impl Host, deadline: Instant) -> bool {
    Instant::now() < deadline && host.api_ready(deadline) && Instant::now() < deadline
}
