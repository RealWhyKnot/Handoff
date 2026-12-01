use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::flags::{Def, FlagError, parse_options};
use super::version::{compare_versions, parse_version};
use crate::console::human_duration;
use crate::util;

const UPDATE_FLAGS: [Def; 4] = [
    Def::boolean("check", "report what is available without downloading").alias_of("check"),
    Def::boolean("c", "report what is available without downloading").alias_of("check"),
    Def::boolean("force", "update even from an unversioned local build"),
    Def::boolean(
        "no-replace",
        "download only, leaving the current binary in place",
    ),
];

#[derive(Debug, Clone, Default, Deserialize)]
pub struct VersionManifest {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub url: String,
}

#[must_use]
pub fn get_current_version() -> String {
    crate::VERSION.to_string()
}

#[must_use]
pub fn should_update(current: &str, latest: &str, force: bool) -> bool {
    let cur = parse_version(current);
    let Some(next) = parse_version(latest) else {
        crate::outln!("the relay published an unreadable version; not updating");
        return false;
    };
    let Some(cur) = cur else {
        if !force {
            crate::outln!("this is a development build; not updating (use --force)");
            return false;
        }
        return true;
    };

    match compare_versions(&cur, &next) {
        0 => {
            crate::outln!("up to date");
            false
        }
        1 => {
            crate::outln!("already newer than the published build ({current} > {latest})");
            false
        }
        _ => true,
    }
}

pub fn replace_executable(exe_path: &Path, staged: &Path) -> Result<(), String> {
    let mut old = exe_path.as_os_str().to_owned();
    old.push(".old");
    let old = std::path::PathBuf::from(old);
    let _ = std::fs::remove_file(&old);

    if let Err(err) = std::fs::rename(exe_path, &old) {
        return Err(format!("move the current binary aside: {err}"));
    }
    if let Err(err) = std::fs::rename(staged, exe_path) {
        if let Err(restore) = std::fs::rename(&old, exe_path) {
            return Err(format!(
                "install failed ({err}) and the original could not be restored from {}: {restore}",
                old.display()
            ));
        }
        return Err(format!("install the new binary: {err}"));
    }
    let _ = std::fs::remove_file(&old);
    Ok(())
}

pub fn sweep_stale_update() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut old = exe.into_os_string();
    old.push(".old");
    let _ = std::fs::remove_file(old);
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_IDLE: Duration = Duration::from_secs(30);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(30);
const NO_CHECKSUM: &str = concat!(
    "the update manifest has no sha256 checksum, ",
    "so Handoff won't install a download it can't verify"
);

fn client() -> Result<reqwest::Client, String> {
    util::install_crypto_provider();
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_IDLE)
        .build()
        .map_err(|e| format!("build the HTTP client: {e}"))
}

pub async fn fetch_manifest(url: &str) -> Result<VersionManifest, String> {
    let resp = client()?
        .get(url)
        .timeout(MANIFEST_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("fetch the update manifest: {e}"))?;
    if resp.status().as_u16() != 200 {
        return Err(format!("manifest fetch: {}", resp.status().as_u16()));
    }
    let body = resp
        .bytes()
        .await
        .map_err(|e| format!("read the update manifest: {e}"))?;
    let manifest: VersionManifest =
        serde_json::from_slice(&body).map_err(|e| format!("parse the update manifest: {e}"))?;
    if manifest.version.is_empty() {
        return Err("manifest has empty version".to_string());
    }
    Ok(manifest)
}

pub async fn download_verified(url: &str, sha256_hex: &str, dst: &Path) -> Result<(), String> {
    let expected = sha256_hex.trim();
    if expected.is_empty() {
        return Err(NO_CHECKSUM.to_string());
    }
    let resp = client()?
        .get(url)
        .send()
        .await
        .map_err(|e| format!("download the update: {e}"))?;
    if resp.status().as_u16() != 200 {
        return Err(resp.status().as_u16().to_string());
    }
    let body = futures_util::stream::unfold(resp, |mut resp| async move {
        match resp.chunk().await {
            Ok(Some(chunk)) => Some((Ok(chunk), resp)),
            Ok(None) => None,
            Err(err) => Some((Err(err), resp)),
        }
    });
    save_verified(body, expected, dst, READ_IDLE).await
}

