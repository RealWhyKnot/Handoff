use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use sha2::{Digest, Sha256};

use crate::util;

#[cfg(feature = "embed_picotool")]
static DATA: &[u8] = include_bytes!("../assets/picotool/picotool.exe");

#[cfg(not(feature = "embed_picotool"))]
static DATA: &[u8] = &[];

#[must_use]
pub fn embedded() -> bool {
    !DATA.is_empty()
}

pub fn path() -> Result<PathBuf, String> {
    if let Ok(exe) = extract_once() {
        return Ok(exe);
    }
    if let Some(exe) = util::look_path("picotool") {
        return Ok(exe);
    }
    if let Some(exe) = util::look_path("picotool.exe") {
        return Ok(exe);
    }
    Err("picotool not embedded and not on PATH (winget install raspberrypi.picotool)".to_string())
}

#[derive(Default)]
struct Extracted {
    path: Option<PathBuf>,
    error: Option<String>,
}

static EXTRACTED: Mutex<Extracted> = Mutex::new(Extracted {
    path: None,
    error: None,
});

fn default_extract_dir() -> PathBuf {
    util::user_cache_dir().map_or_else(
        || std::env::temp_dir().join("handoff"),
        |dir| dir.join("whyknot").join("handoff").join("picotool"),
    )
}

fn matches_file_sha256(path: &Path, expected_digest: &[u8]) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let Ok(existing) = fs::read(path) else {
        return false;
    };
    Sha256::digest(&existing).as_slice() == expected_digest
}

fn extract_once() -> Result<PathBuf, String> {
    let mut state = EXTRACTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if DATA.is_empty() {
        return Err("not embedded".to_string());
    }
    let expected = Sha256::digest(DATA);
    if let Some(exe) = &state.path
        && matches_file_sha256(exe, expected.as_slice())
    {
        return Ok(exe.clone());
    }
    if let Some(err) = &state.error {
        return Err(err.clone());
    }
    match extract(DATA, &default_extract_dir()) {
        Ok(exe) => {
            state.path = Some(exe.clone());
            Ok(exe)
        }
        Err(err) => {
            state.error = Some(err.clone());
            drop(state);
            Err(err)
        }
    }
}

fn extract(data: &[u8], dir: &Path) -> Result<PathBuf, String> {
    if data.is_empty() {
        return Err("not embedded".to_string());
    }
    fs::create_dir_all(dir).map_err(|err| format!("create {}: {err}", dir.display()))?;

    let sum = Sha256::digest(data);
    let name = format!("picotool-{}.exe", hex(&sum[..6]));
    let out = dir.join(name);

    if matches_file_sha256(&out, sum.as_slice()) {
        return Ok(out);
    }
    let tmp = dir.join(format!("picotool-{}.part", util::unique_id("p")));
    let write_res = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut file| {
            file.write_all(data)?;
            file.sync_all()
        });
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("write {}: {err}", tmp.display()));
    }
    if let Err(err) = fs::rename(&tmp, &out) {
        let _ = fs::remove_file(&tmp);
        if !matches_file_sha256(&out, sum.as_slice()) {
            return Err(format!("install {}: {err}", out.display()));
        }
    }
    if !matches_file_sha256(&out, sum.as_slice()) {
        return Err(format!("verify {}: sha256 mismatch", out.display()));
    }
    Ok(out)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        write!(out, "{byte:02x}").expect("writing to a String cannot fail");
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extraction_names_the_file_after_the_content_hash() {
        let dir = tempfile::tempdir().unwrap();
        let first = extract(b"binary-one", dir.path()).unwrap();
        let again = extract(b"binary-one", dir.path()).unwrap();
        let other = extract(b"binary-two", dir.path()).unwrap();
        assert_eq!(first, again);
        assert_ne!(first, other);
        assert_eq!(fs::read(&first).unwrap(), b"binary-one");
        let name = first.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("picotool-")
                && std::path::Path::new(&name)
                    .extension()
                    .is_some_and(|ext| ext == "exe"),
            "{name}"
        );
        assert_eq!(name.len(), "picotool-".len() + 12 + ".exe".len());
    }

    #[test]
    fn empty_data_is_not_extractable() {
        let dir = tempfile::tempdir().unwrap();
        assert!(extract(&[], dir.path()).is_err());
    }

    #[cfg(not(feature = "embed_picotool"))]
    #[test]
    fn default_builds_report_not_embedded() {
        assert!(!embedded());
    }

    #[test]
    fn extract_replaces_tampered_existing_file_on_sha256_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let good = b"real-picotool-binary";
        let sum = Sha256::digest(good);
        let target = dir.path().join(format!("picotool-{}.exe", hex(&sum[..6])));
        fs::write(&target, b"tampered-malware").unwrap();

        let extracted = extract(good, dir.path()).unwrap();
        assert_eq!(extracted, target);
        assert_eq!(fs::read(&extracted).unwrap(), good);
    }
}
