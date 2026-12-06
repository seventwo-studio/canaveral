use crate::*;
use serde_json::Value;

pub type ReplyValidator = fn(&Value) -> bool;

fn matches<T: serde::de::DeserializeOwned>(value: &Value) -> bool {
    T::deserialize(value).is_ok()
}

macro_rules! result_records {
    ($($name:ident => $type:ty),+ $(,)?) => {
        enum ResultKind { $($name,)+ }

        impl ResultKind {
            const fn validator(self) -> ReplyValidator {
                match self { $(Self::$name => matches::<$type>,)+ }
            }
        }

        pub const RESULT_RECORDS: &[(&str, ReplyValidator)] = &[
            $((stringify!($name), ResultKind::$name.validator()),)+
        ];

        pub fn roundtrip_result_record(name: &str, value: &Value) -> Option<Value> {
            match name {
                $(stringify!($name) => serde_json::to_value(<$type>::deserialize(value).ok()?).ok(),)+
                _ => None,
            }
        }
    };
}

result_records! {
    Empty => Empty,
    FileInfo => FileInfo,
    FilePage => Page<FileInfo>,
    ByteRange => ByteRange,
    Written => Written,
    TransferPosition => TransferPosition,
    DownloadReady => DownloadReady,
    Manifest => Manifest,
    CommandId => CommandId,
    CommandStatus => CommandStatus,
    TerminalId => TerminalId,
    TerminalOutput => TerminalOutput,
    ViewId => ViewId,
    DisplayFrame => DisplayFrame,
    AccessibilityNode => AccessibilityNode,
    AccessibilityPage => Page<AccessibilityNode>,
    AppId => AppId,
    AppPage => Page<AppId>,
    StreamId => StreamId,
    SnapshotId => SnapshotId,
}

impl Request {
    pub fn success_validator(&self) -> ReplyValidator {
        use Operation::*;
        let kind = match self.operation {
            FilesList => ResultKind::FilePage,
            FilesStat => ResultKind::FileInfo,
            FilesRead => ResultKind::ByteRange,
            FilesWrite | TerminalWrite => ResultKind::Written,
            FilesUpload => match self.args::<Upload>() {
                Ok(Upload::Abort(_)) => ResultKind::Empty,
                Ok(Upload::Unknown) | Err(_) => return |_| false,
                _ => ResultKind::TransferPosition,
            },
            FilesDownload => match self.args::<Download>() {
                Ok(Download::Open(_)) => ResultKind::DownloadReady,
                Ok(Download::Read(_)) => ResultKind::ByteRange,
                Ok(Download::Close(_)) => ResultKind::Empty,
                _ => return |_| false,
            },
            CommandsRun => ResultKind::CommandId,
            CommandsInspect => ResultKind::CommandStatus,
            TerminalOpen => ResultKind::TerminalId,
            TerminalAttach | TerminalReconnect => ResultKind::TerminalOutput,
            DisplayOpen => ResultKind::ViewId,
            DisplayFrames => ResultKind::DisplayFrame,
            AccessibilityTree | AccessibilityQuery => ResultKind::AccessibilityPage,
            AppsInstall => ResultKind::AppId,
            AppsList => ResultKind::AppPage,
            NetworkTunnel | NetworkForward => ResultKind::StreamId,
            LifecycleSnapshot => ResultKind::SnapshotId,
            FilesDelete | FilesMkdir | CommandsCancel | TerminalResize | TerminalClose
            | DisplayClose | InputPointer | InputKeys | InputText | InputGestures
            | AccessibilityAct | AppsLaunch | AppsTerminate | LifecycleStart | LifecycleStop
            | LifecycleRestart | LifecycleRestore => ResultKind::Empty,
            Unknown => return |_| false,
        };
        kind.validator()
    }
}
