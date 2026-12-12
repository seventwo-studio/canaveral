use canaveral_domain::container_output::MemberOutput;
use serde::Deserialize;
#[derive(Deserialize)]
pub struct ReplicaOutput {
    #[serde(rename = "replica")]
    pub _replica: u16,
    #[serde(flatten)]
    pub tail: Tail,
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Tail {
    Running {
        members: Vec<MemberOutput>,
    },
    Exited {
        members: Vec<MemberOutput>,
    },
    #[serde(rename = "tail_gone")]
    Gone,
    HostUnreachable,
    OutputBusy,
}
