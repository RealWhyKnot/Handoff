use super::fs::bool_arg;
use super::fs::err;
use super::fs::hex;
use super::fs::path_err;
use super::fs::run_blocking;
use super::fs::str_arg;
use super::fs_guard::guard_write_path;
use super::fs_path::local_path;
use super::fs_write::mkdir_all;
use super::fs_write::path_detail;
use super::fs_write::shown_path;
use std::fs;
use std::io::Write;

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::dispatch::{Args, CapResult, Router};
use crate::dispatch::{Spec, handler};

use super::consent::require_risk_consent_showing;

const WRITE_CAP: usize = 1 << 20;

pub fn register(router: &mut Router) {
    let specs: Vec<Spec> = serde_json::from_str(include_str!("specs/fs_text.json"))
        .expect("embedded capability specs are valid JSON");
    for spec in specs {
        router.register_spec(
            spec,
            handler(|ctx, args| async move {
                let prepared = fs_write_prepare(&args)?;
                require_risk_consent_showing(
                    &ctx,
                    "fs.write",
                    &format!(
                        "Writes {} bytes of text to {} on this computer.",
                        prepared.content_len,
                        shown_path(&prepared.path)
                    ),
                    path_detail(&prepared.path),
                )
                .await?;
                guard_write_path("fs.write", &prepared.path)?;
                run_blocking(move || fs_write_commit(&prepared)).await
            }),
        );
    }
}

struct Prep {
    path: String,
    content: String,
    content_len: usize,
    encoding: String,
    newline: String,
    overwrite: bool,
    append: bool,
}

fn fs_write_prepare(args: &Args) -> Result<Prep, crate::dispatch::HandlerError> {
    let path = str_arg(args, "path").unwrap_or_default();
    let content = str_arg(args, "content").unwrap_or_default();
    let encoding = str_arg(args, "encoding").unwrap_or_else(|| "utf8".to_string());
    let newline = str_arg(args, "newline").unwrap_or_else(|| "crlf".to_string());
    let overwrite = bool_arg(args, "overwrite").unwrap_or(false);
    let append = bool_arg(args, "append").unwrap_or(false);

    let path = local_path("fs.write", &path)?;
    if content.len() > WRITE_CAP {
        return Err(err(format!(
            "fs.write: content is {} bytes; cap is {}",
            content.len(),
            WRITE_CAP
        )));
    }
    guard_write_path("fs.write", &path)?;
    Ok(Prep {
        path,
        content_len: content.len(),
        content,
        encoding,
        newline,
        overwrite,
        append,
    })
}

