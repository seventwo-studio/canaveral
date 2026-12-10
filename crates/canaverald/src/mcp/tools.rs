use super::client::{Client, Problem, Target};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Map, Value};
use std::time::Duration;
use tokio::time::{sleep, timeout, Instant};
use uuid::Uuid;

const MAX_FILE_BYTES: u64 = 8 * 1024;
const MAX_WAIT_MS: u64 = 30_000;
const MAX_TEXT: u64 = 4096;
const MAX_NUMBER: u64 = 9_007_199_254_740_991;
const POLL: Duration = Duration::from_millis(250);
const TARGET_LABEL: &str = "Untrusted target output";

fn integer(min: u64, max: u64) -> Value {
    json!({"type":"integer","minimum":min,"maximum":max})
}

fn string(min: u64, max: u64) -> Value {
    json!({"type":"string","minLength":min,"maxLength":max})
}

fn array(items: Value, limit: u64) -> Value {
    json!({"type":"array","maxItems":limit,"items":items})
}

fn choices(values: &[&str]) -> Value {
    json!({"type":"string","enum":values})
}

fn object(fields: &[(&str, Value, bool)]) -> Value {
    let properties: Map<String, Value> = fields
        .iter()
        .map(|(name, schema, _)| ((*name).into(), schema.clone()))
        .collect();
    let required: Vec<_> = fields
        .iter()
        .filter(|(_, _, required)| *required)
        .map(|(name, _, _)| name)
        .collect();
    json!({"type":"object","additionalProperties":false,"properties":properties,"required":required})
}

fn id() -> Value {
    json!({"type":"string","minLength":36,"maxLength":36,"format":"uuid"})
}

fn tool(name: &str, description: &str, fields: &[(&str, Value, bool)]) -> Value {
    json!({"name":name,"description":description,"inputSchema":object(fields)})
}

fn target_tool(
    name: &str,
    description: &str,
    fields: &[(&str, Value, bool)],
    mutating: bool,
) -> Value {
    let mut scoped = vec![
        ("requestId", id(), true),
        ("leaseId", id(), true),
        ("channel", id(), true),
    ];
    if mutating {
        scoped.push(("operationId", id(), true));
        if !name.starts_with("lifecycle_") {
            scoped.push(("mutation", integer(1, MAX_NUMBER - 1), true));
        }
    }
    scoped.extend_from_slice(fields);
    tool(name, description, &scoped)
}

pub(super) fn list() -> &'static [Value] {
    use std::sync::OnceLock;
    static TOOLS: OnceLock<Vec<Value>> = OnceLock::new();
    TOOLS.get_or_init(build_list)
}

