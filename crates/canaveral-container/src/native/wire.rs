//! The unary fields used from the containerd 2.4 API. Unknown protobuf
//! fields are skipped. The service and field numbers follow upstream proto3.
use prost::Message;
use std::collections::BTreeMap;

pub(super) const NAMESPACES: &str = "namespaces.v1.Namespaces";
pub(super) const CONTAINERS: &str = "containers.v1.Containers";
pub(super) const SNAPSHOTS: &str = "snapshots.v1.Snapshots";
pub(super) const TASKS: &str = "tasks.v1.Tasks";
pub(super) const IMAGES: &str = "images.v1.Images";
pub(super) const LEASES: &str = "leases.v1.Leases";
pub(super) const VERSION: &str = "version.v1.Version";

#[derive(Message)]
pub(super) struct Empty {}

#[derive(Message)]
pub(super) struct Name {
    #[prost(string, tag = "1")]
    pub name: String,
}

impl From<&str> for Name {
    fn from(name: &str) -> Self {
        Self { name: name.into() }
    }
}

#[derive(Message)]
pub(super) struct Namespace {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(btree_map = "string, string", tag = "2")]
    pub labels: BTreeMap<String, String>,
}

#[derive(Message)]
pub(super) struct NamespaceReply {
    #[prost(message, optional, tag = "1")]
    pub namespace: Option<Namespace>,
}

#[derive(Message)]
pub(super) struct Namespaces {
    #[prost(message, repeated, tag = "1")]
    pub namespaces: Vec<Namespace>,
}

#[derive(Clone, Message)]
pub(super) struct Any {
    #[prost(string, tag = "1")]
    pub type_url: String,
    #[prost(bytes, tag = "2")]
    pub value: Vec<u8>,
}

#[derive(Clone, Message)]
pub(super) struct Runtime {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(message, optional, tag = "2")]
    pub options: Option<Any>,
}

#[derive(Message)]
pub(super) struct RuncOptions {
    #[prost(string, tag = "6")]
    pub binary_name: String,
}

#[derive(Clone, Message)]
pub(super) struct Container {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(btree_map = "string, string", tag = "2")]
    pub labels: BTreeMap<String, String>,
    #[prost(string, tag = "3")]
    pub image: String,
    #[prost(message, optional, tag = "4")]
    pub runtime: Option<Runtime>,
    #[prost(message, optional, tag = "5")]
    pub spec: Option<Any>,
    #[prost(string, tag = "6")]
    pub snapshotter: String,
    #[prost(string, tag = "7")]
    pub snapshot_key: String,
}

#[derive(Message)]
pub(super) struct ContainerReply {
    #[prost(message, optional, tag = "1")]
    pub container: Option<Container>,
}

#[derive(Message)]
pub(super) struct Containers {
    #[prost(message, repeated, tag = "1")]
    pub containers: Vec<Container>,
}

#[derive(Message)]
pub(super) struct ContainerUpdate {
    #[prost(message, optional, tag = "1")]
    pub container: Option<Container>,
    #[prost(message, optional, tag = "2")]
    pub mask: Option<FieldMask>,
}

#[derive(Message)]
pub(super) struct FieldMask {
    #[prost(string, repeated, tag = "1")]
    pub paths: Vec<String>,
}

#[derive(Message)]
pub(super) struct Prepare {
    #[prost(string, tag = "1")]
    pub snapshotter: String,
    #[prost(string, tag = "2")]
    pub key: String,
    #[prost(string, tag = "3")]
    pub parent: String,
    #[prost(btree_map = "string, string", tag = "4")]
    pub labels: BTreeMap<String, String>,
}

#[derive(Message)]
pub(super) struct SnapshotKey {
    #[prost(string, tag = "1")]
    pub snapshotter: String,
    #[prost(string, tag = "2")]
    pub key: String,
}

#[derive(Message)]
pub(super) struct Snapshot {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(int32, tag = "3")]
    pub kind: i32,
    #[prost(btree_map = "string, string", tag = "6")]
    pub labels: BTreeMap<String, String>,
}

