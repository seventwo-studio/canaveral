use super::{Api, Failure};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use uuid::Uuid;

mod client;
mod tools;

const MODERN: &str = "2026-07-28";
const LEGACY: &str = "2025-11-25";
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPS_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";
const MAX_MESSAGE_BYTES: usize = 256 * 1024;
const MAX_CALLS: usize = 8;

#[derive(clap::Args)]
pub(super) struct Options {
    #[arg(long, env = "CANAVERAL_MCP_ORGANISATION")]
    organisation: Uuid,
    #[arg(long, env = "CANAVERAL_MCP_PROJECT")]
    project: Uuid,
}

fn server_info() -> Value {
    json!({"name":"canaveral","version":env!("CARGO_PKG_VERSION")})
}

#[derive(Clone, Copy, PartialEq)]
enum Legacy {
    New,
    Initializing,
    Ready,
}

enum Message {
    Request(Value),
    ParseError,
}

fn read_messages(mut input: impl BufRead, mut submit: impl FnMut(Message) -> bool) {
    let mut line = Vec::new();
    let mut overflow = false;
    while let Ok(bytes) = input.fill_buf() {
        if bytes.is_empty() {
            if overflow || !line.is_empty() {
                submit(Message::ParseError);
            }
            break;
        }
        let count = bytes.iter().position(|byte| *byte == b'\n');
        let used = count.map_or(bytes.len(), |index| index + 1);
        if !overflow && line.len() + count.unwrap_or(used) <= MAX_MESSAGE_BYTES {
            line.extend_from_slice(&bytes[..count.unwrap_or(used)]);
        } else {
            overflow = true;
        }
        input.consume(used);
        if count.is_some() {
            let item = if overflow {
                Message::ParseError
            } else {
                serde_json::from_slice(&line).map_or(Message::ParseError, Message::Request)
            };
            if !submit(item) {
                break;
            }
            line.clear();
            overflow = false;
        }
    }
}

fn write_reply(out: &mut impl Write, mut reply: Value) -> std::io::Result<()> {
    client::redact(&mut reply);
    serde_json::to_writer(&mut *out, &reply)?;
    out.write_all(b"\n")?;
    out.flush()
}

fn result(id: Value, mut value: Value, modern: bool) -> Value {
    if modern {
        value["_meta"] = json!({(INFO_KEY):server_info(), (VERSION_KEY):MODERN});
    }
    json!({"jsonrpc":"2.0","id":id,"result":value})
}