fn build_list() -> Vec<Value> {
    let path = || ("path", string(1, MAX_TEXT), true);
    let cursor = || ("cursor", string(1, MAX_TEXT), false);
    let limit = |max| ("limit", integer(1, max), true);
    let boolean = || json!({"type":"boolean"});
    let generation = || ("generation", integer(1, MAX_NUMBER), true);
    let request_id = || ("requestId", id(), true);
    let operation = || ("operationId", id(), true);
    vec![
        tool(
            "environment_request",
            "Submit an ephemeral environment request.",
            &[
                request_id(),
                operation(),
                (
                    "kind",
                    choices(&[
                        "linux_sandbox",
                        "desktop",
                        "mobile_device",
                        "browser_session",
                    ]),
                    true,
                ),
                ("image", string(1, 512), true),
                ("imageSource", choices(&["installation", "registry"]), true),
                ("architecture", string(1, 64), true),
                (
                    "workloadKind",
                    choices(&["general", "macos_guest", "ios_simulator"]),
                    true,
                ),
                (
                    "resources",
                    object(
                        &[
                            "cpuMillicores",
                            "memoryBytes",
                            "diskBytes",
                            "gpuMemoryBytes",
                        ]
                        .map(|field| (field, integer(0, MAX_NUMBER), true)),
                    ),
                    true,
                ),
                ("durationSeconds", integer(1, u32::MAX.into()), true),
                (
                    "access",
                    json!({"type":"array","items":choices(&["internet","project_services","tunnel"]),"maxItems":3,"uniqueItems":true}),
                    true,
                ),
                ("priority", integer(0, 7), true),
                ("preemptible", boolean(), true),
                ("queueTtlSeconds", integer(1, 86_400), false),
            ],
        ),
        tool(
            "environment_status",
            "Read an environment request.",
            &[request_id()],
        ),
        tool(
            "environment_wait",
            "Wait for ready or a terminal state, up to 30 seconds.",
            &[request_id(), ("timeoutMs", integer(1, MAX_WAIT_MS), true)],
        ),
        tool(
            "environment_renew",
            "Extend an environment lease.",
            &[
                request_id(),
                operation(),
                generation(),
                ("ttlSeconds", integer(1, 86_400), true),
            ],
        ),
        tool(
            "environment_release",
            "Release an environment lease.",
            &[request_id(), operation(), generation()],
        ),
        tool(
            "environment_cancel",
            "Cancel a waiting request.",
            &[request_id(), operation(), generation()],
        ),
        tool(
            "environment_list",
            "List requests visible in the configured project.",
            &[cursor(), ("limit", integer(1, 50), false)],
        ),
        tool(
            "capabilities_list",
            "Discover the lease channel, advertised operations and limits.",
            &[request_id(), ("leaseId", id(), true)],
        ),
        target_tool(
            "files_list",
            "List files at a target path.",
            &[("path", string(0, MAX_TEXT), true), cursor(), limit(200)],
            false,
        ),
        target_tool("files_stat", "Read target file metadata.", &[path()], false),
        target_tool(
            "files_read",
            "Read up to 8192 bytes at an offset. Binary data is base64.",
            &[
                path(),
                ("offset", integer(0, MAX_NUMBER), true),
                limit(MAX_FILE_BYTES),
            ],
            false,
        ),
        target_tool(
            "files_write",
            "Write up to 8192 decoded bytes to a target file.",
            &[
                path(),
                ("data", string(0, MAX_FILE_BYTES.div_ceil(3) * 4), true),
                ("replace", boolean(), true),
                ("mode", integer(0, 0o777), true),
            ],
            true,
        ),
        target_tool("files_delete", "Delete a target file.", &[path()], true),
        target_tool(
            "commands_run",
            "Run a program on the lease and return its command ID. Optionally wait for a result.",
            &[
                ("program", string(1, MAX_TEXT), true),
                ("args", array(string(0, MAX_TEXT), 64), true),
                (
                    "env",
                    json!({"type":"object","maxProperties":32,"propertyNames":string(1,128),"additionalProperties":string(0,MAX_TEXT)}),
                    true,
                ),
                ("cwd", string(0, MAX_TEXT), true),
                ("stdin", string(0, MAX_FILE_BYTES.div_ceil(3) * 4), true),
                ("timeout_ms", integer(1, 300_000), true),
                ("waitMs", integer(1, MAX_WAIT_MS), false),
            ],
            true,
        ),
        target_tool(
            "commands_inspect",
            "Read a command result from byte offsets.",
            &[
                ("command", integer(1, MAX_NUMBER), true),
                ("stdout", integer(0, MAX_NUMBER), true),
                ("stderr", integer(0, MAX_NUMBER), true),
            ],
            false,
        ),
        target_tool(
            "commands_cancel",
            "Cancel a target command.",
            &[("command", integer(1, MAX_NUMBER), true)],
            true,
        ),
        target_tool(
            "display_screenshot",
            "Open one view, capture a PNG, then close it. Reserves this mutation and the next.",
            &[],
            true,
        ),
        target_tool(
            "input_pointer",
            "Send pointer coordinates and buttons.",
            &[
                ("x", integer(0, 1280), true),
                ("y", integer(0, 1024), true),
                ("buttons", integer(0, 255), true),
            ],
            true,
        ),
        target_tool(
            "input_keys",
            "Press or release named keys.",
            &[
                ("codes", array(string(1, 64), 32), true),
                ("pressed", boolean(), true),
            ],
            true,
        ),
        target_tool(
            "input_text",
            "Send text to the target.",
            &[("text", string(1, MAX_TEXT), true)],
            true,
        ),
        target_tool("lifecycle_start", "Start the target.", &[], true),
        target_tool("lifecycle_stop", "Stop the target.", &[], true),
        target_tool("lifecycle_restart", "Restart the target.", &[], true),
    ]
}