fn fs_write_commit(prepared: &Prep) -> CapResult {
    let lf = prepared.content.replace("\r\n", "\n");
    let body = if prepared.newline == "crlf" {
        lf.replace('\n', "\r\n")
    } else {
        lf
    };

    let mut data = body.into_bytes();
    if prepared.encoding == "ascii"
        && let Some(index) = data.iter().position(|byte| *byte > 0x7f)
    {
        return Err(err(format!(
            "fs.write: content is not ascii at byte {index}"
        )));
    }

    let existed = fs::metadata(&prepared.path).is_ok();
    if existed && !prepared.overwrite && !prepared.append {
        return Err(err(format!(
            "fs.write: {} already exists (pass overwrite=true or append=true)",
            prepared.path
        )));
    }

    if prepared.encoding == "utf8bom" && !(prepared.append && existed) {
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.append(&mut data);
        data = with_bom;
    }

    if let Some(parent) = std::path::Path::new(&prepared.path).parent() {
        let parent = parent.to_string_lossy().into_owned();
        if !parent.is_empty() {
            mkdir_all(&parent)?;
        }
    }

    if prepared.append {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&prepared.path)
            .map_err(|io_err| path_err("open", &prepared.path, &io_err))?;
        file.write_all(&data)
            .map_err(|io_err| path_err("write", &prepared.path, &io_err))?;
    } else {
        fs::write(&prepared.path, &data)
            .map_err(|io_err| path_err("open", &prepared.path, &io_err))?;
    }

    let info = fs::metadata(&prepared.path)
        .map_err(|io_err| path_err("GetFileAttributesEx", &prepared.path, &io_err))?;
    Ok(json!({
        "path": prepared.path,
        "size": info.len(),
        "written": data.len(),
        "sha256": hex(&Sha256::digest(&data)),
        "created": !existed,
        "appended": prepared.append,
        "encoding": prepared.encoding,
        "newline": prepared.newline,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::consent::testing::SessionGuard;
    use super::*;
    use crate::consent::Prompt;
    use crate::dispatch::Ctx;
    use serde_json::Value;
    use std::sync::Arc;

    fn args(value: Value) -> Args {
        serde_json::from_value(value).unwrap_or_default()
    }

    fn allow() -> Prompt {
        Arc::new(|_, _| Box::pin(async { Ok(crate::consent::Answer::ForGrant) }))
    }

    fn deny() -> Prompt {
        Arc::new(|_, _| Box::pin(async { Ok(crate::consent::Answer::No) }))
    }

    async fn run(value: Value) -> crate::dispatch::Outcome {
        let mut router = Router::new();
        register(&mut router);
        router
            .dispatch(Ctx::default(), "fs.write", args(value))
            .await
    }

    #[test]
    fn registers_fs_write_as_risky() {
        let mut router = Router::new();
        register(&mut router);
        assert_eq!(router.kinds(), vec!["fs.write"]);
        assert!(router.spec_for("fs.write").unwrap().risky);
    }

    #[tokio::test]
    async fn creates_and_refuses_to_clobber() {
        let _guard = SessionGuard::with_prompt(allow());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        let out =
            run(json!({"path": path, "content": "line one\nline two", "newline": "lf"})).await;
        assert!(out.ok, "{}", out.error);
        assert_eq!(out.result["created"], json!(true));
        assert_eq!(fs::read_to_string(&path).unwrap(), "line one\nline two");

        let clobber = run(json!({"path": path, "content": "clobber"})).await;
        assert!(!clobber.ok);
        assert!(clobber.error.contains("pass overwrite=true or append=true"));

        let over = run(json!({"path": path, "content": "new", "overwrite": true})).await;
        assert!(over.ok, "{}", over.error);
        assert_eq!(over.result["created"], json!(false));
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
    }

    #[tokio::test]
    async fn honours_newline_append_and_bom() {
        let _guard = SessionGuard::with_prompt(allow());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crlf.txt");
        let first = run(json!({"path": path, "content": "a\nb", "newline": "crlf"})).await;
        assert!(first.ok, "{}", first.error);
        assert_eq!(fs::read(&path).unwrap(), b"a\r\nb");

        let more =
            run(json!({"path": path, "content": "\nc", "newline": "crlf", "append": true})).await;
        assert!(more.ok, "{}", more.error);
        assert_eq!(more.result["appended"], json!(true));
        assert_eq!(fs::read(&path).unwrap(), b"a\r\nb\r\nc");

        let bom = dir.path().join("bom.txt");
        let out =
            run(json!({"path": bom, "content": "x", "encoding": "utf8bom", "newline": "lf"})).await;
        assert!(out.ok, "{}", out.error);
        assert_eq!(fs::read(&bom).unwrap(), b"\xEF\xBB\xBFx");
        assert_eq!(out.result["written"], json!(4));

        let appended = run(json!({
            "path": bom,
            "content": "y",
            "encoding": "utf8bom",
            "newline": "lf",
            "append": true
        }))
        .await;
        assert!(appended.ok, "{}", appended.error);
        assert_eq!(fs::read(&bom).unwrap(), b"\xEF\xBB\xBFxy");

        let ascii = run(
            json!({"path": dir.path().join("a.txt"), "content": "caf\u{e9}", "encoding": "ascii"}),
        )
        .await;
        assert_eq!(ascii.error, "fs.write: content is not ascii at byte 3");
    }

    #[tokio::test]
    async fn rejects_relative_path_and_oversize_content() {
        let _guard = SessionGuard::with_prompt(allow());
        let rel = run(json!({"path": "relative.txt", "content": "x"})).await;
        assert!(!rel.ok);
        assert!(rel.error.contains("absolute"), "{}", rel.error);

        let dir = tempfile::tempdir().unwrap();
        let big = run(json!({
            "path": dir.path().join("big.txt"),
            "content": "x".repeat(WRITE_CAP + 1),
        }))
        .await;
        assert!(!big.ok);
        assert!(big.error.contains("cap is"), "{}", big.error);
    }

    #[tokio::test]
    async fn asks_before_touching_the_filesystem() {
        let _guard = SessionGuard::with_prompt(deny());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("denied.txt");
        let out = run(json!({"path": path, "content": "nope"})).await;
        assert!(!out.ok);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn read_only_session_refuses_writes() {
        let _guard = SessionGuard::new();
        super::super::consent::deny_all_risky();
        super::super::register_all(&mut Router::new(), None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("should-not-exist.txt");
        let out = run(json!({"path": path, "content": "nope"})).await;
        assert!(!out.ok);
        assert!(!path.exists());
    }
}
