use serde_json::{Value, json};

const SENSITIVE_TOKENS: &[&str] = &[
    "secret",
    "secrets",
    "token",
    "tokens",
    "password",
    "passwords",
    "passwd",
    "passphrase",
    "pwd",
    "apikey",
    "key",
    "keys",
    "private",
    "privkey",
    "credential",
    "credentials",
    "creds",
    "cred",
    "cookie",
    "cookies",
    "jwt",
    "bearer",
    "oauth",
    "webhook",
    "dsn",
    "auth",
    "authorization",
    "cert",
    "pem",
    "pfx",
    "p12",
    "signing",
    "signature",
    "encryption",
    "decryption",
    "hmac",
    "salt",
    "seed",
    "mnemonic",
    "pat",
    "vault",
    "netrc",
    "pgpass",
    "kubeconfig",
    "dockerconfig",
    "connstr",
    "connectionstring",
];

const SENSITIVE_EXACT_NAMES: &[&str] = &[
    "database_url",
    "db_url",
    "redis_url",
    "mongo_url",
    "mongodb_uri",
    "connection_string",
    "conn_str",
    "aws_access_key_id",
    "aws_secret_access_key",
    "aws_session_token",
    "github_token",
    "gh_token",
    "npm_token",
    "pypi_token",
    "nuget_api_key",
];

const SECRET_VALUE_PREFIXES: &[&str] = &[
    "-----begin ",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "sk-",
    "sk_live_",
    "rk_live_",
    "akia",
    "asia",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxs-",
    "aiza",
    "ya29.",
    "npm_",
    "pypi-",
    "hf_",
    "bearer ",
    "basic ",
    "dpapi:",
];

#[must_use]
pub(super) fn is_sensitive_env_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "pwd" || lower == "oldpwd" {
        return false;
    }
    if SENSITIVE_EXACT_NAMES.contains(&lower.as_str()) {
        return true;
    }
    lower
        .split(['_', '-', '.', ' '])
        .filter(|part| !part.is_empty())
        .any(|part| SENSITIVE_TOKENS.contains(&part))
}

fn looks_like_jwt(trimmed: &str) -> bool {
    if !trimmed.starts_with("eyJ") || trimmed.len() < 24 {
        return false;
    }
    let mut parts = trimmed.split('.');
    let (Some(head), Some(body), Some(sig), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let is_b64 = |segment: &str| {
        !segment.is_empty()
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'='))
    };
    is_b64(head) && is_b64(body) && is_b64(sig)
}

fn has_url_credentials(text: &str) -> bool {
    let Some(scheme_end) = text.find("://") else {
        return false;
    };
    let after = &text[scheme_end + 3..];
    let authority_end = after
        .find(['/', '?', '#', ' ', '\t', '\r', '\n'])
        .unwrap_or(after.len());
    let authority = &after[..authority_end];
    authority
        .rfind('@')
        .is_some_and(|at_pos| authority[..at_pos].contains(':'))
}

#[must_use]
pub(super) fn is_sensitive_env_value(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if SECRET_VALUE_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return true;
    }
    looks_like_jwt(trimmed) || has_url_credentials(trimmed)
}

#[must_use]
pub(super) fn redact_env_result(mut raw: Value) -> Value {
    let mut redacted_count = 0usize;
    if let Some(entries) = raw.get_mut("entries").and_then(Value::as_array_mut) {
        for entry in entries {
            let Some(obj) = entry.as_object_mut() else {
                continue;
            };
            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let value = obj
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if is_sensitive_env_name(&name) || is_sensitive_env_value(&value) {
                obj.insert("value".into(), json!("<redacted>"));
                obj.insert("redacted".into(), json!(true));
                redacted_count += 1;
            }
        }
    }
    if redacted_count > 0
        && let Some(root) = raw.as_object_mut()
    {
        root.insert("redacted_count".into(), json!(redacted_count));
    }
    raw
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_sensitive_env_names_and_values_while_keeping_standard_windows_vars() {
        for sensitive in [
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "OPENAI_API_KEY",
            "MY_APP_PASSWORD",
            "DATABASE_URL",
            "SLACK_WEBHOOK",
            "NPM_TOKEN",
            "AZURE_CLIENT_SECRET",
            "SIGNING_CERT",
        ] {
            assert!(is_sensitive_env_name(sensitive), "{sensitive} not flagged");
        }
        for safe in [
            "PATH",
            "PATHEXT",
            "COMPUTERNAME",
            "OS",
            "TEMP",
            "TMP",
            "PROCESSOR_ARCHITECTURE",
            "ProgramFiles",
            "SystemRoot",
            "USERNAME",
            "USERPROFILE",
            "PWD",
            "OLDPWD",
        ] {
            assert!(!is_sensitive_env_name(safe), "{safe} was falsely flagged");
        }
        let sample_jwt = [
            "eyJhbGciOiJIUzI1NiJ9",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
            "sig123",
        ]
        .join(".");
        for secret_val in [
            "ghp_1234567890abcdef",
            "sk-live-secret123",
            "Bearer abcdef123456",
            "-----BEGIN PRIVATE KEY-----\nabc",
            "postgres://admin:supersecret@db.internal:5432/app",
            sample_jwt.as_str(),
        ] {
            assert!(is_sensitive_env_value(secret_val), "{secret_val} missed");
        }
        assert!(!is_sensitive_env_value("C:\\Windows\\System32"));
        assert!(!is_sensitive_env_value("https://handoff.whyknot.dev"));

        let raw = json!({
            "scope": "process",
            "prefix": "",
            "count": 3,
            "entries": [
                {"scope": "process", "name": "PATH", "value": "C:\\Windows"},
                {"scope": "process", "name": "GITHUB_TOKEN", "value": "plain-value"},
                {"scope": "process", "name": "MY_SETTING", "value": "https://user:pw@host/db"}
            ]
        });
        let got = redact_env_result(raw);
        assert_eq!(got["redacted_count"], json!(2));
        assert_eq!(got["entries"][0]["value"], json!("C:\\Windows"));
        assert!(got["entries"][0].get("redacted").is_none());
        assert_eq!(got["entries"][1]["value"], json!("<redacted>"));
        assert_eq!(got["entries"][1]["redacted"], json!(true));
        assert_eq!(got["entries"][2]["value"], json!("<redacted>"));
        assert_eq!(got["entries"][2]["redacted"], json!(true));
    }
}
