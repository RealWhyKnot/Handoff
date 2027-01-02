use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use crate::util;

pub const DEFAULT_RELAY_URL: &str = "https://handoff.whyknot.dev";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Str,
    Bool,
    Duration,
    List,
}

#[derive(Debug, Clone, Copy)]
pub struct Def {
    pub name: &'static str,
    pub key: &'static str,
    pub kind: Kind,
    pub usage: &'static str,
    pub default: &'static str,
}

impl Def {
    #[must_use]
    pub const fn string(name: &'static str, usage: &'static str, default: &'static str) -> Def {
        Def {
            name,
            key: name,
            kind: Kind::Str,
            usage,
            default,
        }
    }

    #[must_use]
    pub const fn boolean(name: &'static str, usage: &'static str) -> Def {
        Def {
            name,
            key: name,
            kind: Kind::Bool,
            usage,
            default: "false",
        }
    }

    #[must_use]
    pub const fn duration(name: &'static str, usage: &'static str, default: &'static str) -> Def {
        Def {
            name,
            key: name,
            kind: Kind::Duration,
            usage,
            default,
        }
    }

    #[must_use]
    pub const fn list(name: &'static str, usage: &'static str) -> Def {
        Def {
            name,
            key: name,
            kind: Kind::List,
            usage,
            default: "",
        }
    }

    #[must_use]
    pub const fn alias_of(mut self, key: &'static str) -> Def {
        self.key = key;
        self
    }

    fn is_zero_default(&self) -> bool {
        match self.kind {
            Kind::Str | Kind::List => self.default.is_empty(),
            Kind::Bool => self.default == "false",
            Kind::Duration => {
                util::parse_go_duration(self.default).is_none_or(|duration| duration.is_zero())
            }
        }
    }
}

