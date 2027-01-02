use super::fs::bool_arg;
use super::fs::err;
use super::fs::hex;
use super::fs::path_err;
use super::fs::run_blocking;
use super::fs::str_arg;
use super::fs_meta::fmt_time;
use super::fs_meta::lstat;
use super::fs_meta::stat;
use super::fs_path::local_path;
use super::fs_path::volume_len;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::dispatch::{CapResult, HandlerError, Router, for_display, handler};

use super::consent::require_risk_consent_showing;
pub(crate) use super::fs_guard::{guard_delete_path, guard_delete_tree, guard_write_path};

pub fn register(router: &mut Router) {
    super::register_specs(
        router,
        include_str!("specs/fs_write.json"),
        vec![
            (
                "fs.upload",
                handler(|ctx, args| async move {
                    let prep = run_blocking(move || upload_prepare(&args)).await?;
                    let summary = upload_summary(&prep);
                    require_risk_consent_showing(
                        &ctx,
                        "fs.upload",
                        &summary,
                        path_detail(&prep.path),
                    )
                    .await?;
                    guard_write_path("fs.upload", &prep.path)?;
                    run_blocking(move || upload_commit(prep)).await
                }),
            ),
            (
                "fs.download",
                handler(|ctx, args| async move {
                    let cancel = ctx.cancel.clone();
                    run_blocking(move || super::fs_read::download(&args, &cancel)).await
                }),
            ),
            (
                "fs.mkdir",
                handler(|ctx, args| async move {
                    let path = local_path("fs.mkdir", &str_arg(&args, "path").unwrap_or_default())?;
                    guard_write_path("fs.mkdir", &path)?;
                    let summary = format!(
                        "Creates the folder {} on this computer, \
                         along with any missing parent folders.",
                        shown_path(&path)
                    );
                    require_risk_consent_showing(&ctx, "fs.mkdir", &summary, path_detail(&path))
                        .await?;
                    guard_write_path("fs.mkdir", &path)?;
                    run_blocking(move || mkdir(&path)).await
                }),
            ),
            (
                "fs.delete",
                handler(|ctx, args| async move {
                    let recursive = bool_arg(&args, "recursive").unwrap_or(false);
                    let path =
                        local_path("fs.delete", &str_arg(&args, "path").unwrap_or_default())?;
                    if recursive {
                        guard_delete_tree(&path)?;
                    } else {
                        guard_delete_path(&path)?;
                    }
                    require_risk_consent_showing(
                        &ctx,
                        "fs.delete",
                        &delete_summary(&path, recursive),
                        path_detail(&path),
                    )
                    .await?;
                    if recursive {
                        guard_delete_tree(&path)?;
                    } else {
                        guard_delete_path(&path)?;
                    }
                    run_blocking(move || delete(&path, recursive)).await
                }),
            ),
        ],
    );
}

const PATH_SHOWN: usize = 400;
const PATH_HEAD: usize = 120;
const PATH_TAIL_MIN: usize = 160;
const PATH_TAIL_MAX: usize = 260;

pub(crate) fn shown_path(path: &str) -> String {
    let clean = for_display(path, usize::MAX, 1).text;
    let chars: Vec<char> = clean.chars().collect();
    let len = chars.len();
    if len <= PATH_SHOWN {
        return clean;
    }
    let is_separator = |character: &char| *character == '\\' || *character == '/';
    let mut tail_start = chars[..len - 1]
        .iter()
        .rposition(is_separator)
        .map_or(0, |index| index + 1)
        .max(len - PATH_TAIL_MAX);
    while len - tail_start < PATH_TAIL_MIN {
        match chars[..tail_start - 1].iter().rposition(is_separator) {
            Some(index) if len - (index + 1) <= PATH_TAIL_MAX => tail_start = index + 1,
            _ => break,
        }
    }
    let mut head_end = PATH_HEAD;
    if let Some(index) = chars[..head_end].iter().rposition(is_separator) {
        head_end = index + 1;
    }
    let head: String = chars[..head_end].iter().collect();
    let tail: String = chars[tail_start..].iter().collect();
    format!(
        "{head} ... ({} characters left out) ... {tail}",
        tail_start - head_end
    )
}

