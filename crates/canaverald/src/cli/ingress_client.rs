use super::{permanent, Api, Failure};
use canaveral_domain::{
    HostnameLimits, IngressBind, IngressLimits, IngressPortRange, SharedWebListeners,
};
use clap::{Args, Subcommand};
use reqwest::Method;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    path::PathBuf,
};
use uuid::Uuid;

#[derive(Clone, Args)]
pub(super) struct Scope {
    #[arg(long)]
    organisation: Uuid,
    #[arg(long)]
    project: Uuid,
}

impl Scope {
    fn path(&self) -> String {
        format!(
            "/organisations/{}/projects/{}",
            self.organisation, self.project
        )
    }
}

#[derive(Subcommand)]
pub(super) enum Command {
    Operator {
        #[command(subcommand)]
        command: Operator,
    },
    Project {
        #[command(flatten)]
        scope: Scope,
        #[command(subcommand)]
        command: Project,
    },
}

#[derive(Subcommand)]
pub(super) enum Operator {
    HostnameLimits,
    SetHostnameLimits {
        settings: PathBuf,
    },
    SharedWebListeners {
        node: Uuid,
    },
    SetSharedWebListeners {
        node: Uuid,
        #[arg(long = "address")]
        addresses: Vec<IpAddr>,
        #[arg(long = "port", value_parser = clap::value_parser!(u16))]
        ports: Vec<u16>,
    },
    Limits,
    SetLimits {
        settings: PathBuf,
    },
    Addresses {
        node: Uuid,
    },
    SetAddresses {
        node: Uuid,
        #[arg(long = "address")]
        addresses: Vec<IpAddr>,
    },
    Delegation {
        #[command(flatten)]
        scope: Scope,
    },
    SetDelegation {
        #[command(flatten)]
        scope: Scope,
        #[arg(long = "range", value_parser = port_range, value_name = "FIRST-LAST")]
        ranges: Vec<IngressPortRange>,
    },
}

#[derive(Subcommand)]
pub(super) enum Project {
    #[command(subcommand)]
    Hostname(Hostname),
    Permission {
        member: Uuid,
    },
    Grant {
        member: Uuid,
    },
    Revoke {
        member: Uuid,
    },
    Show {
        route: Uuid,
    },
    Publish {
        route: Uuid,
        /// Generation of the route resource.
        #[arg(long)]
        generation: u64,
        #[arg(long = "bind", required = true, value_parser = bind, value_name = "NODE@ADDRESS")]
        binds: Vec<(Uuid, IpAddr)>,
    },
    Withdraw {
        route: Uuid,
        /// Generation of the publication claim.
        #[arg(long)]
        generation: u64,
    },
}

#[derive(Subcommand)]
pub(super) enum Hostname {
    Claim {
        route: Uuid,
        #[arg(long)]
        generation: u64,
        #[arg(long = "node", required = true)]
        nodes: Vec<Uuid>,
    },
    Txt {
        route: Uuid,
    },
    Verify {
        route: Uuid,
        #[arg(long)]
        generation: u64,
    },
    /// Show hostname and managed certificate status.
    Status {
        route: Uuid,
    },
    Withdraw {
        route: Uuid,
        #[arg(long)]
        generation: u64,
    },
}

#[derive(Subcommand)]
pub(super) enum Service {
    Show { id: Uuid },
}

impl Service {
    pub(super) async fn run(self, api: &Api, scope: Scope) -> Result<Value, Failure> {
        match self {
            Self::Show { id } => {
                permanent::Command::Show { id }
                    .run(
                        api,
                        scope.organisation,
                        scope.project,
                        permanent::Kind::Service,
                    )
                    .await
            }
        }
    }
}

