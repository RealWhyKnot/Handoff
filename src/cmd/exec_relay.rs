use super::exec::Reply;
use super::exec_describe::describe;
use crate::capabilities::pwsh::normalize_numbers;
use crate::util;
use serde_json::{Map, Value, json};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const MAX_COMMAND_TIMEOUT_MS: u64 = 60 * 60 * 1000;
const LONGEST_POLL: Duration = Duration::from_secs(25);
const REQUEST_GRACE: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const FAST_PENDING_THRESHOLD: Duration = Duration::from_millis(100);
const PENDING_BACKOFF_MIN: Duration = Duration::from_millis(200);
const PENDING_BACKOFF_MAX: Duration = Duration::from_secs(1);
const UNKNOWN_ID: UnknownId = UnknownId {
    pause: Duration::from_secs(1),
    give_up_after: Duration::from_secs(15),
};

#[derive(Clone, Copy)]
pub(super) struct UnknownId {
    pub(super) pause: Duration,
    pub(super) give_up_after: Duration,
}

pub(super) struct Awaited<'call> {
    pub(super) relay: &'call str,
    pub(super) token: &'call str,
    pub(super) kind: &'call str,
    pub(super) command_id: &'call str,
    pub(super) unknown: UnknownId,
}

pub(super) fn client() -> Result<reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            util::install_crypto_provider();
            reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|err| format!("build the HTTP client: {err}"))
        })
        .clone()
}

pub(super) fn session_url(
    relay: &str,
    segments: &[&str],
    query: &[(&str, String)],
) -> Result<String, String> {
    let mut parsed =
        url::Url::parse(relay).map_err(|err| format!("parse the relay address: {err}"))?;
    {
        let mut path = parsed
            .path_segments_mut()
            .map_err(|()| format!("relay URL {relay:?} cannot carry path segments"))?;
        path.pop_if_empty();
        for segment in segments {
            path.push(segment);
        }
    }
    if !query.is_empty() {
        let mut pairs = parsed.query_pairs_mut();
        for (key, value) in query {
            pairs.append_pair(key, value);
        }
    }
    Ok(parsed.to_string())
}

pub(super) fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

pub fn build_exec_payload(
    kind: &str,
    pairs: &[String],
    args_json: &str,
) -> Result<Map<String, Value>, String> {
    let mut payload = Map::new();
    payload.insert("kind".to_string(), json!(kind));

    if !args_json.trim().is_empty() {
        match serde_json::from_str::<Value>(args_json) {
            Ok(Value::Object(parsed)) => {
                for (key, value) in parsed {
                    payload.insert(key, normalize_numbers(value));
                }
            }
            Ok(Value::Null) => {}
            Ok(other) => {
                let kind_name = match other {
                    Value::Array(_) => "a list",
                    Value::String(_) => "text",
                    Value::Number(_) => "a number",
                    _ => "true or false",
                };
                return Err(format!(
                    "--args-json needs a JSON object such as {{\"count\": 4}}, but got {kind_name}"
                ));
            }
            Err(err) => return Err(format!("--args-json isn't valid JSON: {err}")),
        }
    }

    for pair in pairs {
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) if !key.is_empty() => (key, value),
            _ => {
                return Err(format!(
                    "--arg must be key=value, got {}",
                    util::go_quote(pair)
                ));
            }
        };
        let typed = serde_json::from_str::<Value>(value)
            .map_or_else(|_| Value::String(value.to_string()), normalize_numbers);
        payload.insert(key.to_string(), typed);
    }
    Ok(payload)
}

pub(super) fn stamp_command(payload: &mut Map<String, Value>, timeout: Duration) {
    payload
        .entry("id")
        .or_insert_with(|| json!(util::unique_id("c")));
    let millis = u64::try_from(timeout.as_millis())
        .unwrap_or(u64::MAX)
        .min(MAX_COMMAND_TIMEOUT_MS);
    if millis > 0 {
        payload.entry("timeout_ms").or_insert_with(|| json!(millis));
    }
}

#[must_use]
pub fn view_token_from(input: &str) -> String {
    let trimmed = input.trim();
    let without_fragment = trimmed.split('#').next().unwrap_or(trimmed);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    if let Some(index) = without_query.rfind("/v/") {
        return without_query[index + 3..].trim_matches('/').to_string();
    }
    without_query.trim_matches('/').to_string()
}

async fn post_json(
    url: &str,
    payload: &Map<String, Value>,
    deadline: Instant,
) -> Result<(Vec<u8>, u16), String> {
    let body =
        serde_json::to_vec(payload).map_err(|err| format!("encode the request body: {err}"))?;
    let resp = client()?
        .post(url)
        .header("Content-Type", "application/json")
        .body(body)
        .timeout(remaining(deadline))
        .send()
        .await
        .map_err(|err| describe(&err, "Post", url))?;
    let status = resp.status().as_u16();
    let bytes = resp
        .bytes()
        .await
        .map_err(|err| format!("read the relay response: {err}"))?;
    Ok((bytes.to_vec(), status))
}