pub(crate) fn path_detail(path: &str) -> Option<&str> {
    (path.chars().count() > PATH_SHOWN).then_some(path)
}

fn upload_summary(up: &Upload) -> String {
    let mut text = format!(
        "Saves a file from your helper to {} on this computer ({} bytes).",
        shown_path(&up.path),
        up.data.len()
    );
    if up.overwrite {
        text.push_str(" If a file is already there, it will be replaced.");
    }
    text
}

pub(crate) fn delete_summary(path: &str, recursive: bool) -> String {
    let mut text = format!("Deletes {} from this computer.", shown_path(path));
    if recursive {
        text.push_str(" If this is a folder, everything inside it is deleted too.");
    }
    text.push_str(" Handoff can't undo this.");
    text
}

struct Upload {
    path: String,
    data: Vec<u8>,
    sha: String,
    overwrite: bool,
}

fn upload_prepare(args: &crate::dispatch::Args) -> Result<Upload, HandlerError> {
    let path = str_arg(args, "path").unwrap_or_default();
    let data_b64 = str_arg(args, "data_base64").unwrap_or_default();
    let expect_sha = str_arg(args, "sha256").unwrap_or_default();
    let overwrite = bool_arg(args, "overwrite").unwrap_or(false);
    let path = local_path("fs.upload", &path)?;
    if data_b64.is_empty() {
        return Err(err("fs.upload: 'data_base64' is required"));
    }

    guard_write_path("fs.upload", &path)?;

    let data = go_base64_decode(&data_b64).map_err(|off| {
        err(format!(
            "fs.upload: base64 decode: illegal base64 data at input byte {off}"
        ))
    })?;

    let got = hex(&Sha256::digest(&data));
    if !expect_sha.is_empty() && !expect_sha.eq_ignore_ascii_case(&got) {
        return Err(err(format!(
            "fs.upload: sha256 mismatch (got {got}, expected {expect_sha})"
        )));
    }
    Ok(Upload {
        path,
        data,
        sha: got,
        overwrite,
    })
}

pub(crate) fn atomic_write_file(path: &str, data: &[u8]) -> Result<(), HandlerError> {
    let target = Path::new(path);
    let parent = target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temp_path = parent.join(format!(".handoff-{}.tmp", crate::util::unique_id("w")));
    let write_res = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .and_then(|mut file| {
            file.write_all(data)?;
            file.sync_all()
        });
    if let Err(io_err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(path_err("open", path, &io_err));
    }
    if let Err(io_err) = fs::rename(&temp_path, target) {
        let _ = fs::remove_file(&temp_path);
        return Err(path_err("open", path, &io_err));
    }
    Ok(())
}

fn upload_commit(up: Upload) -> CapResult {
    let path = up.path;
    if !up.overwrite && fs::metadata(&path).is_ok() {
        return Err(err(format!(
            "fs.upload: {path} already exists (pass overwrite=true to replace)"
        )));
    }
    if let Some(parent) = Path::new(&path).parent() {
        let parent = parent.to_string_lossy().into_owned();
        if !parent.is_empty() {
            mkdir_all(&parent)?;
        }
    }
    atomic_write_file(&path, &up.data)?;
    Ok(json!({
        "path": path,
        "size": up.data.len(),
        "sha256": up.sha,
    }))
}

fn mkdir(path: &str) -> CapResult {
    mkdir_all(path)?;
    let info = stat(path).map_err(|err| path_err("GetFileAttributesEx", path, &err))?;
    Ok(json!({
        "path": path,
        "dir": info.dir,
        "mtime": fmt_time(info.mtime),
    }))
}