fn valid(schema: &Value, value: &Value) -> bool {
    if let Some(choices) = schema["enum"].as_array() {
        return choices.contains(value);
    }
    match schema["type"].as_str() {
        Some("boolean") => value.is_boolean(),
        Some("integer") => value.as_u64().is_some_and(|number| {
            (schema["minimum"].as_u64().unwrap()..=schema["maximum"].as_u64().unwrap())
                .contains(&number)
        }),
        Some("string") => value.as_str().is_some_and(|text| {
            (schema["minLength"].as_u64().unwrap_or(0)..=schema["maxLength"].as_u64().unwrap())
                .contains(&(text.len() as u64))
                && (schema["format"] != "uuid" || Uuid::parse_str(text).is_ok())
        }),
        Some("array") => value.as_array().is_some_and(|items| {
            items.len() as u64 <= schema["maxItems"].as_u64().unwrap()
                && items.iter().all(|item| valid(&schema["items"], item))
                && (schema["uniqueItems"] != true
                    || items
                        .iter()
                        .enumerate()
                        .all(|(index, item)| !items[..index].contains(item)))
        }),
        Some("object") => value.as_object().is_some_and(|fields| {
            if let Some(properties) = schema["properties"].as_object() {
                schema["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|key| fields.contains_key(key.as_str().unwrap()))
                    && fields.iter().all(|(key, value)| {
                        properties
                            .get(key)
                            .is_some_and(|schema| valid(schema, value))
                    })
            } else {
                fields.len() as u64 <= schema["maxProperties"].as_u64().unwrap()
                    && fields.iter().all(|(key, value)| {
                        valid(&schema["propertyNames"], &json!(key))
                            && valid(&schema["additionalProperties"], value)
                    })
            }
        }),
        _ => false,
    }
}

type ToolValue = Result<Value, Problem>;

fn tool_success(data: Value, target: bool) -> Value {
    let text = if target {
        format!("{TARGET_LABEL}\n{data}")
    } else {
        data.to_string()
    };
    json!({"content":[{"type":"text","text":text}],"structuredContent":
        if target {json!({"source":TARGET_LABEL,"value":data})} else {json!({"value":data})}})
}

fn tool_error(error: Problem) -> Value {
    let mut details = json!({"code":error.code});
    for (field, value) in [
        ("status", json!(error.status)),
        ("operationId", json!(error.operation_id)),
        ("apiCode", json!(error.api_code)),
        ("retryAfter", json!(error.retry_after)),
    ] {
        if !value.is_null() {
            details[field] = value;
        }
    }
    json!({"isError":true,"content":[{"type":"text","text":details.to_string()}],"structuredContent":details})
}

pub(super) async fn call(client: &Client, params: Value) -> Result<Value, (i32, &'static str)> {
    let name = params["name"]
        .as_str()
        .ok_or((-32602, "Invalid tool name"))?;
    let definition = list()
        .iter()
        .find(|tool| tool["name"] == name)
        .ok_or((-32602, "Unknown tool"))?;
    let args = params["arguments"]
        .as_object()
        .ok_or((-32602, "Invalid tool arguments"))?;
    if params.as_object().is_none_or(|fields| {
        fields
            .keys()
            .any(|key| !matches!(key.as_str(), "name" | "arguments" | "_meta"))
    }) || !valid(&definition["inputSchema"], &params["arguments"])
    {
        return Err((-32602, "Invalid tool arguments"));
    }
    let outcome = if name.starts_with("environment_") {
        environment(client, name, args.clone()).await.map(|value| {
            if name == "environment_request" && value["state"] == "refused" {
                let code = value["refusal"].as_str().unwrap_or("api_error");
                let mut error = tool_error(Problem::local(code));
                error["structuredContent"]["value"] = value;
                error
            } else {
                tool_success(value, false)
            }
        })
    } else {
        capability(client, name, args.clone()).await
    };
    Ok(outcome.unwrap_or_else(tool_error))
}

fn take_id(args: &mut Map<String, Value>, key: &str) -> Option<Uuid> {
    args.remove(key)
        .and_then(|value| Uuid::parse_str(value.as_str()?).ok())
}

async fn environment(client: &Client, name: &str, mut args: Map<String, Value>) -> ToolValue {
    if name == "environment_list" {
        let query: Vec<_> = args
            .iter()
            .map(|(key, value)| {
                (
                    key.clone(),
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned),
                )
            })
            .collect();
        return client.project("", None, None, &query).await;
    }
    let request = take_id(&mut args, "requestId").expect("validated request ID");
    let operation = take_id(&mut args, "operationId");
    let path = format!("/{request}");
    match name {
        "environment_status" => client.project(&path, None, None, &[]).await,
        "environment_wait" => {
            let time = Duration::from_millis(args["timeoutMs"].as_u64().unwrap());
            timeout(time, async {
                loop {
                    let state = client.project(&path, None, None, &[]).await?;
                    match state["state"].as_str() {
                        Some("waiting" | "admitted") => sleep(POLL).await,
                        Some(_) => return Ok(state),
                        None => return Err(Problem::local("invalid_api_response")),
                    }
                }
            })
            .await
            .unwrap_or_else(|_| Err(Problem::local("wait_timeout")))
        }
        "environment_request" => {
            client
                .project(&path, operation, Some(&Value::Object(args)), &[])
                .await
        }
        "environment_renew" => {
            client
                .project(
                    &format!("{path}/renew"),
                    operation,
                    Some(&Value::Object(args)),
                    &[],
                )
                .await
        }
        "environment_release" => {
            let released = client
                .project(
                    &format!("{path}/release"),
                    operation,
                    Some(&Value::Object(args)),
                    &[],
                )
                .await?;
            client.forget(request).await;
            Ok(released)
        }
        "environment_cancel" => {
            client
                .project(
                    &format!("{path}/cancel"),
                    operation,
                    Some(&Value::Object(args)),
                    &[],
                )
                .await
        }
        _ => unreachable!("tool dispatch and schema are paired"),
    }
}