pub(super) async fn run_command(
    relay: &str,
    token: &str,
    payload: &Map<String, Value>,
    timeout: Duration,
    until: Instant,
) -> Result<(Vec<u8>, u16), String> {
    let run_url = session_url(
        relay,
        &["api", "sessions", token, "run"],
        &[("wait_ms", timeout.as_millis().to_string())],
    )?;
    let (body, status) = post_json(&run_url, payload, until + REQUEST_GRACE).await?;
    match status {
        202 => {
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
            match command_id_in(&body) {
                Some(command_id) => {
                    let target = Awaited {
                        relay,
                        token,
                        kind,
                        command_id: &command_id,
                        unknown: UNKNOWN_ID,
                    };
                    await_result(&target, until).await
                }
                None => Ok((body, status)),
            }
        }
        404 if !names_the_view_token(&body) => queue_and_await(relay, token, payload, until).await,
        _ => Ok((body, status)),
    }
}

fn names_the_view_token(body: &[u8]) -> bool {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(probe)) => probe
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|message| message.contains("view token")),
        _ => false,
    }
}

fn forgotten(command_id: &str, body: &[u8]) -> String {
    if names_the_view_token(body) {
        return format!(
            "the relay no longer knows this session, so the result of {command_id} is lost. \
             The host may have ended the session or the relay may have restarted."
        );
    }
    format!(
        "the relay no longer knows command {command_id}, so its result is lost. \
         The relay may have restarted. Check whether the command ran before running it again."
    )
}

fn command_id_in(body: &[u8]) -> Option<String> {
    let parsed = serde_json::from_slice::<Value>(body).ok()?;
    let command_id = parsed.get("command_id")?.as_str()?;
    (!command_id.is_empty()).then(|| command_id.to_string())
}

async fn queue_and_await(
    relay: &str,
    token: &str,
    payload: &Map<String, Value>,
    until: Instant,
) -> Result<(Vec<u8>, u16), String> {
    let cmd_url = session_url(relay, &["api", "sessions", token, "cmd"], &[])?;
    let (ack_body, ack_status) = post_json(&cmd_url, payload, until + REQUEST_GRACE).await?;
    if ack_status != 200 {
        return Ok((ack_body, ack_status));
    }
    let Some(command_id) = command_id_in(&ack_body) else {
        return Ok((ack_body, ack_status));
    };
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let target = Awaited {
        relay,
        token,
        kind,
        command_id: &command_id,
        unknown: UNKNOWN_ID,
    };
    await_result(&target, until).await
}

pub(super) async fn await_result(
    target: &Awaited<'_>,
    until: Instant,
) -> Result<(Vec<u8>, u16), String> {
    let Awaited {
        relay,
        token,
        kind,
        command_id,
        unknown,
    } = *target;
    let deadline = until + REQUEST_GRACE;
    let http = client()?;
    let mut unknown_since: Option<Instant> = None;
    let mut pending_pause = PENDING_BACKOFF_MIN;

    while Instant::now() < until {
        let wait = remaining(until).min(LONGEST_POLL);
        let url = session_url(
            relay,
            &["api", "sessions", token, "cmd", command_id],
            &[("wait_ms", wait.as_millis().to_string())],
        )?;
        let poll_started = Instant::now();
        let resp = http
            .get(&url)
            .timeout(remaining(deadline))
            .send()
            .await
            .map_err(|err| describe(&err, "Get", &url))?;
        let status = resp.status().as_u16();
        let raw = resp
            .bytes()
            .await
            .map_err(|err| format!("read the result response: {err}"))?
            .to_vec();

        let got: Reply = match serde_json::from_slice::<Value>(&raw) {
            Ok(Value::Object(map)) => map,
            _ => Reply::new(),
        };

        match status {
            200 => {
                unknown_since = None;
                if let Some(Value::Object(inner)) = got.get("payload") {
                    return Ok((reshape_result(inner, kind, command_id), 200));
                }
                if got.get("status") != Some(&json!("pending")) {
                    return Ok((raw, 200));
                }
                if poll_started.elapsed() < FAST_PENDING_THRESHOLD {
                    tokio::time::sleep(remaining(until).min(pending_pause)).await;
                    pending_pause = pending_pause.saturating_mul(2).min(PENDING_BACKOFF_MAX);
                } else {
                    pending_pause = PENDING_BACKOFF_MIN;
                }
            }
            404 => {
                let since = *unknown_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= unknown.give_up_after {
                    tracing::info!(
                        "result lookup gave up id={command_id}: 404 for {:?}",
                        since.elapsed()
                    );
                    return Err(forgotten(command_id, &raw));
                }
                tokio::time::sleep(remaining(until).min(unknown.pause)).await;
            }
            other => return Ok((raw, other)),
        }
    }

    let pending = json!({
        "command_id": command_id,
        "kind": kind,
        "status": "pending",
        "ok": false,
        "result_url": format!("/api/sessions/{token}/cmd/{command_id}"),
    });
    Ok((serde_json::to_vec(&pending).unwrap_or_default(), 202))
}

pub fn reshape_result(inner: &Map<String, Value>, kind: &str, command_id: &str) -> Vec<u8> {
    let ok = inner.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let field = |key: &str| inner.get(key).cloned().unwrap_or(Value::Null);
    let mut out = Map::new();
    out.insert("command_id".into(), json!(command_id));
    out.insert("kind".into(), json!(kind));
    out.insert("ok".into(), json!(ok));
    out.insert("status".into(), json!(if ok { "ok" } else { "error" }));
    out.insert("result".into(), field("result"));
    out.insert("error".into(), field("error"));
    out.insert("elapsed_ms".into(), field("elapsed_ms"));
    for key in ["detail", "clamped", "ignored"] {
        if let Some(value) = inner.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    serde_json::to_vec(&Value::Object(out))
        .unwrap_or_else(|_| br#"{"ok":false,"error":"could not read the relay's result"}"#.to_vec())
}