fn port_range(value: &str) -> Result<IngressPortRange, String> {
    let invalid = || "expected an inclusive port range FIRST-LAST within 1-65535".to_owned();
    let (first, last) = value.split_once('-').ok_or_else(invalid)?;
    let first = first.parse().map_err(|_| invalid())?;
    let last = last.parse().map_err(|_| invalid())?;
    if first == 0 || last < first {
        return Err(invalid());
    }
    Ok(IngressPortRange { first, last })
}

fn bind(value: &str) -> Result<(Uuid, IpAddr), String> {
    let invalid = || "expected a bind in NODE@ADDRESS format".to_owned();
    let (node, address) = value.split_once('@').ok_or_else(invalid)?;
    Ok((
        node.parse().map_err(|_| invalid())?,
        address.parse().map_err(|_| invalid())?,
    ))
}

struct Request {
    method: Method,
    path: String,
    body: Option<Value>,
    version: Option<u64>,
}

impl Request {
    fn get(path: String) -> Self {
        Self {
            method: Method::GET,
            path,
            body: None,
            version: None,
        }
    }

    fn put(path: String, body: Value) -> Self {
        Self {
            method: Method::PUT,
            path,
            body: Some(body),
            version: None,
        }
    }
}

impl Command {
    pub(super) async fn run(self, api: &Api) -> Result<Value, Failure> {
        let txt = matches!(
            &self,
            Self::Project {
                command: Project::Hostname(Hostname::Txt { .. }),
                ..
            }
        );
        let request = self.request()?;
        let value = api
            .call(
                request.method,
                &request.path,
                request.body,
                request.version,
                true,
            )
            .await?;
        if txt {
            Ok(json!({ "name": value["txtName"], "type": "TXT", "value": value["txtValue"] }))
        } else {
            Ok(value)
        }
    }

    fn request(self) -> Result<Request, Failure> {
        match self {
            Self::Operator { command } => command.request(),
            Self::Project { scope, command } => Ok(command.request(&scope)),
        }
    }
}

impl Operator {
    fn request(self) -> Result<Request, Failure> {
        const LIMITS: &str = "/installation/ingress-limits";
        Ok(match self {
            Self::HostnameLimits => Request::get("/installation/hostname-limits".into()),
            Self::SetHostnameLimits { settings } => {
                let body = permanent::read_spec(&settings)?;
                serde_json::from_value::<HostnameLimits>(body.clone())
                    .map_err(|_| super::local("invalid hostname limits document"))?;
                Request::put("/installation/hostname-limits".into(), body)
            }
            Self::SharedWebListeners { node } => {
                Request::get(format!("/nodes/{node}/shared-web-listeners"))
            }
            Self::SetSharedWebListeners {
                node,
                addresses,
                ports,
            } => Request::put(
                format!("/nodes/{node}/shared-web-listeners"),
                json!(SharedWebListeners { addresses, ports }),
            ),
            Self::Limits => Request::get(LIMITS.into()),
            Self::SetLimits { settings } => {
                let body = permanent::read_spec(&settings)?;
                serde_json::from_value::<IngressLimits>(body.clone())
                    .map_err(|_| super::local("invalid ingress limits document"))?;
                Request::put(LIMITS.into(), body)
            }
            Self::Addresses { node } => Request::get(format!("/nodes/{node}/ingress-addresses")),
            Self::SetAddresses { node, addresses } => Request::put(
                format!("/nodes/{node}/ingress-addresses"),
                json!({ "addresses": addresses }),
            ),
            Self::Delegation { scope } => {
                Request::get(format!("{}/ingress-delegation", scope.path()))
            }
            Self::SetDelegation { scope, ranges } => Request::put(
                format!("{}/ingress-delegation", scope.path()),
                json!({ "ranges": ranges }),
            ),
        })
    }
}