fn error(id: Value, code: i32, message: &'static str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

pub(super) async fn run(api: Api, options: Options) -> Result<(), Failure> {
    let client = Arc::new(client::Client::new(api, options)?);
    let (sender, receiver) = mpsc::channel(MAX_CALLS);
    std::thread::Builder::new()
        .name("mcp-stdin".into())
        .spawn(move || {
            read_messages(std::io::stdin().lock(), |item| {
                sender.blocking_send(item).is_ok()
            });
        })
        .map_err(|_| crate::local("could not read MCP standard input"))?;
    serve(receiver, std::io::stdout().lock(), client)
        .await
        .map_err(|_| crate::local("could not write MCP standard output"))
}

async fn serve(
    mut input: mpsc::Receiver<Message>,
    mut out: impl Write,
    client: Arc<client::Client>,
) -> std::io::Result<()> {
    let mut legacy = Legacy::New;
    let mut modern_started = false;
    let mut calls = JoinSet::new();
    let mut pending: HashMap<Value, (tokio::task::AbortHandle, bool)> = HashMap::new();
    loop {
        tokio::select! {
            item = input.recv() => {
                match item {
                    None => break,
                    Some(Message::ParseError) => write_reply(&mut out, error(Value::Null, -32700, "Parse error"))?,
                    Some(Message::Request(request)) => {
                        let outcome = dispatch(request, &mut legacy, &mut modern_started);
                        match outcome {
                            Dispatch::Reply(reply) => write_reply(&mut out, reply)?,
                            Dispatch::Cancel(id) => {
                                if let Some((task, cancelled)) = pending.get_mut(&id) {
                                    *cancelled = true;
                                    task.abort();
                                }
                            }
                            Dispatch::Ignore => {}
                            Dispatch::Call { id, params, modern } => {
                                if pending.contains_key(&id) {
                                    write_reply(&mut out, error(Value::Null, -32600, "Request ID already in progress"))?;
                                    continue;
                                }
                                if pending.len() == MAX_CALLS {
                                    write_reply(&mut out, error(id, -32000, "Too many calls in progress"))?;
                                    continue;
                                }
                                let client = Arc::clone(&client);
                                let task = calls.spawn(async move { (modern, tools::call(&client, params).await) });
                                pending.insert(id, (task, false));
                            }
                        }
                    }
                }
            }
            Some(done) = calls.join_next_with_id(), if !calls.is_empty() => {
                let task = match &done { Ok((task, _)) => *task, Err(error) => error.id() };
                let id = pending.iter().find(|(_, (handle, _))| handle.id() == task).map(|(id, _)| id.clone());
                if let Some(id) = id {
                    let (_, cancelled) = pending.remove(&id).expect("pending task");
                    if cancelled { continue; }
                    match done {
                        Ok((_, (modern, reply))) => write_reply(&mut out, match reply {
                            Ok(value) => result(id, value, modern),
                            Err((code, message)) => error(id, code, message),
                        })?,
                        Err(failure) if !failure.is_cancelled() => write_reply(&mut out, error(id, -32603, "Internal error"))?,
                        Err(_) => {}
                    }
                }
            }
        }
    }
    calls.shutdown().await;
    Ok(())
}

enum Dispatch {
    Ignore,
    Reply(Value),
    Cancel(Value),
    Call {
        id: Value,
        params: Value,
        modern: bool,
    },
}

fn request_id(id: &Value) -> bool {
    id.as_u64().is_some() || id.as_i64().is_some() || id.as_str().is_some_and(|id| id.len() <= 128)
}

fn dispatch(request: Value, legacy: &mut Legacy, modern_started: &mut bool) -> Dispatch {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = request["method"]
        .as_str()
        .filter(|_| request["jsonrpc"] == "2.0")
    else {
        return Dispatch::Reply(error(Value::Null, -32600, "Invalid request"));
    };
    let params = &request["params"];
    if request.get("id").is_none() {
        return match method {
            "notifications/initialized" if *legacy == Legacy::Initializing => {
                *legacy = Legacy::Ready;
                Dispatch::Ignore
            }
            "notifications/cancelled" if request_id(&params["requestId"]) => {
                Dispatch::Cancel(params["requestId"].clone())
            }
            _ => Dispatch::Ignore,
        };
    }
    if !request_id(&id) {
        return Dispatch::Reply(error(Value::Null, -32600, "Invalid request ID"));
    }
    let declared = params["_meta"][VERSION_KEY].as_str();
    let modern = declared.is_some();
    if let Some(version) = declared.filter(|version| *version != MODERN) {
        let mut reply = error(id, -32022, "Unsupported protocol version");
        // Valid revision strings are short dates. Do not reflect arbitrary input.
        reply["error"]["data"] = json!({
            "supported":[MODERN, LEGACY],
            "requested":if version.len()==10 && version.bytes().all(|c| c.is_ascii_digit() || c==b'-') {version} else {"unknown"}
        });
        return Dispatch::Reply(reply);
    }
    if (modern || method == "server/discover")
        && (!modern || !params["_meta"][CAPS_KEY].is_object())
    {
        return Dispatch::Reply(error(id, -32602, "Missing protocol metadata"));
    }
    if method == "server/discover" {
        return Dispatch::Reply(result(
            id,
            json!({
                "supportedVersions":[MODERN, LEGACY], "capabilities":{"tools":{}},
                "ttlMs":0, "cacheScope":"private"
            }),
            true,
        ));
    }
    if method == "initialize" && !modern && !*modern_started && *legacy == Legacy::New {
        if !params["protocolVersion"].is_string()
            || !params["clientInfo"].is_object()
            || !params["capabilities"].is_object()
        {
            return Dispatch::Reply(error(id, -32602, "Invalid initialization parameters"));
        }
        *legacy = Legacy::Initializing;
        return Dispatch::Reply(result(
            id,
            json!({
                "protocolVersion":LEGACY, "capabilities":{"tools":{}}, "serverInfo":server_info()
            }),
            false,
        ));
    }
    if method == "ping" && !modern {
        return Dispatch::Reply(result(id, json!({}), false));
    }
    if modern {
        *modern_started = true;
    } else if *legacy != Legacy::Ready {
        return Dispatch::Reply(error(id, -32002, "Server not initialized"));
    }
    match method {
        "tools/list" => {
            let mut list = json!({"tools":tools::list()});
            if modern {
                list["ttlMs"] = json!(0);
                list["cacheScope"] = json!("private");
            }
            Dispatch::Reply(result(id, list, modern))
        }
        "tools/call" => Dispatch::Call {
            id,
            params: params.clone(),
            modern,
        },
        _ => Dispatch::Reply(error(id, -32601, "Method not found")),
    }
}