async fn save_verified<S, C, E>(
    body: S,
    expected: &str,
    dst: &Path,
    idle: Duration,
) -> Result<(), String>
where
    S: Stream<Item = Result<C, E>>,
    C: AsRef<[u8]>,
    E: std::fmt::Display,
{
    let mut body = std::pin::pin!(body);
    let mut file =
        std::fs::File::create(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    loop {
        let next = tokio::time::timeout(idle, body.next())
            .await
            .map_err(|_elapsed| {
                format!(
                    "download the update: no data for {}, giving up",
                    human_duration(idle)
                )
            })?;
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|err| format!("download the update: {err}"))?;
        let bytes = chunk.as_ref();
        file.write_all(bytes)
            .map_err(|err| format!("write {}: {err}", dst.display()))?;
        hasher.update(bytes);
        written += u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    }
    file.flush()
        .map_err(|e| format!("write {}: {e}", dst.display()))?;
    drop(file);

    if written == 0 {
        return Err("empty body".to_string());
    }
    let got = hex(&hasher.finalize());
    if !got.eq_ignore_ascii_case(expected) {
        return Err(format!("sha256 mismatch (got {got}, expected {expected})"));
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        write!(out, "{b:02x}").expect("writing to a String cannot fail");
        out
    })
}

#[must_use]
pub fn update(args: &[String]) -> i32 {
    let (opts, parsed) = match parse_options("update", args, &UPDATE_FLAGS) {
        Ok(v) => v,
        Err(FlagError::Help) => return 0,
        Err(err) => {
            crate::errln!("{err}");
            return 2;
        }
    };
    let check = parsed.boolean("check");
    let force = parsed.boolean("force");
    let no_replace = parsed.boolean("no-replace");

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
    let flags = UpdateFlags {
        check,
        force,
        no_replace,
    };
    runtime.block_on(run_update(&opts.relay, flags))
}

#[derive(Clone, Copy)]
struct UpdateFlags {
    check: bool,
    force: bool,
    no_replace: bool,
}

