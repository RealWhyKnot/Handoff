use serde_json::{Value, json};

use crate::dispatch::{Args, CapResult, Ctx, HandlerError, Router, handler};

use super::proc::{bool_arg, fill, int_arg, string_arg};
use super::pwsh::ps_single_quote;
use super::pwsh_out::run_pwsh_json;
use super::sys_env::is_sensitive_env_value;

const TEMPLATE: &str = r#"
$hive = @@HIVE@@
$key  = @@KEY@@
$value = @@VALUE@@
$hasValue = $@@HAS_VALUE@@
$recursive = $@@RECURSIVE@@
$max = @@MAX@@

$hiveRoots = @{
    HKLM = 'HKEY_LOCAL_MACHINE'
    HKCU = 'HKEY_CURRENT_USER'
    HKCR = 'HKEY_CLASSES_ROOT'
    HKU  = 'HKEY_USERS'
    HKCC = 'HKEY_CURRENT_CONFIG'
}
$root = "$hive`:\$key"
$providerBase = "Registry::$($hiveRoots[$hive])"
function To-ProviderPath($displayPath) {
    $rel = $displayPath.Substring($hive.Length + 2)
    return "$providerBase\$rel"
}
$rootProvider = To-ProviderPath $root
if (-not (Test-Path -LiteralPath $rootProvider)) {
    [ordered]@{
        error = "key not found"
        path  = $root
    } | ConvertTo-Json -Compress
    return
}