async fn capability(client: &Client, name: &str, mut args: Map<String, Value>) -> ToolValue {
    let request = take_id(&mut args, "requestId").expect("validated request ID");
    let lease = take_id(&mut args, "leaseId").expect("validated lease ID");
    let channel = take_id(&mut args, "channel");
    let id = take_id(&mut args, "operationId");
    let mutation = args.remove("mutation").and_then(|value| value.as_u64());
    let wait = args.remove("waitMs").and_then(|value| value.as_u64());
    let read_limit = args.get("limit").and_then(Value::as_u64);
    for key in ["data", "stdin"] {
        if let Some(data) = args.get(key).and_then(Value::as_str) {
            let decoded = STANDARD
                .decode(data)
                .map_err(|_| Problem::local("invalid_request"))?;
            if decoded.len() > MAX_FILE_BYTES as usize {
                return Err(Problem::local("limit_exceeded"));
            }
        }
    }
    let target = client.target(request, lease).await?;
    if name == "capabilities_list" {
        return Ok(tool_success(target.advertisement().await?, false));
    }
    let channel = channel.expect("validated channel");
    let (capability, action) = name.split_once('_').expect("capability tool name");
    let operation = format!("{capability}.{action}");
    let mut data = match name {
        "commands_inspect" => target.inspect(channel, Value::Object(args)).await?,
        "display_screenshot" => return screenshot(&target, channel, mutation.unwrap(), id).await,
        _ => {
            target
                .invoke(channel, &operation, mutation, Value::Object(args), id)
                .await?
        }
    };
    match name {
        "files_read" => {
            data = byte_range(
                &data,
                read_limit.expect("validated read limit") as usize,
                false,
            )?
        }
        "commands_run" => {
            if let Some(ms) = wait {
                let command = data["command"]
                    .as_u64()
                    .ok_or_else(|| Problem::local("invalid_api_response"))?;
                match command_wait(&target, channel, command, ms).await {
                    Ok(Some(value)) => data["result"] = value,
                    Ok(None) => {}
                    Err(error) => data["inspectionError"] = json!(error.code),
                }
            }
        }
        "commands_inspect" => command_output(&mut data)?,
        _ => {}
    }
    clean_json(&mut data);
    Ok(tool_success(data, true))
}

async fn command_wait(
    target: &Target<'_>,
    channel: Uuid,
    command: u64,
    ms: u64,
) -> Result<Option<Value>, Problem> {
    let until = Instant::now() + Duration::from_millis(ms);
    let waiting = async {
        loop {
            let mut result = target
                .inspect(channel, json!({"command":command,"stdout":0,"stderr":0}))
                .await?;
            if result["state"] != "running" {
                command_output(&mut result)?;
                return Ok(Some(result));
            }
            sleep(POLL).await;
        }
    };
    timeout(until.saturating_duration_since(Instant::now()), waiting)
        .await
        .unwrap_or(Ok(None))
}

fn command_output(result: &mut Value) -> Result<(), Problem> {
    for stream in ["stdout", "stderr"] {
        result[stream] = byte_range(&result[stream], MAX_FILE_BYTES as usize, true)?;
    }
    Ok(())
}