async fn run_update(relay: &str, flags: UpdateFlags) -> i32 {
    let UpdateFlags {
        check,
        force,
        no_replace,
    } = flags;
    let manifest_url = format!("{relay}/dl/handoff-version.json");
    let exe_url = format!("{relay}/dl/handoff.exe");

    let current = get_current_version();
    crate::outln!("current: {current}");
    crate::outln!("checking: {manifest_url}");

    let man = match fetch_manifest(&manifest_url).await {
        Ok(m) => m,
        Err(err) => {
            crate::errln!("could not reach update manifest: {err}");
            return 1;
        }
    };
    crate::outln!("latest:  {}", man.version);
    if !man.notes.is_empty() {
        crate::outln!("notes:   {}", man.notes);
    }

    if !should_update(&current, &man.version, force) {
        return 0;
    }
    if check {
        crate::outln!("(check-only; not downloading)");
        return 0;
    }
    if man.sha256.trim().is_empty() {
        crate::errln!("not updating: {NO_CHECKSUM}");
        return 1;
    }

    let exe_path = match std::env::current_exe() {
        Ok(p) => p,
        Err(err) => {
            crate::errln!("could not resolve current executable: {err}");
            return 1;
        }
    };
    let dst = exe_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("handoff.exe.new");

    crate::outln!("downloading: {exe_url} -> {}", dst.display());
    if let Err(err) = download_verified(&exe_url, &man.sha256, &dst).await {
        crate::errln!("download failed: {err}");
        let _ = std::fs::remove_file(&dst);
        return 1;
    }
    crate::outln!("downloaded.");

    if no_replace {
        crate::outln!();
        crate::outln!("To finish the update:");
        crate::outln!("  1) Close any running 'handoff' processes.");
        crate::outln!("  2) Replace {}", exe_path.display());
        crate::outln!("     with     {}", dst.display());
        crate::outln!("  3) Start a new session.");
        return 0;
    }

    if let Err(err) = replace_executable(&exe_path, &dst) {
        crate::errln!("could not install the update: {err}");
        crate::errln!("the new build is at {}", dst.display());
        return 1;
    }
    crate::outln!("updated. Restart handoff to use {}", man.version);
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use std::convert::Infallible;
    use tokio::sync::mpsc;

    #[test]
    fn should_update_cases() {
        let cases = [
            ("newer available", "2026.8.18.0", "2026.8.19.0", false, true),
            ("same version", "2026.8.18.0", "2026.8.18.0", false, false),
            ("local build stays put", "dev", "2026.8.19.0", false, false),
            ("local build with force", "dev", "2026.8.19.0", true, true),
            (
                "manifest is older",
                "2026.9.1.0",
                "2026.8.19.0",
                false,
                false,
            ),
            (
                "unreadable manifest",
                "2026.8.18.0",
                "garbage",
                false,
                false,
            ),
        ];
        for (name, current, latest, force, want) in cases {
            assert_eq!(should_update(current, latest, force), want, "{name}");
        }
    }

    #[test]
    fn runtime_version_override_is_gone() {
        // SAFETY: no other test reads or writes HANDOFF_VERSION, and the lookup below ignores it.
        unsafe { std::env::set_var("HANDOFF_VERSION", "9999.1.1.0") };
        assert_eq!(get_current_version(), crate::VERSION);
        assert_ne!(get_current_version(), "9999.1.1.0");
    }

    #[test]
    fn replace_executable_moves_the_staged_build_into_place() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("handoff.exe");
        let staged = dir.path().join("handoff.exe.new");
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(&staged, b"new").unwrap();
        replace_executable(&exe, &staged).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert!(!staged.exists());
    }

    #[test]
    fn replace_executable_restores_the_original_when_staging_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("handoff.exe");
        std::fs::write(&exe, b"old").unwrap();
        let err = replace_executable(&exe, &dir.path().join("absent")).unwrap_err();
        assert!(err.starts_with("install the new binary"), "{err}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
    }

    #[test]
    fn manifest_decodes_with_missing_fields() {
        let m: VersionManifest = serde_json::from_str(r#"{"version":"2026.8.19.0"}"#).unwrap();
        assert_eq!(m.version, "2026.8.19.0");
        assert_eq!(m.sha256, "");
    }

    #[test]
    fn hex_is_lowercase_and_padded() {
        assert_eq!(hex(&[0, 15, 255]), "000fff");
    }

    fn sha_of(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }

    fn channel_body(
        receiver: mpsc::Receiver<Vec<u8>>,
    ) -> impl Stream<Item = Result<Vec<u8>, Infallible>> {
        stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|chunk| (Ok(chunk), receiver))
        })
    }

    #[tokio::test]
    async fn a_manifest_without_a_checksum_is_refused_before_downloading() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("handoff.exe.new");
        for missing in ["", "  "] {
            let err = download_verified("http://127.0.0.1:9/dl/handoff.exe", missing, &dst)
                .await
                .unwrap_err();
            assert_eq!(err, NO_CHECKSUM);
        }
        assert!(!dst.exists());
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_download_finishes_while_data_keeps_coming() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("handoff.exe.new");
        let pieces: Vec<Vec<u8>> = (0..5u8).map(|piece| vec![piece; 1024]).collect();
        let whole = pieces.concat();
        let (sender, receiver) = mpsc::channel(1);
        let save = tokio::spawn({
            let dst = dst.clone();
            let expected = sha_of(&whole);
            async move { save_verified(channel_body(receiver), &expected, &dst, READ_IDLE).await }
        });
        let started = tokio::time::Instant::now();
        for piece in pieces {
            sender.send(piece).await.unwrap();
            tokio::time::advance(Duration::from_secs(20)).await;
        }
        drop(sender);
        save.await.unwrap().unwrap();
        assert!(started.elapsed() >= Duration::from_secs(100));
        assert_eq!(std::fs::read(&dst).unwrap(), whole);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_download_gives_up_after_the_idle_time() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("handoff.exe.new");
        let (sender, receiver) = mpsc::channel(1);
        sender.send(vec![1; 16]).await.unwrap();
        let started = tokio::time::Instant::now();
        let err = save_verified(channel_body(receiver), &sha_of(b"x"), &dst, READ_IDLE)
            .await
            .unwrap_err();
        assert_eq!(err, "download the update: no data for 30 s, giving up");
        let waited = started.elapsed();
        assert!(waited >= READ_IDLE && waited < READ_IDLE + Duration::from_secs(1));
        drop(sender);
    }

    #[tokio::test]
    async fn a_wrong_checksum_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("handoff.exe.new");
        let body = stream::iter([Ok::<_, Infallible>(b"new build".to_vec())]);
        let err = save_verified(body, &sha_of(b"other build"), &dst, READ_IDLE)
            .await
            .unwrap_err();
        assert!(err.starts_with("sha256 mismatch"), "{err}");
        let body = stream::iter([Ok::<_, Infallible>(b"new build".to_vec())]);
        let upper = sha_of(b"new build").to_uppercase();
        save_verified(body, &upper, &dst, READ_IDLE).await.unwrap();
    }
}