pub(crate) fn mkdir_all(path: &str) -> Result<(), HandlerError> {
    if let Ok(info) = stat(path) {
        if info.dir {
            return Ok(());
        }
        return Err(HandlerError::plain(format!(
            "mkdir {path}: not a directory"
        )));
    }
    let bytes = path.as_bytes();
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == b'\\' || bytes[end - 1] == b'/') {
        end -= 1;
    }
    let mut separator_index = end;
    while separator_index > 0
        && !(bytes[separator_index - 1] == b'\\' || bytes[separator_index - 1] == b'/')
    {
        separator_index -= 1;
    }
    if separator_index > 1 {
        let mut parent = path[..separator_index - 1].to_string();
        if parent.len() == volume_len(&parent) && parent.len() == 2 {
            parent.push('\\');
        }
        mkdir_all(&parent)?;
    }
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(err) => {
            if let Ok(info) = lstat(path)
                && info.dir
            {
                return Ok(());
            }
            Err(path_err("mkdir", path, &err))
        }
    }
}

pub(super) fn delete(path: &str, recursive: bool) -> CapResult {
    let info = lstat(path).map_err(|err| path_err("GetFileAttributesEx", path, &err))?;
    if info.dir && !recursive {
        return Err(err(format!(
            "fs.delete: {path} is a directory (pass recursive=true to remove it)"
        )));
    }
    let res: io::Result<()> = if info.dir {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path).or_else(|err| fs::remove_dir(path).map_err(|_also_failed| err))
    };
    res.map_err(|err| path_err("remove", path, &err))?;
    Ok(json!({
        "path": path,
        "dir": info.dir,
        "size": info.size,
        "recursive": recursive,
        "deleted": true,
    }))
}

