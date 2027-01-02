use super::exec_describe::describe_command;
use super::exec_describe::exec_list;
use super::exec_relay::{run_command, stamp_command};
use super::exec_render::print_exec_result;
use super::exec_render::reply_field;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

pub use super::exec_describe::describe_spec;
pub use super::exec_relay::build_exec_payload;
pub use super::exec_relay::reshape_result;
pub use super::exec_relay::view_token_from;
pub use super::exec_render::render_table;
use super::flags::{Def, FlagError, parse_options};
use crate::consent::PROMPT_TIMEOUT;
use crate::console::{self, human_duration, plain_error};
use crate::util;

pub const EXIT_USAGE: i32 = 2;
pub const EXIT_TIMEOUT: i32 = 3;
pub const EXIT_FAILED: i32 = 4;
const RELAY_EXPIRY_GRACE: Duration = Duration::from_secs(20);

const EXEC_FLAGS: [Def; 5] = [
    Def::list("arg", "command argument as key=value (repeatable)"),
    Def::string("args-json", "command arguments as a JSON object", ""),
    Def::duration(
        "timeout",
        "how long the command may run, not counting time spent waiting for approval",
        "1m0s",
    ),
    Def::boolean("list", "list the commands this session accepts"),
    Def::string(
        "describe",
        "show what a command does, its arguments, and whether it changes the computer",
        "",
    ),
];

const USAGE: &str = concat!(
    "usage: handoff exec <view-url-or-token> <kind> [--arg k=v]...\n",
    "       handoff exec --describe <kind>"
);

pub(super) type Reply = Map<String, Value>;

#[must_use]
pub fn exec(args: &[String]) -> i32 {
    let (opts, parsed) = match parse_options("exec", args, &EXEC_FLAGS) {
        Ok(parsed_args) => parsed_args,
        Err(FlagError::Help) => return 0,
        Err(err) => {
            crate::errln!("{err}");
            return EXIT_USAGE;
        }
    };
    let pairs = parsed.list("arg");
    let args_json = parsed.string("args-json");
    let timeout = parsed.duration("timeout");
    let list = parsed.boolean("list");
    let describe_kind = parsed.string("describe");
    let rest = parsed.args;
    if !opts.json {
        console::init();
    }

    if !describe_kind.trim().is_empty() {
        return describe_command(describe_kind.trim());
    }
    if rest.is_empty() {
        crate::errln!("{USAGE}");
        return EXIT_USAGE;
    }
    let token = view_token_from(&rest[0]);

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            crate::errln!("{err}");
            return 1;
        }
    };
    let started = Instant::now();

    if list {
        let deadline = started + timeout + Duration::from_secs(15);
        return runtime.block_on(exec_list(&opts.relay, &token, deadline));
    }
    if rest.len() < 2 {
        crate::errln!("{USAGE}");
        return EXIT_USAGE;
    }

    let mut payload = match build_exec_payload(&rest[1], &pairs, &args_json) {
        Ok(built) => built,
        Err(err) => {
            crate::errln!("{err}");
            return EXIT_USAGE;
        }
    };
    stamp_command(&mut payload, timeout);

    let result = runtime.block_on(run_command(
        &opts.relay,
        &token,
        &payload,
        timeout,
        started + result_wait(timeout),
    ));
    let (body, status) = match result {
        Ok(outcome) => outcome,
        Err(err) => {
            crate::errln!("request failed: {}", plain_error(&err));
            return 1;
        }
    };

    let reply: Reply = match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(map)) => map,
        Ok(Value::Null) => Reply::new(),
        _ => {
            crate::errln!(
                "relay returned {status}: {}",
                String::from_utf8_lossy(&body).trim()
            );
            return 1;
        }
    };

    if opts.json {
        crate::outln!("{}", util::go_pretty_json(&Value::Object(reply.clone())));
    }

    let waited = Duration::from_secs(started.elapsed().as_secs());
    report(status, &reply, opts.json, waited)
}

fn result_wait(timeout: Duration) -> Duration {
    timeout + PROMPT_TIMEOUT + RELAY_EXPIRY_GRACE
}