#[derive(Message)]
pub(super) struct SnapshotReply {
    #[prost(message, optional, tag = "1")]
    pub info: Option<Snapshot>,
}

#[derive(Clone, Message)]
pub(super) struct Mount {
    #[prost(string, tag = "1")]
    pub kind: String,
    #[prost(string, tag = "2")]
    pub source: String,
    #[prost(string, tag = "3")]
    pub target: String,
    #[prost(string, repeated, tag = "4")]
    pub options: Vec<String>,
}

#[derive(Message)]
pub(super) struct Mounts {
    #[prost(message, repeated, tag = "1")]
    pub mounts: Vec<Mount>,
}

#[derive(Message)]
pub(super) struct TaskCreate {
    #[prost(string, tag = "1")]
    pub container_id: String,
    #[prost(message, repeated, tag = "3")]
    pub rootfs: Vec<Mount>,
    #[prost(string, tag = "4")]
    pub stdin: String,
    #[prost(string, tag = "5")]
    pub stdout: String,
    #[prost(string, tag = "6")]
    pub stderr: String,
    #[prost(message, optional, tag = "9")]
    pub options: Option<Any>,
    #[prost(string, tag = "10")]
    pub runtime_path: String,
}

#[derive(Message)]
pub(super) struct Task {
    #[prost(string, tag = "1")]
    pub container_id: String,
    #[prost(string, tag = "2")]
    pub id: String,
    #[prost(uint32, tag = "3")]
    pub pid: u32,
    #[prost(int32, tag = "4")]
    pub state: i32,
    #[prost(uint32, tag = "9")]
    pub exit_status: u32,
    #[prost(message, optional, tag = "10")]
    pub exited_at: Option<Empty>,
}

#[derive(Message)]
pub(super) struct TaskReply {
    #[prost(message, optional, tag = "1")]
    pub process: Option<Task>,
}

#[derive(Message)]
pub(super) struct WaitReply {
    #[prost(uint32, tag = "1")]
    pub exit_status: u32,
    #[prost(message, optional, tag = "2")]
    pub exited_at: Option<ExitTimestamp>,
}

#[derive(Message)]
pub(super) struct ExitTimestamp {
    #[prost(int64, tag = "1")]
    pub seconds: i64,
    #[prost(int32, tag = "2")]
    pub nanos: i32,
}

#[derive(Message)]
pub(super) struct Kill {
    #[prost(string, tag = "1")]
    pub container_id: String,
    #[prost(uint32, tag = "3")]
    pub signal: u32,
    #[prost(bool, tag = "4")]
    pub all: bool,
}

#[derive(Message)]
pub(super) struct Image {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(btree_map = "string, string", tag = "2")]
    pub labels: BTreeMap<String, String>,
    #[prost(message, optional, tag = "3")]
    pub target: Option<Descriptor>,
}

#[derive(Message)]
pub(super) struct ImageReply {
    #[prost(message, optional, tag = "1")]
    pub image: Option<Image>,
}

#[derive(Message)]
pub(super) struct Descriptor {
    #[prost(string, tag = "2")]
    pub digest: String,
}

#[derive(Message)]
pub(super) struct Version {
    #[prost(string, tag = "1")]
    pub version: String,
}

#[derive(Message)]
pub(super) struct SnapshotList {
    #[prost(message, repeated, tag = "1")]
    pub infos: Vec<Snapshot>,
}

#[derive(Message)]
pub(super) struct Tasks {
    #[prost(message, repeated, tag = "1")]
    pub tasks: Vec<Task>,
}

#[derive(Message)]
pub(super) struct Images {
    #[prost(message, repeated, tag = "1")]
    pub images: Vec<Image>,
}

#[derive(Message)]
pub(super) struct Lease {
    #[prost(string, tag = "1")]
    pub id: String,
}

#[derive(Message)]
pub(super) struct Leases {
    #[prost(message, repeated, tag = "1")]
    pub leases: Vec<Lease>,
}

#[derive(Message)]
pub(super) struct DeleteImage {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(bool, tag = "2")]
    pub sync: bool,
    #[prost(message, optional, tag = "3")]
    pub target: Option<Descriptor>,
}
