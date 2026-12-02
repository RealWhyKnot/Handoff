use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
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

fn extract_once() -> Result<PathBuf, String> {
    let mut state = EXTRACTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(exe) = &state.path {
        return Ok(exe.clone());
    }
    if let Some(err) = &state.error {
        return Err(err.clone());
    }
    match extract(DATA, &std::env::temp_dir().join("handoff")) {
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

fn extract(data: &[u8], dir: &std::path::Path) -> Result<PathBuf, String> {
    if data.is_empty() {
        return Err("not embedded".to_string());
    }
    fs::create_dir_all(dir).map_err(|err| format!("create {}: {err}", dir.display()))?;

    let sum = Sha256::digest(data);
    let name = format!("picotool-{}.exe", hex(&sum[..6]));
    let out = dir.join(name);

    if out.exists() {
        return Ok(out);
    }
    let tmp = PathBuf::from(format!("{}.part", out.display()));
    fs::write(&tmp, data).map_err(|err| format!("write {}: {err}", tmp.display()))?;
    if let Err(err) = fs::rename(&tmp, &out) {
        let _ = fs::remove_file(&tmp);
        if !out.exists() {
            return Err(err.to_string());
        }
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
}
