#![cfg(windows)]

use std::process::{Command, Stdio};
use std::sync::Arc;

use handoff::capabilities::consent::set_session_ledger;
use handoff::capabilities::{app, evt, proc, ps, reg, sec, startup, storage, task};
use handoff::consent::{Ledger, Prompt};
use handoff::dispatch::{Args, Ctx, Router};
use serde_json::{Value, json};

fn args(value: Value) -> Args {
    serde_json::from_value(value).unwrap_or_default()
}

fn router() -> Router {
    let mut router = Router::new();
    app::register(&mut router);
    evt::register(&mut router);
    proc::register(&mut router);
    ps::register(&mut router);
    reg::register(&mut router);
    sec::register(&mut router);
    startup::register(&mut router);
    storage::register(&mut router);
    task::register(&mut router);
    router
}

#[tokio::test]
async fn read_only_kinds_return_json_and_risky_kinds_obey_consent() {
    let prompt: Prompt =
        Arc::new(|_, _| Box::pin(async { Ok(handoff::consent::Answer::ForGrant) }));
    set_session_ledger(Arc::new(Ledger::new(prompt)));
    let router = router();

    let reads = [
        ("storage.volumes", json!({"drive_letter": "C"})),
        ("startup.list", json!({"limit": 5})),
        ("sec.local-admins", json!({})),
        ("defender.status", json!({})),
        ("update.history", json!({})),
        ("task.list", json!({"limit": 3})),
        ("app.list", json!({"limit": 3})),
        ("evt.providers", json!({"max_results": 3})),
        ("evt.snapshot", json!({"max_events": 3, "since_minutes": 5})),
        ("proc.list", json!({})),
        ("proc.find", json!({"query": "powershell", "limit": 2})),
        ("svc.list", json!({})),
        ("svc.status", json!({"name": "EventLog"})),
        (
            "reg.query",
            json!({
                "hive": "HKLM",
                "key": "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion",
                "value": "ProductName"
            }),
        ),
    ];
    for (kind, item) in reads {
        let out = router.dispatch(Ctx::default(), kind, args(item)).await;
        assert!(out.ok, "{kind}: {}", out.error);
    }

    let out = router
        .dispatch(
            Ctx::default(),
            "ps.exec",
            args(json!({"script": "Write-Output ok"})),
        )
        .await;
    assert!(out.ok, "{}", out.error);
    assert_eq!(out.result["exit_code"], json!(0));
    assert!(out.result["stdout"].as_str().unwrap().contains("ok"));

    let mut child = Command::new("ping")
        .args(["-n", "300", "127.0.0.1"])
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn ping");
    let pid = child.id();
    let out = router
        .dispatch(Ctx::default(), "proc.kill", args(json!({"pid": pid})))
        .await;
    if !out.ok {
        let _ = child.kill();
    }
    assert!(out.ok, "{}", out.error);
    assert_eq!(out.result["pid"], json!(pid));
    assert_eq!(out.result["killed"], json!(true));
    let status = child.wait().expect("wait");
    assert!(!status.success());
}

#[tokio::test]
async fn svc_control_validates_before_asking() {
    let router = router();
    for item in [
        json!({"action": "start"}),
        json!({"name": "Spooler", "action": "obliterate"}),
        json!({"name": "Spooler"}),
    ] {
        let out = router
            .dispatch(Ctx::default(), "svc.control", args(item))
            .await;
        assert!(!out.ok);
    }
}