impl Project {
    fn request(self, scope: &Scope) -> Request {
        let base = scope.path();
        let permission = |member| format!("{base}/members/{member}/ingress-permission");
        let publication = |route| format!("{base}/routes/{route}/publication");
        match self {
            Self::Hostname(command) => command.request(scope),
            Self::Permission { member } => Request::get(permission(member)),
            Self::Grant { member } => Request::put(permission(member), json!({ "allowed": true })),
            Self::Revoke { member } => {
                Request::put(permission(member), json!({ "allowed": false }))
            }
            Self::Show { route } => Request::get(publication(route)),
            Self::Publish {
                route,
                generation,
                binds,
            } => {
                let mut by_node = BTreeMap::<_, BTreeSet<_>>::new();
                for (node, address) in binds {
                    by_node.entry(node).or_default().insert(address);
                }
                let binds: Vec<_> = by_node
                    .into_iter()
                    .map(|(node_id, addresses)| IngressBind {
                        node_id,
                        addresses: addresses.into_iter().collect(),
                    })
                    .collect();
                Request::put(
                    publication(route),
                    json!({ "routeGeneration": generation, "binds": binds }),
                )
            }
            Self::Withdraw { route, generation } => Request {
                method: Method::DELETE,
                path: publication(route),
                body: None,
                version: Some(generation),
            },
        }
    }
}