$noExpand = [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames

function Get-RegEntry($psPath) {
    $item = Get-Item -LiteralPath (To-ProviderPath $psPath) -ErrorAction Stop
    $entry = [ordered]@{
        path     = $psPath
        subkeys  = @($item.GetSubKeyNames())
        values   = @()
    }
    foreach ($n in $item.GetValueNames()) {
        $kind = $item.GetValueKind($n).ToString()
        $data = $item.GetValue($n, $null, $noExpand)
        if ($data -is [byte[]]) {
            $data = [Convert]::ToBase64String($data)
            $kind = "$kind+base64"
        } elseif ($data -is [string[]]) {
            $data = @($data)
        }
        $entry.values += [ordered]@{
            name = $n
            kind = $kind
            data = $data
        }
    }
    return $entry
}

if ($hasValue) {
    $item = Get-Item -LiteralPath $rootProvider -ErrorAction SilentlyContinue
    if (-not $item -or -not ($item.GetValueNames() -contains $value)) {
        [ordered]@{
            error = "value not found"
            path  = $root
            name  = $value
        } | ConvertTo-Json -Compress
        return
    }
    $kind = $item.GetValueKind($value).ToString()
    $data = $item.GetValue($value, $null, $noExpand)
    if ($data -is [byte[]]) {
        $data = [Convert]::ToBase64String($data)
        $kind = "$kind+base64"
    } elseif ($data -is [string[]]) {
        $data = @($data)
    }
    [ordered]@{
        path = $root
        name = $value
        kind = $kind
        data = $data
    } | ConvertTo-Json -Compress -Depth 6
    return
}

if (-not $recursive) {
    Get-RegEntry $root | ConvertTo-Json -Compress -Depth 6
    return
}

$visited = New-Object System.Collections.Generic.List[object]
$stack = New-Object System.Collections.Stack
$stack.Push($root)
while ($stack.Count -gt 0 -and $visited.Count -lt $max) {
    $current = $stack.Pop()
    try {
        $entry = Get-RegEntry $current
        $visited.Add($entry) | Out-Null
        foreach ($sub in $entry.subkeys) {
            if ($visited.Count + $stack.Count -ge $max) { break }
            $stack.Push(($current.TrimEnd('\') + '\' + $sub))
        }
    } catch {
    }
}
[ordered]@{
    path     = $root
    count    = $visited.Count
    max      = $max
    entries  = $visited.ToArray()
} | ConvertTo-Json -Compress -Depth 6
"#;

const HIVES: [&str; 5] = ["HKLM", "HKCU", "HKCR", "HKU", "HKCC"];

const BLOCKED_HKLM_PREFIXES: &[&str] = &[
    "sam",
    "security",
    "system\\currentcontrolset\\control\\lsa",
    "system\\currentcontrolset\\control\\securityproviders\\wdigest",
    "system\\currentcontrolset\\services\\rasman\\parameters",
];

const BLOCKED_SHARED_PREFIXES: &[&str] = &[
    "software\\martin prikryl\\winscp 2\\sessions",
    "software\\martin prikryl\\winscp 2\\configuration\\security",
    "software\\simontatham\\putty\\sessions",
    "software\\simontatham\\putty\\sshhostkeys",
    "software\\openssh",
    "software\\tightvnc",
    "software\\realvnc",
    "software\\orl\\winvnc3",
    "software\\ultravnc",
    "software\\filezilla",
    "software\\mobatek\\mobaxterm",
    "software\\heidisql\\servers",
    "software\\premiumsoft\\navicat",
    "software\\openvpn-gui",
    "software\\microsoft\\terminal server client\\servers",
    "software\\policies\\microsoft\\windows\\credentialsdelegation",
    "software\\microsoft\\protected storage system provider",
    "software\\microsoft\\cryptography\\protect",
    "software\\microsoft\\systemcertificates\\my",
    "software\\microsoft\\identitycrl",
    "software\\microsoft\\tokenbroker",
    "software\\microsoft\\oneauth",
    "software\\microsoft\\onedrive\\accounts",
    "software\\microsoft\\windows\\currentversion\\internet settings\\connections",
    "software\\microsoft\\windows\\currentversion\\authentication\\credential providers",
];

const SENSITIVE_VALUE_TOKENS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "apikey",
    "credential",
    "privatekey",
    "dpapimasterkey",
    "masterkey",
    "accesskey",
    "secretkey",
    "authkey",
    "cookie",
];

pub fn register(router: &mut Router) {
    super::register_specs(
        router,
        include_str!("specs/reg.json"),
        vec![("reg.query", handler(reg_query))],
    );
}

fn key_char_allowed(character: char) -> bool {
    character.is_ascii_alphanumeric() || " _-.\\/()[]@:".contains(character)
}

fn strip_control_set(norm: &str) -> Option<String> {
    let rest = norm.strip_prefix("system\\controlset")?;
    let sep = rest.find('\\')?;
    if !rest[..sep].bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(format!("system\\currentcontrolset{}", &rest[sep..]))
}

const HIVE_ROOT_PREFIXES: &[&str] = &[
    "hkey_local_machine",
    "hkey_current_user",
    "hkey_classes_root",
    "hkey_users",
    "hkey_current_config",
    "hklm:",
    "hkcu:",
    "hkcr:",
    "hku:",
    "hkcc:",
];

fn strip_leading_hive_root(text: &str) -> Option<&str> {
    let lower = text.to_ascii_lowercase();
    HIVE_ROOT_PREFIXES
        .iter()
        .find(|prefix| lower.starts_with(**prefix))
        .map(|prefix| &text[prefix.len()..])
}

fn canonical_registry_key(key: &str) -> String {
    let mut current = key
        .split(['\\', '/'])
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect::<Vec<_>>()
        .join("\\");
    while let Some(rest) = strip_leading_hive_root(&current) {
        current = rest
            .split(['\\', '/'])
            .filter(|segment| !segment.is_empty() && *segment != ".")
            .collect::<Vec<_>>()
            .join("\\");
    }
    current
}

fn normalize_registry_key(hive: &str, key: &str) -> String {
    let lower = canonical_registry_key(key).to_ascii_lowercase();
    let without_sid = if hive.eq_ignore_ascii_case("HKU") {
        lower
            .split_once('\\')
            .map_or(lower.as_str(), |(_, tail)| tail)
    } else {
        lower.as_str()
    };
    let normalized = without_sid
        .strip_prefix("software\\wow6432node\\")
        .map_or_else(
            || without_sid.to_string(),
            |tail| format!("software\\{tail}"),
        );
    strip_control_set(&normalized).unwrap_or(normalized)
}

fn matches_prefix(norm: &str, prefix: &str) -> bool {
    norm == prefix
        || (norm.len() > prefix.len()
            && norm.starts_with(prefix)
            && norm.as_bytes()[prefix.len()] == b'\\')
}

#[must_use]
pub fn is_blocked_registry_key(hive: &str, key: &str) -> bool {
    let norm = normalize_registry_key(hive, key);
    if hive.eq_ignore_ascii_case("HKLM")
        && BLOCKED_HKLM_PREFIXES
            .iter()
            .any(|prefix| matches_prefix(&norm, prefix))
    {
        return true;
    }
    BLOCKED_SHARED_PREFIXES
        .iter()
        .any(|prefix| matches_prefix(&norm, prefix))
}

fn is_sensitive_value_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let compact: String = lower.chars().filter(char::is_ascii_alphanumeric).collect();
    SENSITIVE_VALUE_TOKENS
        .iter()
        .any(|token| compact.contains(token))
}

fn is_blocked_ps_path(ps_path: &str) -> bool {
    let Some((hive, key)) = ps_path.split_once(":\\") else {
        return false;
    };
    is_blocked_registry_key(hive, key)
}

fn redact_value_object(obj: &mut serde_json::Map<String, Value>) {
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let value_is_secret = obj
        .get("data")
        .and_then(Value::as_str)
        .is_some_and(is_sensitive_env_value);
    if is_sensitive_value_name(&name) || value_is_secret {
        obj.insert("data".into(), json!("<redacted>"));
        obj.insert("redacted".into(), json!(true));
    }
}

fn redact_entry_values(entry: &mut serde_json::Map<String, Value>) {
    if let Some(values) = entry.get_mut("values").and_then(Value::as_array_mut) {
        for value in values {
            if let Some(obj) = value.as_object_mut() {
                redact_value_object(obj);
            }
        }
    }
}

#[must_use]
pub fn filter_reg_result(mut raw: Value) -> Value {
    let Some(root) = raw.as_object_mut() else {
        return raw;
    };
    let root_blocked = root
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(is_blocked_ps_path);
    if let Some(entries) = root.get_mut("entries").and_then(Value::as_array_mut) {
        entries.retain(|item| {
            item.get("path")
                .and_then(Value::as_str)
                .is_none_or(|path| !is_blocked_ps_path(path))
        });
        for item in entries.iter_mut() {
            if let Some(obj) = item.as_object_mut() {
                redact_entry_values(obj);
            }
        }
        let count = entries.len();
        root.insert("count".into(), json!(count));
    } else if root_blocked {
        if let Some(values) = root.get_mut("values").and_then(Value::as_array_mut) {
            values.clear();
        }
        if root.contains_key("data") {
            root.insert("data".into(), json!("<redacted>"));
            root.insert("redacted".into(), json!(true));
        }
    } else if root.contains_key("values") {
        redact_entry_values(root);
    } else if root.contains_key("name") && root.contains_key("data") {
        redact_value_object(root);
    }
    raw
}

pub fn query_script(args: &Args) -> Result<String, HandlerError> {
    let hive = string_arg(args, "hive", "").trim().to_uppercase();
    let key = string_arg(args, "key", "");
    let has_value = args.get("value").is_some_and(Value::is_string);
    let value = string_arg(args, "value", "");
    let recursive = bool_arg(args, "recursive", false);
    let mut max = int_arg(args, "max_results", 0);

    let hive = if hive.is_empty() {
        "HKLM".to_string()
    } else {
        hive
    };
    if !HIVES.contains(&hive.as_str()) {
        return Err(HandlerError::plain(
            "reg.query: hive must be one of HKLM, HKCU, HKCR, HKU, HKCC",
        ));
    }

    let raw_key = key.trim().trim_start_matches(['\\', '/']);
    if raw_key.is_empty() {
        return Err(HandlerError::plain("reg.query: 'key' is required"));
    }
    if raw_key.len() > 512 {
        return Err(HandlerError::plain("reg.query: 'key' is too long"));
    }
    if !raw_key.chars().all(key_char_allowed) {
        return Err(HandlerError::plain(
            "reg.query: 'key' contains unsupported characters",
        ));
    }
    if raw_key.contains("..") {
        return Err(HandlerError::plain("reg.query: 'key' may not contain '..'"));
    }
    let key = canonical_registry_key(raw_key);
    if key.is_empty() {
        return Err(HandlerError::plain("reg.query: 'key' is required"));
    }
    if is_blocked_registry_key(&hive, &key) {
        return Err(HandlerError::plain(format!(
            "reg.query: won't read {hive}\\{key} because it can hold passwords or keys"
        )));
    }

    let value = value.trim().to_string();
    if value.len() > 256 {
        return Err(HandlerError::plain("reg.query: 'value' is too long"));
    }

    if max <= 0 {
        max = 200;
    }
    if max > 2000 {
        max = 2000;
    }

    Ok(fill(
        TEMPLATE,
        &[
            ("@@HIVE@@", &ps_single_quote(&hive)),
            ("@@KEY@@", &ps_single_quote(&key)),
            ("@@VALUE@@", &ps_single_quote(&value)),
            ("@@HAS_VALUE@@", if has_value { "true" } else { "false" }),
            ("@@RECURSIVE@@", if recursive { "true" } else { "false" }),
            ("@@MAX@@", &max.to_string()),
        ],
    ))
}

async fn reg_query(ctx: Ctx, args: Args) -> CapResult {
    let script = query_script(&args)?;
    let raw = run_pwsh_json(&ctx.cancel, &script)
        .await
        .map_err(HandlerError::from)?;
    Ok(filter_reg_result(raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn args(value: Value) -> Args {
        serde_json::from_value(value).unwrap_or_default()
    }

    #[test]
    fn registers_reg_query_with_a_full_spec() {
        let mut router = Router::new();
        register(&mut router);
        assert_eq!(router.kinds(), vec!["reg.query"]);
        let spec = router.spec_for("reg.query").unwrap();
        assert_eq!(spec.label, "Query registry");
        assert!(
            spec.params
                .iter()
                .any(|parameter| parameter.name == "key" && parameter.required)
        );
    }

    #[test]
    fn rejects_a_bad_hive() {
        let err = query_script(&args(json!({"hive": "HKBOGUS", "key": "SOFTWARE"}))).unwrap_err();
        assert!(err.message.contains("hive must be"), "{}", err.message);
    }

    #[test]
    fn rejects_a_missing_key() {
        let err = query_script(&args(json!({"hive": "HKLM"}))).unwrap_err();
        assert!(err.message.contains("'key' is required"), "{}", err.message);
        let err = query_script(&args(json!({"key": " \\/ "}))).unwrap_err();
        assert!(err.message.contains("'key' is required"), "{}", err.message);
    }

    #[test]
    fn rejects_path_traversal() {
        let err = query_script(&args(
            json!({"hive": "HKLM", "key": "SOFTWARE\\..\\SECRET"}),
        ))
        .unwrap_err();
        assert!(err.message.contains(".."), "{}", err.message);
    }

    #[test]
    fn rejects_bad_characters() {
        let err = query_script(&args(json!({"hive": "HKLM", "key": "SOFTWARE;DROP"}))).unwrap_err();
        assert!(
            err.message.contains("unsupported characters"),
            "{}",
            err.message
        );
        let err = query_script(&args(json!({"key": "SOFTWARE\u{e9}"}))).unwrap_err();
        assert!(
            err.message.contains("unsupported characters"),
            "{}",
            err.message
        );
    }

    #[test]
    fn rejects_over_long_key_and_value() {
        let err = query_script(&args(json!({"key": "a".repeat(513)}))).unwrap_err();
        assert!(err.message.contains("'key' is too long"), "{}", err.message);
        let err = query_script(&args(json!({"key": "a", "value": "v".repeat(257)}))).unwrap_err();
        assert!(
            err.message.contains("'value' is too long"),
            "{}",
            err.message
        );
    }

    #[test]
    fn normalizes_and_quotes_the_arguments() {
        let script = query_script(&args(json!({
            "hive": " hkcu ",
            "key": "\\Software\\Microsoft (x86)\\Co",
            "value": " Don't ",
            "recursive": true,
            "max_results": 99999
        })))
        .unwrap();
        assert!(script.contains("$hive = 'HKCU'"));
        assert!(script.contains("$key  = 'Software\\Microsoft (x86)\\Co'"));
        assert!(script.contains("$value = 'Don''t'"));
        assert!(script.contains("$hasValue = $true"));
        assert!(script.contains("$recursive = $true"));
        assert!(script.contains("$max = 2000"));
        assert!(script.contains("$root = \"$hive`:\\$key\""));
        assert!(script.contains("DoNotExpandEnvironmentNames"));
        assert!(!script.contains("@@"));
    }

    #[test]
    fn defaults_to_hklm_and_two_hundred_rows() {
        let script = query_script(&args(json!({"key": "SOFTWARE"}))).unwrap();
        assert!(script.contains("$hive = 'HKLM'"));
        assert!(script.contains("$hasValue = $false"));
        assert!(script.contains("$recursive = $false"));
        assert!(script.contains("$max = 200"));
        let default_val = query_script(&args(json!({"key": "SOFTWARE", "value": ""}))).unwrap();
        assert!(default_val.contains("$hasValue = $true"));
    }

    #[test]
    fn blocks_credential_registry_keys_across_hives_and_wow64() {
        for (hive, key) in [
            ("HKCU", "Software\\Martin Prikryl\\WinSCP 2\\Sessions"),
            (
                "HKU",
                "S-1-5-21-123456-789\\Software\\Martin Prikryl\\WinSCP 2\\Sessions",
            ),
            (
                "HKLM",
                "SOFTWARE\\WOW6432Node\\Martin Prikryl\\WinSCP 2\\Sessions",
            ),
            ("HKLM", "SAM\\SAM\\Domains\\Account"),
            ("HKLM", "SECURITY\\Policy\\Secrets"),
            ("HKLM", "SYSTEM\\CurrentControlSet\\Control\\Lsa"),
            ("HKLM", "SYSTEM\\ControlSet001\\Control\\Lsa"),
            ("HKCU", "Software\\SimonTatham\\PuTTY\\Sessions\\prod"),
            ("HKCU", "Software\\TightVNC\\Server"),
            ("HKCU", "Software\\Microsoft\\SystemCertificates\\My"),
        ] {
            assert!(
                query_script(&args(json!({"hive": hive, "key": key}))).is_err(),
                "{hive}\\{key} was allowed"
            );
        }
        assert!(
            query_script(&args(json!({
                "hive": "HKLM",
                "key": "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion",
                "value": "ProductName"
            })))
            .is_ok()
        );
    }

    #[test]
    fn filter_reg_result_strips_blocked_subtrees_and_redacts_sensitive_values() {
        let raw = json!({
            "path": "HKCU:\\Software\\Martin Prikryl",
            "count": 2,
            "max": 200,
            "entries": [
                {
                    "path": "HKCU:\\Software\\Martin Prikryl\\WinSCP 2\\Sessions\\prod",
                    "subkeys": [],
                    "values": [{"name": "Password", "kind": "String", "data": "secret"}]
                },
                {
                    "path": "HKCU:\\Software\\Martin Prikryl\\WinSCP 2\\Configuration",
                    "subkeys": [],
                    "values": [
                        {"name": "Version", "kind": "String", "data": "6.3"},
                        {"name": "ProxyPassword", "kind": "String", "data": "hunter2"}
                    ]
                }
            ]
        });
        let filtered = filter_reg_result(raw);
        assert_eq!(filtered["count"], json!(1));
        assert_eq!(filtered["entries"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["entries"][0]["values"][0]["data"], json!("6.3"));
        assert_eq!(
            filtered["entries"][0]["values"][1]["data"],
            json!("<redacted>")
        );
        assert_eq!(filtered["entries"][0]["values"][1]["redacted"], json!(true));
    }

    #[test]
    fn blocks_registry_bypass_variants_with_duplicate_slashes_and_dot_segments() {
        for (hive, key) in [
            ("HKLM", ".\\SAM"),
            ("HKLM", "SYSTEM\\\\CurrentControlSet\\Control\\Lsa"),
            ("HKLM", ".\\SYSTEM\\CurrentControlSet\\Control\\Lsa"),
            ("HKLM", "SYSTEM\\ControlSet001\\.\\Control\\Lsa"),
            (
                "HKLM",
                "SOFTWARE\\\\WOW6432Node\\Microsoft\\SystemCertificates\\My",
            ),
            ("HKCU", "Software\\\\Microsoft\\SystemCertificates\\My"),
            ("HKCU", ".\\Software\\Microsoft\\SystemCertificates\\My"),
            ("HKCU", "Software//Martin Prikryl\\WinSCP 2\\Sessions"),
            (
                "HKU",
                "S-1-5-21-123456-789\\\\Software\\Microsoft\\SystemCertificates\\My",
            ),
            (
                "HKU",
                ".\\S-1-5-21-123456-789\\Software\\Martin Prikryl\\WinSCP 2\\Sessions",
            ),
        ] {
            assert!(
                query_script(&args(json!({"hive": hive, "key": key}))).is_err(),
                "{hive}\\{key} bypassed blocklist"
            );
        }

        let raw = json!({
            "path": "HKCU:\\.\\Software\\\\Microsoft",
            "count": 2,
            "max": 200,
            "entries": [
                {
                    "path": "HKCU:\\.\\Software\\\\Microsoft\\SystemCertificates\\My",
                    "subkeys": [],
                    "values": [{"name": "Blob", "kind": "Binary", "data": "deadbeef"}]
                },
                {
                    "path": "HKCU:\\Software\\Microsoft\\Notepad",
                    "subkeys": [],
                    "values": [{"name": "StatusBar", "kind": "DWord", "data": 1}]
                }
            ]
        });
        let filtered = filter_reg_result(raw);
        assert_eq!(filtered["count"], json!(1));
        assert_eq!(filtered["entries"].as_array().unwrap().len(), 1);
        assert_eq!(
            filtered["entries"][0]["path"],
            json!("HKCU:\\Software\\Microsoft\\Notepad")
        );
    }

    #[test]
    fn blocks_registry_bypass_via_hive_root_prefixes() {
        for (hive, key) in [
            ("HKLM", "HKEY_LOCAL_MACHINE\\SAM"),
            ("HKLM", "HKEY_LOCAL_MACHINESAM"),
            (
                "HKLM",
                "HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\Lsa",
            ),
            (
                "HKLM",
                "HKEY_LOCAL_MACHINESYSTEM\\CurrentControlSet\\Control\\Lsa",
            ),
            ("HKLM", "HKEY_LOCAL_MACHINE\\HKEY_LOCAL_MACHINE\\SAM"),
            ("HKLM", "HKEY_LOCAL_MACHINE\\HKEY_LOCAL_MACHINESAM"),
            ("HKLM", "HKLM:\\SAM"),
            ("HKLM", "HKEY_LOCAL_MACHINE"),
            (
                "HKCU",
                "HKEY_CURRENT_USER\\Software\\Microsoft\\SystemCertificates\\My",
            ),
            (
                "HKCU",
                "HKEY_CURRENT_USERSoftware\\Microsoft\\SystemCertificates\\My",
            ),
            (
                "HKCU",
                "HKEY_CURRENT_USER\\Software\\Martin Prikryl\\WinSCP 2\\Sessions",
            ),
            (
                "HKU",
                "HKEY_USERS\\S-1-5-21-123456-789\\Software\\Microsoft\\SystemCertificates\\My",
            ),
        ] {
            assert!(
                query_script(&args(json!({"hive": hive, "key": key}))).is_err(),
                "{hive}\\{key} bypassed blocklist"
            );
        }

        let single = filter_reg_result(json!({
            "path": "HKLM:\\HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\Lsa",
            "subkeys": [],
            "values": [{"name": "Bounds", "kind": "Binary", "data": "deadbeef"}]
        }));
        assert_eq!(single["values"], json!([]));

        let unseparated_single = filter_reg_result(json!({
            "path": "HKLM:\\HKEY_LOCAL_MACHINESYSTEM\\CurrentControlSet\\Control\\Lsa",
            "subkeys": [],
            "values": [{"name": "Bounds", "kind": "Binary", "data": "deadbeef"}]
        }));
        assert_eq!(unseparated_single["values"], json!([]));

        let script = query_script(&args(json!({
            "hive": "HKLM",
            "key": "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"
        })))
        .unwrap();
        assert!(script.contains("Registry::$($hiveRoots[$hive])"));

        let recursive = filter_reg_result(json!({
            "path": "HKCU:\\HKEY_CURRENT_USER\\Software\\Microsoft",
            "count": 2,
            "max": 200,
            "entries": [
                {
                    "path": "HKCU:\\HKEY_CURRENT_USER\\Software\\Microsoft\\SystemCertificates\\My",
                    "subkeys": [],
                    "values": [{"name": "Blob", "kind": "Binary", "data": "deadbeef"}]
                },
                {
                    "path": "HKCU:\\Software\\Microsoft\\Notepad",
                    "subkeys": [],
                    "values": [{"name": "StatusBar", "kind": "DWord", "data": 1}]
                }
            ]
        }));
        assert_eq!(recursive["count"], json!(1));
        assert_eq!(recursive["entries"].as_array().unwrap().len(), 1);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn recursive_reg_query_returns_entries_on_windows_powershell() {
        let out = reg_query(
            Ctx::default(),
            args(json!({
                "hive": "HKLM",
                "key": "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion",
                "recursive": true,
                "max_results": 3
            })),
        )
        .await
        .unwrap();
        let entries = out["entries"].as_array().unwrap();
        assert!(
            (1..=3).contains(&entries.len()),
            "got {} entries",
            entries.len()
        );
        assert_eq!(
            out["path"],
            json!("HKLM:\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion")
        );
        assert_eq!(
            entries[0]["path"],
            json!("HKLM:\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion")
        );
    }
}