pub(crate) fn go_base64_decode(src: &str) -> Result<Vec<u8>, usize> {
    fn val(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let src = src.as_bytes();
    let mut out = Vec::with_capacity(src.len() / 4 * 3);
    let mut si = 0;
    while si < src.len() {
        let mut dbuf = [0u8; 4];
        let mut dlen = 4;
        let mut trailing: Option<usize> = None;
        let mut index = 0;
        while index < 4 {
            if si == src.len() {
                if index == 0 {
                    return Ok(out);
                }
                return Err(si - index);
            }
            let byte = src[si];
            si += 1;
            if let Some(bits) = val(byte) {
                dbuf[index] = bits;
                index += 1;
                continue;
            }
            if byte == b'\n' || byte == b'\r' {
                continue;
            }
            if byte != b'=' {
                return Err(si - 1);
            }
            match index {
                0 | 1 => return Err(si - 1),
                2 => {
                    while si < src.len() && (src[si] == b'\n' || src[si] == b'\r') {
                        si += 1;
                    }
                    if si == src.len() {
                        return Err(src.len());
                    }
                    if src[si] != b'=' {
                        return Err(si - 1);
                    }
                    si += 1;
                }
                _ => {}
            }
            while si < src.len() && (src[si] == b'\n' || src[si] == b'\r') {
                si += 1;
            }
            if si < src.len() {
                trailing = Some(si);
            }
            dlen = index;
            break;
        }
        let combined = u32::from(dbuf[0]) << 18
            | u32::from(dbuf[1]) << 12
            | u32::from(dbuf[2]) << 6
            | u32::from(dbuf[3]);
        let [_, high, mid, low] = combined.to_be_bytes();
        let bytes = [high, mid, low];
        out.extend_from_slice(&bytes[..dlen - 1]);
        if let Some(off) = trailing {
            return Err(off);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::consent::testing::SessionGuard;
    use super::*;
    use crate::consent::Prompt;
    use crate::dispatch::{Args, Ctx};
    use serde_json::Value;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn args(value: Value) -> Args {
        serde_json::from_value(value).unwrap_or_default()
    }

    fn router() -> Router {
        let mut router = Router::new();
        register(&mut router);
        router
    }

    fn prompt(allow: bool) -> (Prompt, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_handle = Arc::clone(&calls);
        let prompt_fn: Prompt = Arc::new(move |_, _| {
            let calls_handle = Arc::clone(&calls_handle);
            Box::pin(async move {
                calls_handle.fetch_add(1, Ordering::SeqCst);
                Ok(if allow {
                    crate::consent::Answer::ForGrant
                } else {
                    crate::consent::Answer::No
                })
            })
        });
        (prompt_fn, calls)
    }

    async fn run(kind: &str, value: Value) -> crate::dispatch::Outcome {
        router().dispatch(Ctx::default(), kind, args(value)).await
    }

    #[test]
    fn registers_the_mutating_fs_kinds() {
        assert_eq!(
            router().kinds(),
            vec!["fs.delete", "fs.download", "fs.mkdir", "fs.upload"]
        );
    }

    #[tokio::test]
    async fn delete_requires_consent_before_removing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("victim.txt");
        fs::write(&path, "keep").unwrap();
        let (prompt_fn, calls) = prompt(false);
        let _guard = SessionGuard::with_prompt(prompt_fn);
        let out = run("fs.delete", json!({"path": path})).await;
        assert!(!out.ok);
        assert_eq!(out.error, "the host declined this request");
        assert!(path.exists());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn delete_removes_file_after_consent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("victim.txt");
        fs::write(&path, "delete").unwrap();
        let (prompt_fn, _) = prompt(true);
        let _guard = SessionGuard::with_prompt(prompt_fn);
        let out = run("fs.delete", json!({"path": path})).await;
        assert!(out.ok, "{}", out.error);
        assert!(!path.exists());
        assert_eq!(out.result["deleted"], json!(true));
        assert_eq!(out.result["dir"], json!(false));
        assert_eq!(out.result["size"], json!(6));

        let sub = dir.path().join("sub");
        fs::create_dir_all(sub.join("inner")).unwrap();
        let refused = run("fs.delete", json!({"path": sub})).await;
        assert!(!refused.ok);
        assert!(
            refused.error.contains("pass recursive=true"),
            "{}",
            refused.error
        );
        let removed = run("fs.delete", json!({"path": sub, "recursive": true})).await;
        assert!(removed.ok, "{}", removed.error);
        assert!(!sub.exists());

        let with_secret = dir.path().join("project");
        fs::create_dir_all(with_secret.join("nested")).unwrap();
        let secret_file = with_secret.join("nested").join(".env");
        fs::write(&secret_file, "API_KEY=123").unwrap();
        let blocked = run("fs.delete", json!({"path": with_secret, "recursive": true})).await;
        assert!(!blocked.ok, "recursive delete should reject nested secret");
        assert!(
            blocked.error.contains("passwords or keys"),
            "{}",
            blocked.error
        );
        assert!(secret_file.exists());
    }

    #[test]
    fn delete_guard_rejects_protected_directories() {
        for path in [
            "C:\\Windows\\System32",
            "C:\\Windows\\System32\\drivers\\etc\\hosts",
            "C:\\Program Files",
            "C:\\Program Files\\App",
            "C:\\Program Files.\\App",
            "C:\\Program Files \\App",
            "D:\\Program Files\\App",
            "C:\\",
            "C:\\.",
            "relative",
        ] {
            assert!(guard_delete_path(path).is_err(), "{path} was allowed");
        }
        assert!(guard_write_path("fs.upload", "C:\\Windows\\SysWOW64\\x.dll").is_err());
        assert!(guard_write_path("fs.upload", "C:\\Users\\someone\\x.txt").is_ok());
        assert!(guard_write_path("fs.upload", "C:\\Program Files Extra\\x.txt").is_ok());
    }

    #[test]
    fn delete_guard_sees_the_profile_through_trailing_dots() {
        let home = std::env::var("USERPROFILE").unwrap();
        for path in [
            home.clone(),
            format!("{home}\\"),
            format!("{home}."),
            format!("{home}. \\"),
            home.to_uppercase(),
        ] {
            let out = guard_delete_path(&path);
            assert!(
                out.as_ref()
                    .is_err_and(|err| err.message.contains("won't delete")),
                "{path}: {out:?}"
            );
        }
    }

    #[test]
    fn write_guard_blocks_ssh_autostart_and_secrets() {
        for (path, why) in [
            ("C:\\Users\\bob\\.ssh\\authorized_keys", "SSH keys"),
            ("C:\\Users\\bob\\.ssh", "SSH keys"),
            ("C:\\Users\\bob\\.SSH.\\authorized_keys", "SSH keys"),
            ("C:\\Users\\bob\\.ssh \\config", "SSH keys"),
            (
                "C:\\Users\\bob\\.ssh\\new\\deeper\\authorized_keys",
                "SSH keys",
            ),
            (
                "C:\\ProgramData\\ssh\\administrators_authorized_keys",
                "SSH keys",
            ),
            ("C:\\ProgramData\\ssh\\sshd_config", "SSH keys"),
            ("C:\\ProgramData\\ssh", "SSH keys"),
            ("D:\\ProgramData\\SSH\\sshd_config", "SSH keys"),
            (
                "C:\\Users\\bob\\AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs\\\
                 Startup\\run.lnk",
                "Startup folder",
            ),
            (
                "C:\\Users\\bob\\AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs\\\
                 Startup",
                "Startup folder",
            ),
            (
                "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\StartUp\\run.bat",
                "Startup folder",
            ),
            (
                "C:\\Users\\bob\\Documents\\WindowsPowerShell\\Microsoft.PowerShell_profile.ps1",
                "PowerShell runs",
            ),
            (
                "C:\\Users\\bob\\OneDrive\\Documents\\PowerShell\\profile.ps1",
                "PowerShell runs",
            ),
            (
                "C:\\Users\\bob\\Documents\\PowerShell\\Microsoft.VSCode_profile.ps1",
                "PowerShell runs",
            ),
            ("C:\\Users\\bob\\.aws\\credentials", "passwords or keys"),
            ("C:\\Users\\bob\\.git-credentials", "passwords or keys"),
            ("C:\\Users\\bob\\.docker\\config.json", "passwords or keys"),
            ("C:\\Users\\bob\\Documents\\vault.kdbx", "passwords or keys"),
        ] {
            for kind in ["fs.upload", "fs.mkdir", "fs.write"] {
                let out = guard_write_path(kind, path);
                let msg = out.as_ref().err().map_or_default(|err| err.message.clone());
                assert!(
                    msg.starts_with(&format!("{kind}: ")) && msg.contains(why),
                    "{kind} {path}: {out:?}"
                );
            }
            let startup_entry = why == "Startup folder" && !path.ends_with("Startup");
            assert_eq!(
                guard_delete_path(path).is_ok(),
                startup_entry,
                "delete {path}"
            );
        }
        for path in [
            "C:\\Users\\bob\\Documents\\ssh-notes.txt",
            "C:\\Users\\bob\\sshkeys-backup\\readme.txt",
            "C:\\Users\\bob\\Documents\\PowerShell\\Scripts\\fix.ps1",
            "C:\\Users\\bob\\Documents\\profile.ps1",
            "C:\\Users\\bob\\AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs\\Tools\\\
             x.lnk",
            "C:\\ProgramData\\sshd-backup\\notes.txt",
        ] {
            assert!(
                guard_write_path("fs.upload", path).is_ok(),
                "{path} was blocked"
            );
            assert!(guard_delete_path(path).is_ok(), "delete {path} was blocked");
        }
    }

    fn write_router() -> Router {
        let mut router = router();
        super::super::fs_text::register(&mut router);
        router
    }

    fn write_attempts(path: &Path) -> Vec<(&'static str, Value)> {
        vec![
            (
                "fs.upload",
                json!({"path": path, "data_base64": "aGk=", "overwrite": true}),
            ),
            (
                "fs.write",
                json!({"path": path, "content": "ssh-ed25519 AAAA", "append": true}),
            ),
            ("fs.mkdir", json!({"path": path})),
            ("fs.delete", json!({"path": path, "recursive": true})),
        ]
    }

    #[tokio::test]
    async fn every_write_kind_refuses_ssh_before_asking() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join(".ssh");
        fs::create_dir(&ssh).unwrap();
        let keys = ssh.join("authorized_keys");
        fs::write(&keys, "original").unwrap();
        let (prompt_fn, calls) = prompt(true);
        let _guard = SessionGuard::with_prompt(prompt_fn);
        for target in [
            keys.clone(),
            ssh.join("sub").join("authorized_keys"),
            ssh.clone(),
        ] {
            for (kind, attempt) in write_attempts(&target) {
                let out = write_router()
                    .dispatch(Ctx::default(), kind, args(attempt))
                    .await;
                assert!(!out.ok, "{kind} {target:?} went through");
                assert!(out.error.contains("SSH keys"), "{kind}: {}", out.error);
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(fs::read_to_string(&keys).unwrap(), "original");
        assert!(!ssh.join("sub").exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_junction_does_not_get_around_the_write_blocklist() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = dir.path().join(".ssh");
        fs::create_dir(&ssh).unwrap();
        let keys = ssh.join("authorized_keys");
        fs::write(&keys, "original").unwrap();
        let link = dir.path().join("innocent");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&ssh)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        let (prompt_fn, calls) = prompt(true);
        let _guard = SessionGuard::with_prompt(prompt_fn);
        for target in [
            link.join("authorized_keys"),
            link.join("new").join("authorized_keys"),
            link.clone(),
        ] {
            for (kind, attempt) in write_attempts(&target) {
                let out = write_router()
                    .dispatch(Ctx::default(), kind, args(attempt))
                    .await;
                assert!(!out.ok, "{kind} {target:?} followed the junction");
                assert!(out.error.contains("SSH keys"), "{kind}: {}", out.error);
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(fs::read_to_string(&keys).unwrap(), "original");
        assert!(!ssh.join("new").exists());
    }

    #[cfg(windows)]
    #[test]
    fn short_names_resolve_before_the_check() {
        let short = "C:\\PROGRA~1";
        if fs::metadata(short).is_err() {
            return;
        }
        let out = guard_write_path("fs.upload", &format!("{short}\\Evil\\x.dll"));
        assert!(
            out.as_ref()
                .is_err_and(|err| err.message.contains("installed programs need it")),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn consent_is_requested_before_probing_the_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.txt");
        let (prompt_fn, calls) = prompt(false);
        let _guard = SessionGuard::with_prompt(prompt_fn);
        let out = run("fs.delete", json!({"path": missing})).await;
        assert_eq!(out.error, "the host declined this request");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let (prompt_fn, calls) = prompt(false);
        super::super::consent::set_session_ledger(Arc::new(crate::consent::Ledger::new(prompt_fn)));
        let out = run("fs.upload", json!({"path": missing, "data_base64": "aGk="})).await;
        assert_eq!(out.error, "the host declined this request");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!missing.exists());
    }

    #[tokio::test]
    async fn upload_writes_checks_the_hash_and_refuses_to_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep").join("er").join("file.bin");
        let (prompt_fn, _) = prompt(true);
        let _guard = SessionGuard::with_prompt(prompt_fn);
        let sha = "8f434346648f6b96df89dda901c5176b10a6d83961dd3c1ac88b59b2dc327aa4";

        let bad = run(
            "fs.upload",
            json!({"path": path, "data_base64": "aGk=", "sha256": "00"}),
        )
        .await;
        assert!(
            bad.error
                .starts_with("fs.upload: sha256 mismatch (got 8f43"),
            "{}",
            bad.error
        );
        assert!(!path.exists());

        let ok = run(
            "fs.upload",
            json!({"path": path, "data_base64": "aGk=", "sha256": sha.to_uppercase()}),
        )
        .await;
        assert!(ok.ok, "{}", ok.error);
        assert_eq!(ok.result["size"], json!(2));
        assert_eq!(ok.result["sha256"], json!(sha));
        assert_eq!(fs::read(&path).unwrap(), b"hi");

        let again = run("fs.upload", json!({"path": path, "data_base64": "eW8="})).await;
        assert!(
            again
                .error
                .contains("already exists (pass overwrite=true to replace)")
        );
        let over = run(
            "fs.upload",
            json!({"path": path, "data_base64": "eW8=", "overwrite": true}),
        )
        .await;
        assert!(over.ok, "{}", over.error);
        assert_eq!(fs::read(&path).unwrap(), b"yo");

        let missing = run("fs.upload", json!({"path": path})).await;
        assert_eq!(missing.error, "fs.upload: 'data_base64' is required");
        let garbled = run("fs.upload", json!({"path": path, "data_base64": "a$b="})).await;
        assert_eq!(
            garbled.error,
            "fs.upload: base64 decode: illegal base64 data at input byte 1"
        );
    }

    #[tokio::test]
    async fn mkdir_creates_nested_directories_and_download_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a").join("b");
        let (prompt_fn, _) = prompt(true);
        let _guard = SessionGuard::with_prompt(prompt_fn);
        let out = run("fs.mkdir", json!({"path": target})).await;
        assert!(out.ok, "{}", out.error);
        assert_eq!(out.result["dir"], json!(true));
        assert!(target.is_dir());
        let again = run("fs.mkdir", json!({"path": target})).await;
        assert!(again.ok);

        let file = target.join("f.txt");
        fs::write(&file, "hi").unwrap();
        let blocked = run("fs.mkdir", json!({"path": file})).await;
        assert!(!blocked.ok);
        assert!(
            blocked.error.ends_with(": not a directory"),
            "{}",
            blocked.error
        );

        let dl = run("fs.download", json!({"path": file})).await;
        assert!(dl.ok, "{}", dl.error);
        assert_eq!(dl.result["base64"], json!("aGk="));
    }

    fn recording_prompt() -> (Prompt, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_handle = Arc::clone(&seen);
        let prompt_fn: Prompt = Arc::new(move |_, req| {
            seen_handle.lock().unwrap().push(req.summary);
            Box::pin(async move { Ok(crate::consent::Answer::No) })
        });
        (prompt_fn, seen)
    }

    #[test]
    fn long_paths_keep_their_start_and_their_end() {
        let short = "C:\\Users\\me\\in\u{202E}voice.txt";
        assert_eq!(shown_path(short), "C:\\Users\\me\\invoice.txt");
        assert_eq!(path_detail(short), None);

        let path = format!("C:\\{}Old project backups", "Folder\\".repeat(700));
        let shown = shown_path(&path);
        assert!(shown.starts_with("C:\\Folder\\"), "{shown}");
        assert!(shown.ends_with("\\Folder\\Old project backups"), "{shown}");
        assert!(shown.chars().count() <= 440, "{}", shown.chars().count());
        let (head, rest) = shown.split_once(" ... (").unwrap();
        let (count, tail) = rest.split_once(" characters left out) ... ").unwrap();
        assert_eq!(
            head.chars().count() + count.parse::<usize>().unwrap() + tail.chars().count(),
            path.chars().count()
        );
        assert!(tail.starts_with("Folder\\"), "{tail}");
        assert_eq!(path_detail(&path), Some(path.as_str()));

        let name = format!("{}END", "n".repeat(10_000));
        let shown = shown_path(&format!("D:\\{name}"));
        assert!(shown.ends_with("nnnEND"), "{shown}");
        assert!(shown.chars().count() <= 440);

        let at_limit = format!("C:\\{}", "a".repeat(397));
        assert_eq!(shown_path(&at_limit), at_limit);
    }

    #[tokio::test]
    async fn long_paths_reach_the_prompt_in_full() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!(
            "{}\\{}gone.txt",
            dir.path().to_string_lossy(),
            "deep\\".repeat(90)
        );
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_handle = Arc::clone(&seen);
        let prompt_fn: Prompt = Arc::new(move |_, req| {
            seen_handle.lock().unwrap().push((req.summary, req.detail));
            Box::pin(async move { Ok(crate::consent::Answer::No) })
        });
        let _guard = SessionGuard::with_prompt(prompt_fn);
        run("fs.mkdir", json!({ "path": path })).await;
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        let (summary, detail) = &seen[0];
        assert!(summary.contains("characters left out"), "{summary}");
        assert!(
            summary.contains("\\deep\\gone.txt on this computer"),
            "{summary}"
        );
        assert_eq!(detail.as_deref(), Some(path.as_str()));
    }

    #[tokio::test]
    async fn prompts_name_the_path_without_hidden_characters() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_string_lossy().into_owned();
        let sneaky = format!("{base}\\in\u{202E}voice\u{2066}.txt\u{7}");
        let clean = format!("{base}\\invoice.txt");
        let (prompt_fn, seen) = recording_prompt();
        let _guard = SessionGuard::with_prompt(prompt_fn);

        run(
            "fs.upload",
            json!({"path": sneaky, "data_base64": "aGk=", "overwrite": true}),
        )
        .await;
        super::super::consent::set_session_ledger(Arc::new(crate::consent::Ledger::new(
            recording_prompt_into(Arc::clone(&seen)),
        )));
        run("fs.mkdir", json!({ "path": sneaky })).await;
        super::super::consent::set_session_ledger(Arc::new(crate::consent::Ledger::new(
            recording_prompt_into(Arc::clone(&seen)),
        )));
        run("fs.delete", json!({"path": sneaky, "recursive": true})).await;

        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                format!(
                    "Saves a file from your helper to {clean} on this computer (2 bytes). \
                     If a file is already there, it will be replaced."
                ),
                format!(
                    "Creates the folder {clean} on this computer, \
                     along with any missing parent folders."
                ),
                format!(
                    "Deletes {clean} from this computer. If this is a folder, \
                     everything inside it is deleted too. Handoff can't undo this."
                ),
            ]
        );
        assert!(!Path::new(&clean).exists());
    }

    fn recording_prompt_into(seen: Arc<std::sync::Mutex<Vec<String>>>) -> Prompt {
        Arc::new(move |_, req| {
            seen.lock().unwrap().push(req.summary);
            Box::pin(async move { Ok(crate::consent::Answer::No) })
        })
    }

    #[test]
    fn delete_prompt_without_recursive_is_shorter() {
        assert_eq!(
            delete_summary("C:\\temp\\a.txt", false),
            "Deletes C:\\temp\\a.txt from this computer. Handoff can't undo this."
        );
        let long = format!("C:\\{}", "d".repeat(1000));
        assert!(shown_path(&long).contains("characters left out"));
        assert!(shown_path(&long).ends_with(&"d".repeat(PATH_TAIL_MAX)));
        assert!(shown_path(&long).len() < 440);
    }

    #[tokio::test]
    async fn write_kinds_refuse_network_paths_before_asking() {
        let (prompt_fn, calls) = prompt(true);
        let _guard = SessionGuard::with_prompt(prompt_fn);
        for path in [
            "\\\\attacker\\share\\x",
            "\\\\?\\C:\\x",
            "\\\\.\\C:",
            "relative\\x",
        ] {
            for (kind, extra) in [
                ("fs.upload", json!({"data_base64": "aGk="})),
                ("fs.mkdir", json!({})),
                ("fs.delete", json!({})),
                ("fs.download", json!({})),
            ] {
                let mut payload = extra.as_object().cloned().unwrap();
                payload.insert("path".into(), json!(path));
                let out = router().dispatch(Ctx::default(), kind, payload).await;
                assert!(!out.ok, "{kind} {path}");
                assert!(
                    out.error.contains("network and device paths")
                        || out.error.contains("must be absolute"),
                    "{kind} {path}: {}",
                    out.error
                );
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn base64_decoder_matches_go_offsets() {
        assert_eq!(go_base64_decode("aGk=").unwrap(), b"hi");
        assert_eq!(go_base64_decode("aG\nk=").unwrap(), b"hi");
        assert_eq!(go_base64_decode("aGk").unwrap_err(), 0);
        assert_eq!(go_base64_decode("aGk=x").unwrap_err(), 4);
        assert_eq!(go_base64_decode("a$b=").unwrap_err(), 1);
        assert_eq!(go_base64_decode("aA=").unwrap_err(), 3);
        assert_eq!(go_base64_decode("YQ==").unwrap(), b"a");
    }

    #[test]
    fn atomic_write_file_replaces_cleanly_and_cleans_up_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("note.txt");
        let target_str = target.to_string_lossy().into_owned();

        atomic_write_file(&target_str, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");

        atomic_write_file(&target_str, b"second-content").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second-content");

        let subdir = dir.path().join("already-a-dir");
        fs::create_dir(&subdir).unwrap();
        let err = atomic_write_file(&subdir.to_string_lossy(), b"nope").unwrap_err();
        assert_ne!(err.message, "");

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".handoff-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
    }
}