pub const SHARED: [Def; 7] = [
    Def::string("relay", "relay base URL", ""),
    Def::boolean("json", "print machine-readable output"),
    Def::boolean("quiet", "print less"),
    Def::boolean("verbose", "print more"),
    Def::string("log-dir", "directory for the support log", ""),
    Def::string("audit-dir", "directory for the audit log", ""),
    Def::string("config", "path to a config file", ""),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlagError {
    Help,
    Message(String),
}

impl fmt::Display for FlagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlagError::Help => f.write_str("flag: help requested"),
            FlagError::Message(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for FlagError {}

#[derive(Debug, Clone, Default)]
pub struct Parsed {
    values: BTreeMap<&'static str, Vec<String>>,
    defaults: BTreeMap<&'static str, &'static str>,
    seen: BTreeSet<String>,
    pub args: Vec<String>,
}

impl Parsed {
    #[must_use]
    pub fn string(&self, key: &str) -> String {
        self.values
            .get(key)
            .and_then(|values| values.last().cloned())
            .unwrap_or_else(|| self.defaults.get(key).copied().unwrap_or("").to_string())
    }

    #[must_use]
    pub fn boolean(&self, key: &str) -> bool {
        self.values
            .get(key)
            .and_then(|values| values.last())
            .map(String::as_str)
            .or_else(|| self.defaults.get(key).copied())
            .is_some_and(|value| parse_go_bool(value).unwrap_or(false))
    }

    #[must_use]
    pub fn duration(&self, key: &str) -> Duration {
        let raw = self.string(key);
        util::parse_go_duration(&raw).unwrap_or_default()
    }

    #[must_use]
    pub fn list(&self, key: &str) -> Vec<String> {
        self.values.get(key).cloned().unwrap_or_default()
    }

    #[must_use]
    pub fn was_set(&self, name: &str) -> bool {
        self.seen.contains(name)
    }
}

#[must_use]
pub fn parse_go_bool(text: &str) -> Option<bool> {
    match text {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct FlagSet {
    name: String,
    defs: Vec<Def>,
}

impl FlagSet {
    #[must_use]
    pub fn new(name: &str, extra: &[Def]) -> FlagSet {
        let mut defs: Vec<Def> = SHARED.to_vec();
        defs.extend_from_slice(extra);
        FlagSet {
            name: name.to_string(),
            defs,
        }
    }

    #[must_use]
    pub fn defs(&self) -> &[Def] {
        &self.defs
    }

    fn lookup(&self, name: &str) -> Option<&Def> {
        self.defs.iter().find(|definition| definition.name == name)
    }

    #[must_use]
    pub fn usage_text(&self) -> String {
        let mut out = format!("Usage of {}:\n", self.name);
        let mut sorted: Vec<&Def> = self.defs.iter().collect();
        sorted.sort_by_key(|definition| definition.name);
        for definition in sorted {
            let mut line = format!("  -{}", definition.name);
            let type_name = match definition.kind {
                Kind::Bool => "",
                Kind::Str => "string",
                Kind::Duration => "duration",
                Kind::List => "value",
            };
            if !type_name.is_empty() {
                line.push(' ');
                line.push_str(type_name);
            }
            if line.len() <= 4 {
                line.push('\t');
            } else {
                line.push_str("\n    \t");
            }
            line.push_str(&definition.usage.replace('\n', "\n    \t"));
            if !definition.is_zero_default() {
                if definition.kind == Kind::Str {
                    let _ = write!(line, " (default {})", util::go_quote(definition.default));
                } else {
                    let _ = write!(line, " (default {})", definition.default);
                }
            }
            line.push('\n');
            out.push_str(&line);
        }
        out
    }

    fn fail(&self, message: String) -> FlagError {
        crate::outln!("{message}");
        crate::out!("{}", self.usage_text());
        FlagError::Message(message)
    }

    #[must_use]
    pub fn reorder_flags_first(&self, args: &[String]) -> Vec<String> {
        let takes_value = |name: &str| {
            self.lookup(name)
                .is_some_and(|definition| definition.kind != Kind::Bool)
        };

        let mut flags: Vec<String> = Vec::new();
        let mut positional: Vec<String> = Vec::new();
        let mut index = 0;
        while index < args.len() {
            let arg = &args[index];
            if arg == "--" {
                positional.extend_from_slice(&args[index + 1..]);
                break;
            }
            if !arg.starts_with('-') || arg == "-" {
                positional.push(arg.clone());
                index += 1;
                continue;
            }

            flags.push(arg.clone());
            let name = arg.trim_start_matches('-');
            if name.contains('=') {
                index += 1;
                continue;
            }
            if takes_value(name) && index + 1 < args.len() {
                index += 1;
                flags.push(args[index].clone());
            }
            index += 1;
        }
        flags.extend(positional);
        flags
    }

    pub fn parse(&self, args: &[String]) -> Result<Parsed, FlagError> {
        let mut parsed = Parsed::default();
        for definition in &self.defs {
            parsed.defaults.insert(definition.key, definition.default);
        }

        let mut index = 0;
        while index < args.len() {
            let arg = &args[index];
            if arg.len() < 2 || !arg.starts_with('-') {
                break;
            }
            index += 1;
            let mut minuses = 1;
            if arg.as_bytes()[1] == b'-' {
                minuses = 2;
                if arg.len() == 2 {
                    break;
                }
            }
            let body = &arg[minuses..];
            if body.is_empty() || body.starts_with('-') || body.starts_with('=') {
                return Err(self.fail(format!("bad flag syntax: {arg}")));
            }
            let (name, inline) = match body.split_once('=') {
                Some((flag_name, flag_value)) => (flag_name, Some(flag_value.to_string())),
                None => (body, None),
            };

            let Some(definition) = self.lookup(name).copied() else {
                if name == "help" || name == "h" {
                    crate::out!("{}", self.usage_text());
                    return Err(FlagError::Help);
                }
                return Err(self.fail(format!("flag provided but not defined: -{name}")));
            };

            let value = if definition.kind == Kind::Bool {
                match inline {
                    Some(raw_value) => {
                        if parse_go_bool(&raw_value).is_none() {
                            return Err(self.fail(format!(
                                "invalid boolean value {} for -{name}: parse error",
                                util::go_quote(&raw_value)
                            )));
                        }
                        raw_value
                    }
                    None => "true".to_string(),
                }
            } else {
                let raw_value = match inline {
                    Some(raw_value) => raw_value,
                    None if index < args.len() => {
                        index += 1;
                        args[index - 1].clone()
                    }
                    None => {
                        return Err(self.fail(format!("flag needs an argument: -{name}")));
                    }
                };
                if definition.kind == Kind::Duration
                    && util::parse_go_duration(&raw_value).is_none()
                {
                    return Err(self.fail(format!(
                        "invalid value {} for flag -{name}: parse error",
                        util::go_quote(&raw_value)
                    )));
                }
                raw_value
            };

            parsed.values.entry(definition.key).or_default().push(value);
            parsed.seen.insert(name.to_string());
        }

        parsed.args = args[index.min(args.len())..].to_vec();
        Ok(parsed)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Verbosity {
    #[default]
    Normal,
    Quiet,
    Verbose,
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub relay: String,
    pub json: bool,
    pub verbosity: Verbosity,
    pub log_dir: String,
    pub audit_dir: String,
    pub config: String,
    pub keep_awake: bool,
}

#[derive(Deserialize, Default)]
struct FileConfig {
    #[serde(default)]
    relay: String,
    #[serde(default)]
    log_dir: String,
    #[serde(default)]
    audit_dir: String,
    #[serde(default)]
    keep_awake: Option<bool>,
}

pub type Env<'lookup> = &'lookup dyn Fn(&str) -> String;

fn trimmed_first(values: &[&str]) -> String {
    util::first_non_empty(values)
}

impl Options {
    pub fn resolve(&mut self, env: Env<'_>) -> Result<(), String> {
        let cfg = load_config(&self.config, env);

        if self.relay.is_empty() {
            self.relay = trimmed_first(&[&env("HANDOFF_RELAY"), &cfg.relay, DEFAULT_RELAY_URL]);
        }
        if self.log_dir.is_empty() {
            self.log_dir = trimmed_first(&[&env("HANDOFF_LOG_DIR"), &cfg.log_dir]);
        }
        if self.audit_dir.is_empty() {
            self.audit_dir = trimmed_first(&[&env("HANDOFF_AUDIT_DIR"), &cfg.audit_dir]);
        }

        self.keep_awake = cfg.keep_awake.unwrap_or(true);

        self.relay = self.relay.trim().trim_end_matches('/').to_string();
        let valid = url::Url::parse(&self.relay).is_ok_and(|parsed_url| {
            parsed_url.host_str().is_some_and(|host| !host.is_empty())
                && (parsed_url.scheme() == "http" || parsed_url.scheme() == "https")
        });
        if !valid {
            return Err(format!(
                "relay must be an http or https URL, got {}",
                util::go_quote(&self.relay)
            ));
        }
        Ok(())
    }
}

fn load_config(explicit: &str, env: Env<'_>) -> FileConfig {
    let mut path = explicit.to_string();
    if path.is_empty() {
        path = env("HANDOFF_CONFIG");
    }
    let mut path_buf: Option<PathBuf> = (!path.is_empty()).then(|| PathBuf::from(&path));
    if path_buf.is_none() {
        path_buf = util::user_config_dir_from(env)
            .map(|dir| dir.join("whyknot").join("handoff").join("config.json"));
    }
    let Some(path) = path_buf else {
        return FileConfig::default();
    };

    let data = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) => {
            if !explicit.is_empty() && err.kind() != std::io::ErrorKind::NotFound {
                crate::errln!("warning: could not read config {}: {err}", path.display());
            }
            return FileConfig::default();
        }
    };

    match serde_json::from_slice::<Option<FileConfig>>(&data) {
        Ok(cfg) => cfg.unwrap_or_default(),
        Err(err) => {
            crate::errln!(
                "warning: ignoring malformed config {}: {err}",
                path.display()
            );
            FileConfig::default()
        }
    }
}

pub fn parse_options(
    name: &str,
    args: &[String],
    extra: &[Def],
) -> Result<(Options, Parsed), FlagError> {
    parse_options_with(name, args, extra, &util::env_var)
}

pub fn parse_options_with(
    name: &str,
    args: &[String],
    extra: &[Def],
    env: Env<'_>,
) -> Result<(Options, Parsed), FlagError> {
    let set = FlagSet::new(name, extra);
    let parsed = set.parse(&set.reorder_flags_first(args))?;

    let verbosity = if parsed.boolean("verbose") {
        Verbosity::Verbose
    } else if parsed.boolean("quiet") {
        Verbosity::Quiet
    } else {
        Verbosity::Normal
    };
    let mut opts = Options {
        relay: parsed.string("relay"),
        json: parsed.boolean("json"),
        verbosity,
        log_dir: parsed.string("log-dir"),
        audit_dir: parsed.string("audit-dir"),
        config: parsed.string("config"),
        keep_awake: true,
    };

    if parsed.was_set("relay") && opts.relay.trim().is_empty() {
        return Err(FlagError::Message(
            "--relay was given but empty".to_string(),
        ));
    }

    opts.resolve(env).map_err(FlagError::Message)?;
    Ok((opts, parsed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> String + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        move |key| map.get(key).cloned().unwrap_or_default()
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(std::string::ToString::to_string).collect()
    }

    fn config_file(dir: &tempfile::TempDir, name: &str, body: &str) -> String {
        let path = dir.path().join(name);
        std::fs::write(&path, body).unwrap();
        path.display().to_string()
    }

    #[test]
    fn relay_precedence_flag_beats_env_beats_config_beats_default() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config_file(&dir, "config.json", r#"{"relay":"https://config.example"}"#);

        let env = env_of(&[("HANDOFF_RELAY", ""), ("HANDOFF_CONFIG", "")]);
        let (opts, _) = parse_options_with("test", &[], &[], &env).unwrap();
        assert_eq!(opts.relay, DEFAULT_RELAY_URL);

        let env = env_of(&[("HANDOFF_RELAY", ""), ("HANDOFF_CONFIG", &cfg)]);
        let (opts, _) = parse_options_with("test", &[], &[], &env).unwrap();
        assert_eq!(opts.relay, "https://config.example");

        let env = env_of(&[
            ("HANDOFF_RELAY", "https://env.example"),
            ("HANDOFF_CONFIG", &cfg),
        ]);
        let (opts, _) = parse_options_with("test", &[], &[], &env).unwrap();
        assert_eq!(opts.relay, "https://env.example");

        let (opts, _) = parse_options_with(
            "test",
            &strs(&["--relay", "https://flag.example"]),
            &[],
            &env,
        )
        .unwrap();
        assert_eq!(opts.relay, "https://flag.example");
    }

    #[test]
    fn trailing_slash_is_trimmed_from_relay() {
        let env = env_of(&[]);
        let (opts, _) = parse_options_with(
            "test",
            &strs(&["--relay", "https://example.test/"]),
            &[],
            &env,
        )
        .unwrap();
        assert_eq!(opts.relay, "https://example.test");
    }

    #[test]
    fn invalid_relay_is_a_usage_error() {
        let env = env_of(&[]);
        for bad in ["not-a-url", "ftp://example.test", ""] {
            assert!(
                parse_options_with("test", &strs(&["--relay", bad]), &[], &env).is_err(),
                "relay {bad:?} was accepted"
            );
        }
    }

    #[test]
    fn empty_relay_flag_has_its_own_message() {
        let env = env_of(&[]);
        let err = parse_options_with("test", &strs(&["--relay", ""]), &[], &env).unwrap_err();
        assert_eq!(
            err,
            FlagError::Message("--relay was given but empty".to_string())
        );
    }

    #[test]
    fn bad_relay_message_names_the_value() {
        let env = env_of(&[]);
        let err = parse_options_with("test", &strs(&["--relay", "ftp://example.test"]), &[], &env)
            .unwrap_err();
        assert_eq!(
            err,
            FlagError::Message(
                "relay must be an http or https URL, got \"ftp://example.test\"".to_string()
            )
        );
    }

    #[test]
    fn malformed_config_warns_but_does_not_fail() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config_file(&dir, "broken.json", "{not json");
        let env = env_of(&[("HANDOFF_RELAY", ""), ("HANDOFF_CONFIG", &cfg)]);
        let (opts, _) = parse_options_with("test", &[], &[], &env).unwrap();
        assert_eq!(opts.relay, DEFAULT_RELAY_URL);
    }

    #[test]
    fn missing_config_is_silent() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent.json").display().to_string();
        let env = env_of(&[("HANDOFF_RELAY", ""), ("HANDOFF_CONFIG", &absent)]);
        assert!(parse_options_with("test", &[], &[], &env).is_ok());
    }

    #[test]
    fn config_supplies_dirs_and_keep_awake() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config_file(
            &dir,
            "config.json",
            r#"{"log_dir":"C:\\logs","audit_dir":"C:\\audit","keep_awake":false}"#,
        );
        let env = env_of(&[("HANDOFF_CONFIG", &cfg)]);
        let (opts, _) = parse_options_with("test", &[], &[], &env).unwrap();
        assert_eq!(opts.log_dir, "C:\\logs");
        assert_eq!(opts.audit_dir, "C:\\audit");
        assert!(!opts.keep_awake);

        let env = env_of(&[("HANDOFF_CONFIG", &cfg), ("HANDOFF_LOG_DIR", "D:\\env")]);
        let (opts, _) = parse_options_with("test", &[], &[], &env).unwrap();
        assert_eq!(opts.log_dir, "D:\\env");
    }

    #[test]
    fn keep_awake_defaults_to_true() {
        let env = env_of(&[]);
        let (opts, _) = parse_options_with("test", &[], &[], &env).unwrap();
        assert!(opts.keep_awake);
    }

    #[test]
    fn flags_are_accepted_after_positional_arguments() {
        let extra = [Def::boolean("list", ""), Def::list("arg", "")];
        let env = env_of(&[]);
        let (opts, parsed) = parse_options_with(
            "exec",
            &strs(&[
                "n1_token",
                "app.list",
                "--arg",
                "limit=3",
                "--list",
                "--relay",
                "https://flag.example",
            ]),
            &extra,
            &env,
        )
        .unwrap();
        assert!(parsed.boolean("list"));
        assert_eq!(parsed.list("arg"), vec!["limit=3"]);
        assert_eq!(opts.relay, "https://flag.example");
        assert_eq!(parsed.args, vec!["n1_token", "app.list"]);
    }

    #[test]
    fn double_dash_stops_flag_parsing() {
        let env = env_of(&[]);
        let (_, parsed) =
            parse_options_with("exec", &strs(&["tok", "--", "--not-a-flag"]), &[], &env).unwrap();
        assert_eq!(parsed.args.len(), 2);
        assert_eq!(parsed.args[1], "--not-a-flag");
    }

    #[test]
    fn unknown_and_missing_value_flags_report_go_messages() {
        let env = env_of(&[]);
        let err = parse_options_with("t", &strs(&["--foo"]), &[], &env).unwrap_err();
        assert_eq!(
            err,
            FlagError::Message("flag provided but not defined: -foo".to_string())
        );
        let err = parse_options_with("t", &strs(&["--relay"]), &[], &env).unwrap_err();
        assert_eq!(
            err,
            FlagError::Message("flag needs an argument: -relay".to_string())
        );
        let err = parse_options_with("t", &strs(&["--json=x"]), &[], &env).unwrap_err();
        assert_eq!(
            err,
            FlagError::Message("invalid boolean value \"x\" for -json: parse error".to_string())
        );
    }

    #[test]
    fn help_flags_report_help() {
        let env = env_of(&[]);
        for flag in ["-h", "--help", "-help"] {
            assert_eq!(
                parse_options_with("t", &strs(&[flag]), &[], &env).unwrap_err(),
                FlagError::Help
            );
        }
    }

    #[test]
    fn a_flag_value_may_start_with_a_dash() {
        let extra = [Def::string("args-json", "", "")];
        let env = env_of(&[]);
        let (_, parsed) =
            parse_options_with("t", &strs(&["--args-json", "-1", "x"]), &extra, &env).unwrap();
        assert_eq!(parsed.string("args-json"), "-1");
        assert_eq!(parsed.args, vec!["x"]);
    }

    #[test]
    fn lone_dash_is_positional() {
        let env = env_of(&[]);
        let (_, parsed) = parse_options_with("t", &strs(&["-"]), &[], &env).unwrap();
        assert_eq!(parsed.args, vec!["-"]);
    }

    #[test]
    fn single_and_double_dash_are_equivalent_and_equals_works() {
        let env = env_of(&[]);
        let (opts, _) = parse_options_with(
            "t",
            &strs(&["-json", "--quiet=true", "-relay=https://a.example"]),
            &[],
            &env,
        )
        .unwrap();
        assert!(opts.json);
        assert_eq!(opts.verbosity, Verbosity::Quiet);
        assert_eq!(opts.relay, "https://a.example");
    }

    #[test]
    fn usage_text_matches_the_go_flag_package_layout() {
        let extra = [
            Def::string("consent", "ask or deny", "ask"),
            Def::duration("timeout", "how long to wait", "1m0s"),
            Def::boolean("check", "report only").alias_of("check"),
            Def::boolean("c", "report only").alias_of("check"),
        ];
        let set = FlagSet::new("demo", &extra);
        let text = set.usage_text();
        assert!(text.starts_with("Usage of demo:\n"));
        assert!(text.contains("  -audit-dir string\n    \tdirectory for the audit log\n"));
        assert!(text.contains("  -c\treport only\n"));
        assert!(text.contains("  -consent string\n    \task or deny (default \"ask\")\n"));
        assert!(text.contains("  -json\n    \tprint machine-readable output\n"));
        assert!(text.contains("  -timeout duration\n    \thow long to wait (default 1m0s)\n"));
        let names: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("  -"))
            .map(|line| line.split(['\t', ' ']).nth(2).unwrap_or(""))
            .collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted);
    }

    #[test]
    fn durations_parse_from_flags() {
        let extra = [Def::duration("timeout", "", "1m0s")];
        let env = env_of(&[]);
        let (_, parsed) =
            parse_options_with("t", &strs(&["--timeout", "90s"]), &extra, &env).unwrap();
        assert_eq!(parsed.duration("timeout"), Duration::from_secs(90));
        let (_, parsed) = parse_options_with("t", &[], &extra, &env).unwrap();
        assert_eq!(parsed.duration("timeout"), Duration::from_secs(60));
        let err = parse_options_with("t", &strs(&["--timeout", "soon"]), &extra, &env).unwrap_err();
        assert_eq!(
            err,
            FlagError::Message("invalid value \"soon\" for flag -timeout: parse error".to_string())
        );
    }

    #[test]
    fn boolean_flag_honors_true_default() {
        let extra = [Def {
            name: "enabled",
            key: "enabled",
            kind: Kind::Bool,
            usage: "enabled by default",
            default: "true",
        }];
        let set = FlagSet::new("t", &extra);
        let parsed = set.parse(&[]).unwrap();
        assert!(parsed.boolean("enabled"));
    }
}
