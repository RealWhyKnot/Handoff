use std::ffi::OsString;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use handoff::cmd::update::{fetch_manifest_quick, part_exe_path, staged_exe_path};
use handoff::update_dialog::{RestartImpact, UpdateDecision};
use handoff::update_prompt::{
    CheckFlight, OutputMode, PromptOutcome, StartupConfig, check_and_prompt_with,
    install_and_relaunch_with, stage_update,
};
use handoff::update_state::UpdateStateStore;

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

async fn serve_update_endpoints(
    manifest_json: String,
    binary_bytes: Vec<u8>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        for _ in 0..4 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let manifest_json = manifest_json.clone();
            let binary_bytes = binary_bytes.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let Ok(read_len) = socket.read(&mut buf).await else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..read_len]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, content_type, body): (&str, &str, Vec<u8>) =
                    if first_line.starts_with("GET /dl/handoff-version.json ") {
                        ("200 OK", "application/json", manifest_json.into_bytes())
                    } else if first_line.starts_with("GET /dl/handoff.exe ") {
                        ("200 OK", "application/octet-stream", binary_bytes)
                    } else {
                        ("404 Not Found", "text/plain", b"not found".to_vec())
                    };
                let header = format!(
                    "HTTP/1.1 {status}\r\n\
                     Content-Type: {content_type}\r\n\
                     Content-Length: {len}\r\n\
                     Connection: close\r\n\r\n",
                    len = body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn startup_update_flow_downloads_verifies_swaps_and_relaunches() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("handoff.exe");
    std::fs::write(&exe, b"old-handoff-binary").unwrap();

    let new_binary = b"new-verified-handoff-binary".to_vec();
    let checksum = sha256_hex(&new_binary);
    let url = concat!(
        "https://github.com/RealWhyKnot/Handoff/releases/download/",
        "v2026.9.1.0/handoff.exe",
    );
    let prefix =
        format!(r#"{{"version":"2026.9.1.0","sha256":"{checksum}","notes":"- Faster startup","#);
    let manifest_json = format!(r#"{prefix}"url":"{url}"}}"#);
    let (relay, server) = serve_update_endpoints(manifest_json, new_binary.clone()).await;

    let ask_calls = Arc::new(AtomicUsize::new(0));
    let config = StartupConfig {
        relay: relay.clone(),
        current: "2026.8.18.0".to_owned(),
        json: false,
        interactive: true,
        impact: RestartImpact::Idle,
        store: UpdateStateStore::at(dir.path().join("update-state.json")),
        flight: CheckFlight::default(),
        closing: CancellationToken::new(),
        output: OutputMode::Console,
        ask: Arc::new({
            let ask_calls = Arc::clone(&ask_calls);
            move |_manifest, _current, _impact, _closing| {
                ask_calls.fetch_add(1, Ordering::AcqRel);
                UpdateDecision::UpdateNow
            }
        }),
    };

    let manifest_url = format!("{relay}/dl/handoff-version.json");
    let outcome = check_and_prompt_with(config, || async move {
        fetch_manifest_quick(&manifest_url).await
    })
    .await;
    let PromptOutcome::UpdateNow(manifest) = outcome else {
        panic!("expected UpdateNow outcome, got {outcome:?}");
    };
    assert_eq!(ask_calls.load(Ordering::Acquire), 1);

    let closing = CancellationToken::new();
    let staged = stage_update(&relay, &manifest, &exe, &closing, OutputMode::Console)
        .await
        .unwrap();
    assert!(staged.staged_path.exists());

    let args = vec![OsString::from("new"), OsString::from("--consent=ask")];
    let mut launched = None;
    install_and_relaunch_with(
        &staged,
        &relay,
        &args,
        OutputMode::Console,
        |path, passed_args| {
            launched = Some((path.to_path_buf(), passed_args.to_vec()));
            Ok(())
        },
    )
    .unwrap();

    assert_eq!(std::fs::read(&exe).unwrap(), new_binary);
    assert!(!part_exe_path(&exe).exists());
    assert!(!staged_exe_path(&exe).exists());
    assert_eq!(launched, Some((exe, args)));
    server.abort();
}

#[tokio::test]
async fn startup_update_refuses_corrupt_binary_and_keeps_live_exe() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("handoff.exe");
    std::fs::write(&exe, b"old-handoff-binary").unwrap();

    let wrong_hash = sha256_hex(b"expected-binary");
    let manifest_json =
        format!(r#"{{"version":"2026.9.1.0","sha256":"{wrong_hash}","notes":"- Fix","url":""}}"#);
    let (relay, server) = serve_update_endpoints(manifest_json, b"tampered-binary".to_vec()).await;

    let config = StartupConfig {
        relay: relay.clone(),
        current: "2026.8.18.0".to_owned(),
        json: false,
        interactive: true,
        impact: RestartImpact::Idle,
        store: UpdateStateStore::at(dir.path().join("update-state.json")),
        flight: CheckFlight::default(),
        closing: CancellationToken::new(),
        output: OutputMode::Console,
        ask: Arc::new(|_manifest, _current, _impact, _closing| UpdateDecision::UpdateNow),
    };

    let manifest_url = format!("{relay}/dl/handoff-version.json");
    let outcome = check_and_prompt_with(config, || async move {
        fetch_manifest_quick(&manifest_url).await
    })
    .await;
    let PromptOutcome::UpdateNow(manifest) = outcome else {
        panic!("expected UpdateNow outcome");
    };

    let closing = CancellationToken::new();
    let err = stage_update(&relay, &manifest, &exe, &closing, OutputMode::Console)
        .await
        .unwrap_err();
    assert!(err.contains("sha256 mismatch"), "{err}");
    assert!(!part_exe_path(&exe).exists());
    assert!(!staged_exe_path(&exe).exists());
    assert_eq!(std::fs::read(&exe).unwrap(), b"old-handoff-binary");
    server.abort();
}