async fn screenshot(
    target: &Target<'_>,
    channel: Uuid,
    mutation: u64,
    id: Option<Uuid>,
) -> ToolValue {
    let open = target
        .invoke(
            channel,
            "display.open",
            Some(mutation),
            json!({"max_width":1280,"max_height":1024}),
            id,
        )
        .await?;
    let view = open["view"]
        .as_u64()
        .filter(|view| *view != 0)
        .ok_or_else(|| Problem::local("invalid_api_response"))?;
    let image = target.screenshot(channel, view).await;
    let close = target
        .invoke(
            channel,
            "display.close",
            Some(mutation + 1),
            json!({"view":view}),
            id,
        )
        .await;
    let image = image?;
    close?;
    if contains_credential(&image) {
        return Err(Problem::local("credential_in_target_output"));
    }
    Ok(json!({"content":[{"type":"text","text":TARGET_LABEL},
        {"type":"image","data":STANDARD.encode(&image),"mimeType":"image/png"}]}))
}

fn contains_credential(data: &[u8]) -> bool {
    [b"cnv_key_".as_slice(), b"cnv_lease_", b"cnv_session_"]
        .iter()
        .any(|prefix| data.windows(prefix.len()).any(|part| part == *prefix))
}

fn byte_range(data: &Value, limit: usize, page: bool) -> ToolValue {
    let encoded = data["data"]
        .as_str()
        .ok_or_else(|| Problem::local("invalid_api_response"))?;
    if !page && encoded.len() > limit.div_ceil(3) * 4 {
        return Err(Problem::local("result_limit_exceeded"));
    }
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| Problem::local("invalid_api_response"))?;
    if !page && bytes.len() > limit {
        return Err(Problem::local("result_limit_exceeded"));
    }
    if contains_credential(&bytes) {
        return Err(Problem::local("credential_in_target_output"));
    }
    let available = bytes.len().min(limit);
    let offset = data["offset"]
        .as_u64()
        .ok_or_else(|| Problem::local("invalid_api_response"))?;
    let eof = data["eof"]
        .as_bool()
        .ok_or_else(|| Problem::local("invalid_api_response"))?;
    let (encoding, content, size) = match std::str::from_utf8(&bytes) {
        Ok(text) if !text.contains('\0') => {
            let text = &text[..text.floor_char_boundary(available)];
            ("text", strip_controls(text), text.len())
        }
        _ => ("base64", STANDARD.encode(&bytes[..available]), available),
    };
    Ok(json!({
        "offset":offset,"eof":eof && size == bytes.len(),"size":size,"encoding":encoding,"data":content
    }))
}

fn clean_json(value: &mut Value) {
    match value {
        Value::String(text) => *text = strip_controls(text),
        Value::Array(values) => values.iter_mut().for_each(clean_json),
        Value::Object(fields) => {
            for (key, mut value) in std::mem::take(fields) {
                clean_json(&mut value);
                fields.insert(strip_controls(&key), value);
            }
        }
        _ => {}
    }
}

fn strip_controls(input: &str) -> String {
    let mut output = String::new();
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        let sequence = if c == '\u{1b}' {
            chars.next().unwrap_or('\0')
        } else {
            c
        };
        match sequence {
            '[' if c == '\u{1b}' => {
                consume_csi(&mut chars);
            }
            '\u{9b}' => consume_csi(&mut chars),
            ']' | 'P' | 'X' | '^' | '_' if c == '\u{1b}' => consume_string(&mut chars),
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => consume_string(&mut chars),
            _ if c == '\u{1b}' => {
                if (' '..='/').contains(&sequence) {
                    while chars.next_if(|next| (' '..='/').contains(next)).is_some() {}
                    chars.next_if(|next| ('0'..='~').contains(next));
                }
            }
            _ if !c.is_control() || matches!(c, '\n' | '\t') => output.push(c),
            _ => {}
        }
    }
    output
}

fn consume_csi(chars: &mut impl Iterator<Item = char>) {
    for c in chars {
        if ('@'..='~').contains(&c) {
            break;
        }
    }
}

fn consume_string(chars: &mut std::iter::Peekable<impl Iterator<Item = char>>) {
    while let Some(c) = chars.next() {
        if matches!(c, '\u{7}' | '\u{9c}') || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
            break;
        }
    }
}