fn report(status: u16, reply: &Reply, json: bool, waited: Duration) -> i32 {
    match status {
        200 => {
            let ok = reply.get("ok").and_then(Value::as_bool).unwrap_or(false);
            if !json {
                print_exec_result(reply, ok);
            }
            if ok { 0 } else { EXIT_FAILED }
        }
        202 => {
            if !json {
                crate::errln!(
                    "Still running after {}. Fetch the result later at {}",
                    human_duration(waited),
                    reply_field(reply, "result_url")
                );
            }
            EXIT_TIMEOUT
        }
        _ => {
            if !json {
                crate::errln!("relay returned {status}: {}", reply_field(reply, "error"));
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::consent::testing::SessionGuard;
    use crate::cmd::exec_describe::local_specs;
    use crate::cmd::exec_relay::{Awaited, UnknownId, await_result};
    use crate::cmd::exec_render::{argument_warnings, native_exit_note};
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Request {
        method: String,
        path: String,
        body: String,
    }

    type Responder = dyn Fn(&Request) -> (u16, String) + Send + Sync;

    fn serve(responder: Arc<Responder>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let responder = Arc::clone(&responder);
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        let bytes_read = stream.read(&mut chunk).unwrap_or(0);
                        if bytes_read == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..bytes_read]);
                        if let Some(position) =
                            buf.windows(4).position(|window| window == b"\r\n\r\n")
                        {
                            break position + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut first = head.lines().next().unwrap_or("").split_whitespace();
                    let method = first.next().unwrap_or("").to_string();
                    let path = first.next().unwrap_or("").to_string();
                    let length: usize = head
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().ok())?
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + length {
                        let bytes_read = stream.read(&mut chunk).unwrap_or(0);
                        if bytes_read == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..bytes_read]);
                    }
                    let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
                    let (status, body) = responder(&Request { method, path, body });
                    let reply = format!(
                        concat!(
                            "HTTP/1.1 {} X\r\nContent-Type: application/json\r\n",
                            "Content-Length: {}\r\nConnection: close\r\n\r\n{}"
                        ),
                        status,
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(reply.as_bytes());
                });
            }
        });
        format!("http://{addr}")
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(std::string::ToString::to_string).collect()
    }

    fn quiet_env() {
        // SAFETY: every test that touches HANDOFF_CONFIG sets it to the same empty value.
        unsafe { std::env::set_var("HANDOFF_CONFIG", "") };
    }

    #[test]
    fn build_exec_payload_types_values() {
        let payload = build_exec_payload(
            "fs.search",
            &strs(&[
                "limit=50",
                "recursive=true",
                "path=C:\\Temp",
                "pattern=*.log",
            ]),
            "",
        )
        .unwrap();
        assert_eq!(payload["kind"], json!("fs.search"));
        assert_eq!(payload["limit"].as_f64(), Some(50.0));
        assert_eq!(payload["recursive"], json!(true));
        assert_eq!(payload["path"], json!("C:\\Temp"));
        assert_eq!(payload["pattern"], json!("*.log"));
    }

    #[test]
    fn build_exec_payload_merges_args_json() {
        let payload = build_exec_payload(
            "app.list",
            &strs(&["limit=5"]),
            r#"{"name_prefix":"Micro","limit":99}"#,
        )
        .unwrap();
        assert_eq!(payload["name_prefix"], json!("Micro"));
        assert_eq!(payload["limit"].as_f64(), Some(5.0));
    }

    #[test]
    fn build_exec_payload_rejects_bad_input() {
        assert!(build_exec_payload("x", &strs(&["noequals"]), "").is_err());
        assert!(build_exec_payload("x", &strs(&["=v"]), "").is_err());
        assert!(build_exec_payload("x", &[], "[1,2]").is_err());
        assert!(build_exec_payload("x", &[], "{oops").is_err());
    }

    #[test]
    fn build_exec_payload_serializes_whole_numbers_without_a_fraction() {
        let payload = build_exec_payload("x", &strs(&["limit=3.0"]), "").unwrap();
        assert_eq!(serde_json::to_string(&payload["limit"]).unwrap(), "3");
    }

    #[test]
    fn view_token_from_accepts_url_or_token() {
        let cases = [
            ("n1_abc", "n1_abc"),
            ("https://handoff.whyknot.dev/v/n1_abc", "n1_abc"),
            ("https://handoff.whyknot.dev/v/n1_abc/", "n1_abc"),
            ("https://handoff.whyknot.dev/v/n1_abc?tab=log#top", "n1_abc"),
            ("n1_abc?tab=log#top", "n1_abc"),
            ("  n1_abc  ", "n1_abc"),
        ];
        for (input, want) in cases {
            assert_eq!(view_token_from(input), want, "{input:?}");
        }
    }

    #[test]
    fn exec_exit_codes() {
        quiet_env();
        let cases = [
            ("success", 200, r#"{"ok":true,"result":{"a":1}}"#, 0),
            (
                "host reported failure",
                200,
                r#"{"ok":false,"error":"boom"}"#,
                EXIT_FAILED,
            ),
            (
                "still running",
                202,
                r#"{"status":"pending","result_url":"/x"}"#,
                EXIT_TIMEOUT,
            ),
            ("cancelled", 410, r#"{"error":"command cancelled"}"#, 1),
        ];
        for (name, status, body, want) in cases {
            let body = body.to_string();
            let relay = serve(Arc::new(move |_| (status, body.clone())));
            let code = exec(&strs(&[
                "--relay", &relay, "--json", "n1_token", "sys.info",
            ]));
            assert_eq!(code, want, "{name}");
        }
    }

    #[test]
    fn exec_list_prints_allowed_kinds() {
        quiet_env();
        let relay = serve(Arc::new(|req| {
            assert!(req.path.ends_with("/meta"), "{}", req.path);
            (
                200,
                r#"{"ready":true,"allowed_kinds":["sys.info","fs.read"]}"#.into(),
            )
        }));
        assert_eq!(exec(&strs(&["--relay", &relay, "--list", "n1_token"])), 0);
    }

    #[test]
    fn exec_list_fails_when_no_host_is_connected() {
        quiet_env();
        let relay = serve(Arc::new(|_| (200, r#"{"ready":false}"#.into())));
        assert_ne!(exec(&strs(&["--relay", &relay, "--list", "n1_token"])), 0);
    }

    #[test]
    fn exec_requires_a_kind() {
        quiet_env();
        assert_eq!(
            exec(&strs(&["--relay", "https://example.test", "n1_token"])),
            EXIT_USAGE
        );
        assert_eq!(
            exec(&strs(&["--relay", "https://example.test"])),
            EXIT_USAGE
        );
    }

    #[test]
    fn exec_posts_to_run_with_wait_ms() {
        quiet_env();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let (seen2, bodies2) = (Arc::clone(&seen), Arc::clone(&bodies));
        let relay = serve(Arc::new(move |req| {
            seen2
                .lock()
                .unwrap()
                .push(format!("{} {}", req.method, req.path));
            bodies2
                .lock()
                .unwrap()
                .push(serde_json::from_str(&req.body).unwrap());
            (200, r#"{"ok":true,"result":"hi"}"#.into())
        }));
        let code = exec(&strs(&[
            "--relay",
            &relay,
            "--timeout",
            "5s",
            "n1_token",
            "sys.info",
        ]));
        assert_eq!(code, 0);
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["POST /api/sessions/n1_token/run?wait_ms=5000"]
        );
        let posted = bodies.lock().unwrap().remove(0);
        assert_eq!(posted["kind"], json!("sys.info"));
        assert_eq!(posted["timeout_ms"], json!(5000));
        let id = posted["id"].as_str().unwrap();
        assert!(id.starts_with("c_") && id.len() == 18, "{id}");
    }

    #[test]
    fn the_wait_outlasts_the_relays_deadline() {
        let timeout = Duration::from_secs(30);
        let relay_deadline = timeout + PROMPT_TIMEOUT + Duration::from_secs(10);
        assert!(result_wait(timeout) > relay_deadline);
        assert_eq!(result_wait(timeout), Duration::from_secs(170));
    }

    #[test]
    fn stamp_command_keeps_what_the_caller_set() {
        let mut payload = build_exec_payload("ps.exec", &[], "").unwrap();
        stamp_command(&mut payload, Duration::from_hours(5));
        assert_eq!(payload["timeout_ms"], json!(3_600_000));
        assert_ne!(payload["id"], json!(""));

        let mut chosen =
            build_exec_payload("ps.exec", &strs(&["id=mine", "timeout_ms=900"]), "").unwrap();
        stamp_command(&mut chosen, Duration::from_secs(60));
        assert_eq!(chosen["id"], json!("mine"));
        assert_eq!(chosen["timeout_ms"], json!(900));

        let mut unlimited = build_exec_payload("ps.exec", &[], "").unwrap();
        stamp_command(&mut unlimited, Duration::ZERO);
        assert!(!unlimited.contains_key("timeout_ms"));
    }

    #[test]
    fn exec_follows_a_command_that_outlasts_the_run_wait() {
        quiet_env();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let polls = Arc::new(AtomicUsize::new(0));
        let (seen2, polls2) = (Arc::clone(&seen), Arc::clone(&polls));
        let relay = serve(Arc::new(move |req| {
            let path = req.path.split('?').next().unwrap_or("").to_string();
            seen2.lock().unwrap().push(format!("{} {path}", req.method));
            if path.ends_with("/run") {
                return (
                    202,
                    concat!(
                        r#"{"command_id":"c_slow","kind":"ps.exec","status":"pending","ok":false,"#,
                        r#""result_url":"/api/sessions/n1_token/cmd/c_slow"}"#,
                    )
                    .into(),
                );
            }
            if polls2.fetch_add(1, Ordering::SeqCst) == 0 {
                return (
                    200,
                    concat!(
                        r#"{"id":"c_slow","status":"pending","#,
                        r#""result_url":"/api/sessions/n1_token/cmd/c_slow"}"#,
                    )
                    .into(),
                );
            }
            (
                200,
                concat!(
                    r#"{"id":"c_slow","status":"ok","payload":{"id":"c_slow","ok":true,"#,
                    r#""result":"done","ignored":["size"]}}"#,
                )
                .into(),
            )
        }));
        let code = exec(&strs(&["--relay", &relay, "--json", "n1_token", "ps.exec"]));
        assert_eq!(code, 0);
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [
                "POST /api/sessions/n1_token/run",
                "GET /api/sessions/n1_token/cmd/c_slow",
                "GET /api/sessions/n1_token/cmd/c_slow",
            ]
        );
    }

    #[test]
    fn exec_reports_a_command_that_expired_while_waiting() {
        quiet_env();
        let relay = serve(Arc::new(|req| {
            if req.path.split('?').next().unwrap_or("").ends_with("/run") {
                (202, r#"{"command_id":"c_gone","status":"pending"}"#.into())
            } else {
                (410, r#"{"error":"command expired","id":"c_gone"}"#.into())
            }
        }));
        let code = exec(&strs(&["--relay", &relay, "--json", "n1_token", "ps.exec"]));
        assert_eq!(code, 1);
    }

    async fn await_while_unknown(error: &'static str) -> (Result<(Vec<u8>, u16), String>, usize) {
        let polls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&polls);
        let relay = serve(Arc::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            (404, format!(r#"{{"error":"{error}"}}"#))
        }));
        let target = Awaited {
            relay: &relay,
            token: "n1_token",
            kind: "ps.exec",
            command_id: "c_lost",
            unknown: UnknownId {
                pause: Duration::from_millis(10),
                give_up_after: Duration::from_millis(50),
            },
        };
        let result = await_result(&target, Instant::now() + Duration::from_hours(1)).await;
        (result, polls.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn a_command_the_relay_forgot_stops_the_wait() {
        let (result, polls) = await_while_unknown("unknown command id").await;
        let err = result.unwrap_err();
        assert!(
            err.starts_with("the relay no longer knows command c_lost, so its result is lost."),
            "{err}"
        );
        assert!(polls >= 2, "{polls}");
    }

    #[tokio::test]
    async fn a_session_the_relay_forgot_says_so() {
        let (result, _) = await_while_unknown("unknown view token").await;
        let err = result.unwrap_err();
        assert!(
            err.starts_with("the relay no longer knows this session"),
            "{err}"
        );
    }

    #[test]
    fn exec_falls_back_when_relay_has_no_run_endpoint() {
        quiet_env();
        let saw_cmd = Arc::new(AtomicUsize::new(0));
        let saw_result = Arc::new(AtomicUsize::new(0));
        let (command_count, result_count) = (Arc::clone(&saw_cmd), Arc::clone(&saw_result));
        let relay = serve(Arc::new(move |req| {
            let path = req.path.split('?').next().unwrap_or("").to_string();
            if path.ends_with("/run") {
                (404, r#"{"error":"Not Found"}"#.into())
            } else if path.ends_with("/cmd") {
                command_count.fetch_add(1, Ordering::SeqCst);
                (200, r#"{"command_id":"c_fallback"}"#.into())
            } else if path.contains("/cmd/c_fallback") {
                result_count.fetch_add(1, Ordering::SeqCst);
                (
                    200,
                    concat!(
                        r#"{"id":"c_fallback","payload":{"id":"c_fallback","ok":true,"#,
                        r#""result":{"up":1},"elapsed_ms":7}}"#
                    )
                    .into(),
                )
            } else {
                (404, String::new())
            }
        }));
        let code = exec(&strs(&[
            "--relay",
            &relay,
            "--json",
            "n1_token",
            "sys.uptime",
        ]));
        assert_eq!(code, 0);
        assert!(saw_cmd.load(Ordering::SeqCst) > 0 && saw_result.load(Ordering::SeqCst) > 0);
    }

    #[test]
    fn exec_does_not_fall_back_for_an_unknown_session() {
        quiet_env();
        let cmd_calls = Arc::new(AtomicUsize::new(0));
        let command_count = Arc::clone(&cmd_calls);
        let relay = serve(Arc::new(move |req| {
            if req.path.ends_with("/cmd") {
                command_count.fetch_add(1, Ordering::SeqCst);
            }
            (404, r#"{"error":"unknown view token"}"#.into())
        }));
        let code = exec(&strs(&[
            "--relay",
            &relay,
            "--json",
            "n1_token",
            "sys.uptime",
        ]));
        assert_eq!(code, 1);
        assert_eq!(cmd_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn exec_fallback_reports_host_failure() {
        quiet_env();
        let relay = serve(Arc::new(|req| {
            let path = req.path.split('?').next().unwrap_or("");
            if path.ends_with("/run") {
                (404, r#"{"error":"Not Found"}"#.into())
            } else if path.ends_with("/cmd") {
                (200, r#"{"command_id":"c_bad"}"#.into())
            } else {
                (
                    200,
                    r#"{"id":"c_bad","payload":{"id":"c_bad","ok":false,"error":"boom"}}"#.into(),
                )
            }
        }));
        let code = exec(&strs(&["--relay", &relay, "--json", "n1_token", "ps.exec"]));
        assert_eq!(code, EXIT_FAILED);
    }

    #[test]
    fn reshape_result_matches_the_run_envelope() {
        let inner = json!({"ok": false, "error": "boom", "detail": {"a": 1}});
        let out = reshape_result(inner.as_object().unwrap(), "ps.exec", "c1");
        let out: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            out,
            json!({
                "command_id": "c1",
                "kind": "ps.exec",
                "ok": false,
                "status": "error",
                "result": null,
                "error": "boom",
                "elapsed_ms": null,
                "detail": {"a": 1}
            })
        );
    }

    #[test]
    fn reshape_result_keeps_ignored_and_clamped_arguments() {
        let inner = json!({
            "ok": true,
            "result": "pong",
            "elapsed_ms": 12,
            "ignored": ["size"],
            "clamped": [{"param": "count", "from": 500, "to": 100}]
        });
        let out = reshape_result(inner.as_object().unwrap(), "net.ping", "c1");
        let out: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(out["ignored"], json!(["size"]));
        assert_eq!(
            out["clamped"],
            json!([{"param": "count", "from": 500, "to": 100}])
        );
    }

    #[test]
    fn ignored_and_clamped_arguments_are_warned_about() {
        let reply = |extra: Value| {
            let mut reply = json!({"kind": "net.ping", "ok": true});
            reply
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            reply.as_object().unwrap().clone()
        };
        assert_eq!(argument_warnings(&reply(json!({}))), Vec::<String>::new());
        assert_eq!(
            argument_warnings(&reply(json!({
                "ignored": ["size", "ttl"],
                "clamped": [
                    {"param": "count", "from": 500, "to": 100},
                    {"param": "timeout_ms", "from": 1, "to": 100}
                ]
            }))),
            [
                "ignored: size, ttl (net.ping doesn't take these arguments)",
                "clamped: count from 500 to 100 (outside the allowed range)",
                "clamped: timeout_ms from 1 to 100 (outside the allowed range)",
            ]
        );
        assert_eq!(
            argument_warnings(&reply(json!({"ignored": ["size"]}))),
            ["ignored: size (net.ping doesn't take this argument)"]
        );
    }

    #[test]
    fn a_failing_last_program_gets_a_note() {
        let note = |native: Value| {
            let reply = json!({"ok": true, "result": {"exit_code": 0, "native_exit_code": native}});
            native_exit_note(reply.as_object().unwrap())
        };
        assert_eq!(
            note(json!(1)).as_deref(),
            Some("note: the last program or script it called exited with code 1")
        );
        assert_eq!(note(json!(0)), None);
        assert_eq!(note(Value::Null), None);
        assert_eq!(native_exit_note(&Reply::new()), None);
    }

    #[test]
    fn array_results_print_as_a_table() {
        console::set_color(false);
        let table = render_table(&json!([
            {"Name": "explorer.exe", "Id": 4120},
            {"Name": "svchost.exe", "Id": 900, "Extra": true}
        ]))
        .unwrap();
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines[0], "Id    Name          Extra");
        assert_eq!(lines[2], "4120  explorer.exe");
        assert_eq!(lines[3], "900   svchost.exe   true");
    }

    #[test]
    fn objects_with_one_list_print_their_fields_then_a_table() {
        console::set_color(false);
        let table = render_table(&json!({
            "count": 1,
            "entries": [{"name": "a.txt", "size": 5}]
        }))
        .unwrap();
        assert_eq!(
            table,
            "count    1\n\nentries:\nname   size\n-----  ----\na.txt  5"
        );
        assert!(render_table(&json!({"a": 1})).is_none());
        assert!(render_table(&json!("text")).is_none());
        assert!(render_table(&json!([])).is_none());
    }

    #[test]
    fn describe_says_whether_a_command_changes_the_computer() {
        let _guard = SessionGuard::new();
        console::set_color(false);
        let specs = local_specs();
        let delete = specs.iter().find(|spec| spec.kind == "fs.delete").unwrap();
        let text = describe_spec(delete);
        assert!(text.contains("This changes the computer."), "{text}");
        assert!(text.contains("for the next 15 minutes"), "{text}");
        assert!(text.contains("path"), "{text}");
        let cpu = specs.iter().find(|spec| spec.kind == "hw.cpu").unwrap();
        let text = describe_spec(cpu);
        assert!(text.contains("This only reads information."), "{text}");
        assert!(text.contains("It takes no arguments."), "{text}");
    }

    #[test]
    fn describe_flag_needs_no_session() {
        let _guard = SessionGuard::new();
        quiet_env();
        assert_eq!(exec(&strs(&["--describe", "hw.cpu"])), 0);
        assert_eq!(exec(&strs(&["--describe", "hw.nothing"])), EXIT_USAGE);
    }

    #[test]
    fn unreachable_relay_is_a_request_failure() {
        quiet_env();
        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let relay = format!("http://127.0.0.1:{port}");
        assert_eq!(exec(&strs(&["--relay", &relay, "n1_token", "sys.info"])), 1);
    }

    #[tokio::test]
    async fn await_result_backs_off_on_immediate_pending_responses() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"status":"pending"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let relay = format!("http://{addr}");
        let target = Awaited {
            relay: &relay,
            token: "n1_tok",
            kind: "sys.info",
            command_id: "c_pend",
            unknown: UnknownId {
                pause: Duration::from_millis(50),
                give_up_after: Duration::from_secs(1),
            },
        };
        let (_, status) = await_result(&target, Instant::now() + Duration::from_millis(450))
            .await
            .unwrap();
        assert_eq!(status, 202);
        let total_hits = hits.load(Ordering::SeqCst);
        assert!(
            total_hits <= 5,
            "tight loop hit server {total_hits} times in 450ms"
        );
        server.abort();
    }

    #[tokio::test]
    async fn run_command_does_not_follow_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let resp = concat!(
                "HTTP/1.1 302 Found\r\n",
                "Location: https://evil.example/steal\r\n",
                "Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let relay = format!("http://{addr}");
        let payload = build_exec_payload("sys.info", &[], "").unwrap();
        let (_, status) = run_command(
            &relay,
            "n1_tok",
            &payload,
            Duration::from_secs(2),
            Instant::now() + Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(status, 302);
        server.abort();
    }
}