impl Hostname {
    fn request(self, scope: &Scope) -> Request {
        let path = |route| format!("{}/routes/{route}/hostname", scope.path());
        match self {
            Self::Claim {
                route,
                generation,
                nodes,
            } => Request::put(
                path(route),
                json!({ "routeGeneration": generation, "nodes": nodes }),
            ),
            Self::Txt { route } | Self::Status { route } => Request::get(path(route)),
            Self::Verify { route, generation } => Request {
                method: Method::POST,
                path: format!("{}/verification", path(route)),
                body: None,
                version: Some(generation),
            },
            Self::Withdraw { route, generation } => Request {
                method: Method::DELETE,
                path: path(route),
                body: None,
                version: Some(generation),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(arguments: &[&str]) -> Request {
        let options = super::super::Args::try_parse_from(
            std::iter::once("canaveral").chain(arguments.iter().copied()),
        )
        .unwrap();
        let Some(super::super::Operation::Ingress { command }) = options.command else {
            panic!("expected an ingress client command");
        };
        command.request().unwrap()
    }

    #[test]
    fn hostname_client_uses_only_public_http_resources() {
        let org = "00000000-0000-0000-0000-000000000001";
        let project = "00000000-0000-0000-0000-000000000002";
        let route = "00000000-0000-0000-0000-000000000003";
        let node = "00000000-0000-0000-0000-000000000004";
        let base = format!("/organisations/{org}/projects/{project}/routes/{route}/hostname");
        let project_command = |mut args: Vec<&str>| {
            let mut prefix = vec![
                "ingress",
                "project",
                "--organisation",
                org,
                "--project",
                project,
                "hostname",
            ];
            prefix.append(&mut args);
            parse(&prefix)
        };
        let claim = project_command(vec!["claim", route, "--generation", "7", "--node", node]);
        assert_eq!((claim.method, claim.path), (Method::PUT, base.clone()));
        assert_eq!(
            claim.body,
            Some(json!({"routeGeneration":7,"nodes":[node]}))
        );
        for verb in ["txt", "status"] {
            let request = project_command(vec![verb, route]);
            assert_eq!((request.method, request.path), (Method::GET, base.clone()));
        }
        let verify = project_command(vec!["verify", route, "--generation", "8"]);
        assert_eq!(
            (verify.method, verify.path, verify.version),
            (Method::POST, format!("{base}/verification"), Some(8))
        );
        let withdraw = project_command(vec!["withdraw", route, "--generation", "8"]);
        assert_eq!(
            (withdraw.method, withdraw.path, withdraw.version),
            (Method::DELETE, base, Some(8))
        );
        let reserve = parse(&[
            "ingress",
            "operator",
            "set-shared-web-listeners",
            node,
            "--address",
            "192.0.2.1",
            "--port",
            "443",
        ]);
        assert_eq!(
            (reserve.method, reserve.path),
            (Method::PUT, format!("/nodes/{node}/shared-web-listeners"))
        );
        assert_eq!(
            reserve.body,
            Some(json!({"addresses":["192.0.2.1"],"ports":[443]}))
        );
        for verb in ["hostname-limits", "shared-web-listeners"] {
            let mut command = vec!["ingress", "operator", verb];
            if verb == "shared-web-listeners" {
                command.push(node);
            }
            assert_eq!(parse(&command).method, Method::GET);
        }
    }

    #[test]
    fn ingress_client_uses_the_public_operator_and_project_resources() {
        let org = "00000000-0000-0000-0000-000000000001";
        let project = "00000000-0000-0000-0000-000000000002";
        let route = "00000000-0000-0000-0000-000000000003";
        let node = "00000000-0000-0000-0000-000000000004";
        let base = format!("/organisations/{org}/projects/{project}");

        let service = super::super::Args::try_parse_from([
            "canaveral",
            "service",
            "--organisation",
            org,
            "--project",
            project,
            "show",
            route,
        ])
        .unwrap();
        assert!(
            matches!(service.command, Some(super::super::Operation::Service {
            command: Service::Show { id }, ..
        }) if id.to_string() == route)
        );

        let limits = parse(&["ingress", "operator", "limits"]);
        assert_eq!(
            (limits.method, limits.path.as_str()),
            (Method::GET, "/installation/ingress-limits")
        );
        let addresses = parse(&[
            "ingress",
            "operator",
            "set-addresses",
            node,
            "--address",
            "192.0.2.1",
        ]);
        assert_eq!(
            (addresses.method, addresses.path),
            (Method::PUT, format!("/nodes/{node}/ingress-addresses"))
        );
        assert_eq!(addresses.body, Some(json!({"addresses":["192.0.2.1"]})));
        let delegation = parse(&[
            "ingress",
            "operator",
            "set-delegation",
            "--organisation",
            org,
            "--project",
            project,
            "--range",
            "9000-9015",
        ]);
        assert_eq!(
            (delegation.method, delegation.path),
            (Method::PUT, format!("{base}/ingress-delegation"))
        );
        assert_eq!(
            delegation.body,
            Some(json!({"ranges":[{"first":9000,"last":9015}]}))
        );
        assert!(port_range("9001-9000").is_err());

        let grant = parse(&[
            "ingress",
            "project",
            "--organisation",
            org,
            "--project",
            project,
            "grant",
            node,
        ]);
        assert_eq!(
            (grant.method, grant.path),
            (
                Method::PUT,
                format!("{base}/members/{node}/ingress-permission")
            )
        );
        assert_eq!(grant.body, Some(json!({"allowed":true})));
        let publication = format!("{base}/routes/{route}/publication");
        let request = parse(&[
            "ingress",
            "project",
            "--organisation",
            org,
            "--project",
            project,
            "publish",
            route,
            "--generation",
            "7",
            "--bind",
            &format!("{node}@192.0.2.1"),
            "--bind",
            &format!("{node}@2001:db8::1"),
            "--bind",
            &format!("{node}@192.0.2.1"),
            "--bind",
            &format!("{route}@192.0.2.3"),
        ]);
        assert_eq!(
            (request.method, request.path),
            (Method::PUT, publication.clone())
        );
        assert_eq!(
            request.body,
            Some(
                json!({"routeGeneration":7,"binds":[{"nodeId":route,"addresses":["192.0.2.3"]},{"nodeId":node,"addresses":["192.0.2.1","2001:db8::1"]}]})
            )
        );
        assert_eq!(request.version, None);
        let withdraw = parse(&[
            "ingress",
            "project",
            "--organisation",
            org,
            "--project",
            project,
            "withdraw",
            route,
            "--generation",
            "8",
        ]);
        assert_eq!(
            (withdraw.method, withdraw.path, withdraw.version),
            (Method::DELETE, publication, Some(8))
        );
    }
}
