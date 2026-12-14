use num_traits::ToPrimitive;
use std::path::PathBuf;
use std::process::Stdio;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio_util::sync::CancellationToken;

use crate::dispatch::{CapResult, Failure, Handler, Progress, handler};
use crate::util;

pub const STDOUT_CAP: usize = 4 << 20;
pub const STDERR_CAP: usize = 512 << 10;
pub const MAX_PROCESSES: usize = 4;
const LINE_CAP: usize = 16 << 10;
const MESSAGE_CAP: usize = 4 << 10;
const BOOTSTRAP: &str = concat!(
    "try { [Console]::OutputEncoding = New-Object Text.UTF8Encoding $false } catch {}; ",
    "$OutputEncoding = New-Object Text.UTF8Encoding $false; ",
    "Set-Variable -Name __HandoffNativeExitFile -Option Constant ",
    "-Value $env:HANDOFF_NATIVE_EXIT_FILE; ",
    "Remove-Item Env:HANDOFF_NATIVE_EXIT_FILE -ErrorAction SilentlyContinue; ",
    ". ([scriptblock]::Create((New-Object IO.StreamReader(",
    "[Console]::OpenStandardInput(),(New-Object Text.UTF8Encoding $false))).ReadToEnd())); ",
    "if (-not $?) { exit 1 }; ",
    "$__HandoffNativeExit = Microsoft.PowerShell.Utility\\Get-Variable ",
    "-Name LASTEXITCODE -Scope Global -ValueOnly -ErrorAction Ignore; ",
    "if ($null -ne $__HandoffNativeExit -and $__HandoffNativeExitFile) { try { ",
    "[IO.File]::WriteAllText($__HandoffNativeExitFile, [string]$__HandoffNativeExit) ",
    "} catch {} }; ",
    "exit 0"
);
const NATIVE_EXIT_VAR: &str = "HANDOFF_NATIVE_EXIT_FILE";
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static PROCESSES: Semaphore = Semaphore::const_new(MAX_PROCESSES);

#[derive(Debug, Clone, Default)]
pub struct PwshResult {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: i64,
    pub native_exit_code: Option<i64>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

struct NativeExitFile {
    path: PathBuf,
}

impl NativeExitFile {
    fn new() -> NativeExitFile {
        let name = format!("handoff-{}.exit", util::unique_id("ps"));
        NativeExitFile {
            path: std::env::temp_dir().join(name),
        }
    }

    async fn read(&self) -> Option<i64> {
        let path = self.path.clone();
        let text = tokio::task::spawn_blocking(move || std::fs::read_to_string(path))
            .await
            .ok()?
            .ok()?;
        text.trim().parse().ok()
    }
}

impl Drop for NativeExitFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Echo {
    Stderr,
    Both,
}

pub async fn process_slot(cancel: &CancellationToken) -> Result<SemaphorePermit<'static>, Failure> {
    tokio::select! {
        permit = PROCESSES.acquire() => {
            permit.map_err(|_closed| {
                Failure::new("could not start a process: the process limit is closed")
            })
        }
        () = cancel.cancelled() => {
            Err(Failure::new("cancelled while waiting for a free process slot"))
        }
    }
}

pub async fn run_pwsh_full(
    cancel: &CancellationToken,
    script: &str,
) -> Result<PwshResult, Box<(PwshResult, Failure)>> {
    run_pwsh_echo(cancel, script, None, Echo::Both).await
}

fn windows_powershell() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"))
}

pub async fn run_pwsh_echo(
    cancel: &CancellationToken,
    script: &str,
    progress: Option<Progress>,
    echo: Echo,
) -> Result<PwshResult, Box<(PwshResult, Failure)>> {
    let spawn_failed = |err: std::io::Error| {
        failure_for(
            PwshResult {
                exit_code: -1,
                ..PwshResult::default()
            },
            &err.to_string(),
        )
    };
    let _slot = process_slot(cancel).await.map_err(|failure| {
        Box::new((
            PwshResult {
                exit_code: -1,
                ..PwshResult::default()
            },
            failure,
        ))
    })?;
    let native_exit = NativeExitFile::new();
    let mut command = Command::new(windows_powershell());
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            BOOTSTRAP,
        ])
        .env(NATIVE_EXIT_VAR, &native_exit.path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    let mut child = command.spawn().map_err(spawn_failed)?;
    #[cfg(windows)]
    let tree = super::pwsh_job::ProcessTree::contain(&child);
    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(spawn_failed(std::io::Error::other("pipes not captured")));
    };
    let feed = async move {
        let wrote = stdin.write_all(script.as_bytes()).await;
        drop(stdin);
        wrote
    };
    let out_echo = progress.clone().filter(|_| echo == Echo::Both);
    let run = async {
        tokio::join!(
            feed,
            collect_lines(stdout, out_echo, STDOUT_CAP),
            collect_lines(stderr, progress, STDERR_CAP),
            child.wait()
        )
    };
    let (stdin_write, out, err, status) = tokio::select! {
        result = run => result,
        () = cancel.cancelled() => {
            return Err(failure_for(
                PwshResult { exit_code: -1, ..PwshResult::default() },
                "cancelled",
            ));
        }
    };
    #[cfg(windows)]
    if let Some(tree) = tree {
        tree.release();
    }
    let status = status.map_err(spawn_failed)?;
    let (stdout, stdout_truncated) = out.map_err(spawn_failed)?;
    let (stderr, stderr_truncated) = err.map_err(spawn_failed)?;
    let result = PwshResult {
        stdout,
        stderr,
        exit_code: status.code().map_or(-1, i64::from),
        native_exit_code: native_exit.read().await,
        stdout_truncated,
        stderr_truncated,
    };
    if let Err(err) = stdin_write
        && result.stderr.is_empty()
    {
        let message = format!("could not send the script to powershell: {err}");
        return Err(failure_for(result, &message));
    }
    if status.success() {
        return Ok(result);
    }
    Err(failure_for(result, ""))
}

async fn collect_lines<Reader: AsyncRead + Unpin>(
    pipe: Reader,
    progress: Option<Progress>,
    cap: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut reader = BufReader::new(pipe);
    let mut all = Vec::new();
    let mut line = Vec::new();
    let mut truncated = false;
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            if let (Some(progress), false) = (&progress, line.is_empty()) {
                progress(String::from_utf8_lossy(&line).into_owned());
            }
            return Ok((all, truncated));
        }
        let (used, eol) = match buf.iter().position(|byte| *byte == b'\n') {
            Some(index) => (index + 1, true),
            None => (buf.len(), false),
        };
        let chunk = &buf[..used];
        let kept = if truncated {
            0
        } else {
            let room = cap - all.len();
            if chunk.len() > room {
                truncated = true;
                room
            } else {
                chunk.len()
            }
        };
        all.extend_from_slice(&chunk[..kept]);
        let line_room = LINE_CAP.saturating_sub(line.len()).min(kept);
        line.extend_from_slice(&chunk[..line_room]);
        reader.consume(used);
        if eol || line.len() >= LINE_CAP || (truncated && !line.is_empty()) {
            if let (Some(progress), false) = (&progress, line.is_empty()) {
                progress(String::from_utf8_lossy(&line).into_owned());
            }
            line.clear();
        }
    }
}

fn capped(message: &str) -> String {
    match message.char_indices().nth(MESSAGE_CAP) {
        Some((end, _)) => format!("{}...", &message[..end]),
        None => message.to_string(),
    }
}

fn failure_for(result: PwshResult, fallback: &str) -> Box<(PwshResult, Failure)> {
    let stderr_text = String::from_utf8_lossy(&result.stderr).into_owned();
    let message = stderr_text.trim();
    let message = capped(if message.is_empty() {
        fallback
    } else {
        message
    });
    let message = if message.is_empty() {
        format!("powershell exited {}", result.exit_code)
    } else {
        format!("powershell exited {}: {message}", result.exit_code)
    };
    let failure = Failure {
        message,
        exit_code: Some(result.exit_code),
        stdout: String::from_utf8_lossy(&result.stdout).into_owned(),
        stderr: stderr_text,
    };
    Box::new((result, failure))
}

fn error_without_output(result: &PwshResult) -> Option<Failure> {
    if !result.stdout.trim_ascii().is_empty() || result.stderr.trim_ascii().is_empty() {
        return None;
    }
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    Some(Failure {
        message: format!(
            "powershell printed an error and no output: {}",
            capped(stderr.trim())
        ),
        exit_code: Some(result.exit_code),
        stdout: String::new(),
        stderr,
    })
}

#[must_use]
pub fn truncation_note(result: &PwshResult) -> Option<String> {
    let out = format!("output was cut off at {} MiB", STDOUT_CAP >> 20);
    let err = format!("error output was cut off at {} KiB", STDERR_CAP >> 10);
    match (result.stdout_truncated, result.stderr_truncated) {
        (false, false) => None,
        (true, false) => Some(out),
        (false, true) => Some(err),
        (true, true) => Some(format!("{out}, and {err}")),
    }
}

pub async fn run_pwsh(cancel: &CancellationToken, script: &str) -> Result<Vec<u8>, Failure> {
    let result = run_pwsh_full(cancel, script)
        .await
        .map_err(|failed| failed.1)?;
    if let Some(failure) = error_without_output(&result) {
        return Err(failure);
    }
    if result.stdout_truncated {
        return Err(Failure {
            message: format!(
                "powershell printed more than {} MiB, so its output was cut off",
                STDOUT_CAP >> 20
            ),
            exit_code: Some(result.exit_code),
            ..Failure::default()
        });
    }
    Ok(result.stdout)
}

pub async fn run_pwsh_json(cancel: &CancellationToken, script: &str) -> Result<Value, Failure> {
    let out = run_pwsh(cancel, script).await?;
    parse_pwsh_json(&out)
}

pub fn parse_pwsh_json(out: &[u8]) -> Result<Value, Failure> {
    let text = String::from_utf8_lossy(out);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(value) => Ok(normalize_numbers(value)),
        Err(err) => {
            if let Some(index) = trimmed.find(['[', '{'])
                && index > 0
                && let Ok(value) = serde_json::from_str::<Value>(&trimmed[index..])
            {
                return Ok(normalize_numbers(value));
            }
            Err(Failure::new(format!(
                "decode powershell json: {} (got {} bytes)",
                err,
                trimmed.len()
            )))
        }
    }
}

pub fn normalize_numbers(value: Value) -> Value {
    match value {
        Value::Number(number) => {
            if let Some(float_value) = number.as_f64()
                && number.is_f64()
                && float_value.fract() == 0.0
                && float_value.abs() < 9.0e15
                && let Some(whole) = float_value.to_i64()
            {
                return Value::from(whole);
            }
            Value::Number(number)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(normalize_numbers).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| (key, normalize_numbers(item)))
                .collect(),
        ),
        other => other,
    }
}

#[must_use]
pub fn is_ps_single_quote(character: char) -> bool {
    matches!(
        character,
        '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}'
    )
}

#[must_use]
pub fn ps_single_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    for character in raw.chars() {
        out.push(character);
        if is_ps_single_quote(character) {
            out.push(character);
        }
    }
    out.push('\'');
    out
}

#[must_use]
pub fn json_script_handler(script: &'static str) -> Handler {
    handler(move |ctx, _args| async move {
        let result: CapResult = run_pwsh_json(&ctx.cancel, script)
            .await
            .map_err(crate::dispatch::HandlerError::from);
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SLOT_AND_STARTUP: std::time::Duration = std::time::Duration::from_secs(120);

    #[test]
    fn windows_powershell_comes_from_the_system_folder() {
        if !cfg!(windows) {
            return;
        }
        let shell = windows_powershell();
        let root = std::env::var_os("SystemRoot").unwrap();
        assert!(
            shell.is_file() && shell.starts_with(root),
            "{}",
            shell.display()
        );
    }

    #[test]
    fn single_quotes_are_doubled() {
        assert_eq!(ps_single_quote("it's"), "'it''s'");
        assert_eq!(ps_single_quote(""), "''");
        assert_eq!(ps_single_quote("a\u{2018}b"), "'a\u{2018}\u{2018}b'");
        assert_eq!(ps_single_quote("a\u{2019}b"), "'a\u{2019}\u{2019}b'");
        assert_eq!(ps_single_quote("a\u{201A}b"), "'a\u{201A}\u{201A}b'");
        assert_eq!(ps_single_quote("a\u{201B}b"), "'a\u{201B}\u{201B}b'");
        assert_eq!(ps_single_quote("\u{201C}x\u{201D}"), "'\u{201C}x\u{201D}'");
    }

    fn char_codes(raw: &str) -> String {
        raw.chars()
            .map(|character| u32::from(character).to_string())
            .collect::<Vec<_>>()
            .join(",")
    }

    #[tokio::test]
    async fn curly_quotes_cannot_break_out_of_a_quoted_argument() {
        if !cfg!(windows) {
            return;
        }
        let cancel = CancellationToken::new();
        for quote in ['\'', '\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'] {
            let hostile = format!("x{quote}; Write-Output pwned; {quote}y");
            let script = format!(
                "$v = {}\n($v.ToCharArray() | ForEach-Object {{ [int]$_ }}) -join ','",
                ps_single_quote(&hostile)
            );
            let out = run_pwsh(&cancel, &script).await.unwrap();
            let out = String::from_utf8_lossy(&out);
            assert_eq!(
                out.trim(),
                char_codes(&hostile),
                "quote U+{:04X}",
                u32::from(quote)
            );
            assert!(!out.contains("pwned"), "quote U+{:04X}", u32::from(quote));
        }
    }

    #[tokio::test]
    async fn long_multiline_scripts_go_through_stdin() {
        if !cfg!(windows) {
            return;
        }
        let filler = "a".repeat(40 * 1024);
        let script = format!(
            "function Measure-It {{\n  param($s)\n  $s.Length\n}}\n\
             $text = @'\n{filler}\n'@\n$x = 'caf\u{e9}'\nMeasure-It $text\n[int]$x[3]\n"
        );
        assert!(script.len() > 40 * 1024);
        let out = run_pwsh(&CancellationToken::new(), &script).await.unwrap();
        let lines: Vec<String> = String::from_utf8_lossy(&out)
            .lines()
            .map(|line| line.trim().to_string())
            .collect();
        assert_eq!(lines, vec![(40 * 1024).to_string(), "233".to_string()]);
    }

    #[tokio::test]
    async fn exit_code_is_the_scripts_own() {
        if !cfg!(windows) {
            return;
        }
        let cancel = CancellationToken::new();
        let native = run_pwsh_full(&cancel, "Write-Output copied\ncmd.exe /c exit 1")
            .await
            .unwrap();
        assert_eq!(native.exit_code, 0);
        assert_eq!(native.native_exit_code, Some(1));
        assert_eq!(String::from_utf8_lossy(&native.stdout).trim(), "copied");

        let robocopy_style = run_pwsh_full(&cancel, "cmd.exe /c exit 3").await.unwrap();
        assert_eq!(robocopy_style.exit_code, 0);
        assert_eq!(robocopy_style.native_exit_code, Some(3));

        let quiet = run_pwsh_full(
            &cancel,
            "Write-Output a\nGet-Item 'C:\\handoff-missing-zz' -ErrorAction SilentlyContinue",
        )
        .await
        .unwrap();
        assert_eq!(quiet.exit_code, 0);
        assert_eq!(quiet.native_exit_code, None);
        assert_eq!(String::from_utf8_lossy(&quiet.stdout).trim(), "a");
        assert_eq!(String::from_utf8_lossy(&quiet.stderr).trim(), "");

        let reported = run_pwsh_full(&cancel, "Get-Item 'C:\\handoff-missing-zz'")
            .await
            .unwrap();
        assert_eq!(reported.exit_code, 0);
        assert!(String::from_utf8_lossy(&reported.stderr).contains("handoff-missing-zz"));

        let explicit = run_pwsh_full(&cancel, "Write-Output partial\nexit 5")
            .await
            .unwrap_err();
        assert_eq!(explicit.0.exit_code, 5);
        assert_eq!(explicit.1.message, "powershell exited 5");
        assert_eq!(explicit.1.exit_code, Some(5));
        assert_eq!(explicit.1.stdout.trim(), "partial");

        let thrown = run_pwsh_full(&cancel, "throw 'boom'").await.unwrap_err();
        assert_eq!(thrown.0.exit_code, 1);
        assert!(thrown.1.message.contains("boom"), "{}", thrown.1.message);

        let unparsed = run_pwsh_full(&cancel, "if (").await.unwrap_err();
        assert_eq!(unparsed.0.exit_code, 1);
        assert_eq!(unparsed.1.exit_code, Some(1));

        let half_written = run_pwsh_full(&cancel, "Write-Output a; if (")
            .await
            .unwrap_err();
        assert_eq!(half_written.0.exit_code, 1);
        assert_eq!(String::from_utf8_lossy(&half_written.0.stdout).trim(), "");

        let parse_failed = run_pwsh_full(&cancel, "[int]::Parse('x')").await.unwrap();
        assert_eq!(parse_failed.exit_code, 0);
    }

    #[tokio::test]
    async fn strict_mode_scripts_finish_cleanly() {
        if !cfg!(windows) {
            return;
        }
        let cancel = CancellationToken::new();
        let strict = "Set-StrictMode -Version Latest\n$ErrorActionPreference = 'Stop'\n";
        let cases = [
            (strict.to_string(), ""),
            (format!("{strict}'ok'"), "ok"),
            (
                format!("{strict}cmd /c exit 3\nRemove-Variable LASTEXITCODE -Scope Global"),
                "",
            ),
        ];
        for (script, expected_stdout) in cases {
            let result = run_pwsh_full(&cancel, &script).await.unwrap();
            assert_eq!(result.exit_code, 0, "{script}");
            assert_eq!(
                String::from_utf8_lossy(&result.stdout).trim(),
                expected_stdout,
                "{script}"
            );
            assert_eq!(String::from_utf8_lossy(&result.stderr), "", "{script}");
            assert_eq!(result.native_exit_code, None, "{script}");
        }

        let silent = run_pwsh(&cancel, "Set-StrictMode -Version Latest")
            .await
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&silent), "");

        let native = run_pwsh_full(&cancel, "Set-StrictMode -Version Latest\ncmd /c exit 3")
            .await
            .unwrap();
        assert_eq!(native.exit_code, 0);
        assert_eq!(native.native_exit_code, Some(3));

        let assigned = run_pwsh_full(&cancel, &format!("{strict}$LASTEXITCODE = 6"))
            .await
            .unwrap();
        assert_eq!(assigned.exit_code, 0);
        assert_eq!(assigned.native_exit_code, Some(6));
    }

    #[tokio::test]
    async fn exit_code_read_ignores_user_get_variable() {
        if !cfg!(windows) {
            return;
        }
        let script = "function Get-Variable { 'hijacked' }\ncmd /c exit 4";
        let result = run_pwsh_full(&CancellationToken::new(), script)
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.native_exit_code, Some(4));
    }

    #[tokio::test]
    async fn scripts_can_use_common_variable_names() {
        if !cfg!(windows) {
            return;
        }
        let script = concat!(
            "$ErrorActionPreference = 'Stop'\n",
            "$HandoffNativeExitFile = 'x'\n",
            "$HandoffNativeExit = 'y'\n",
            "$HandoffNativeExitFile + $HandoffNativeExit",
        );
        let result = run_pwsh_full(&CancellationToken::new(), script)
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "xy");
        assert_eq!(String::from_utf8_lossy(&result.stderr), "");
    }

    #[tokio::test]
    async fn child_processes_do_not_see_the_exit_file_path() {
        if !cfg!(windows) {
            return;
        }
        let script = concat!(
            "cmd.exe /c \"echo [%HANDOFF_NATIVE_EXIT_FILE%]\"\n",
            "Write-Output \"[$env:HANDOFF_NATIVE_EXIT_FILE]\"\n",
            "cmd.exe /c exit 4",
        );
        let result = run_pwsh_full(&CancellationToken::new(), script)
            .await
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
        assert_eq!(lines, ["[%HANDOFF_NATIVE_EXIT_FILE%]", "[]"]);
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.native_exit_code, Some(4));
    }

    #[tokio::test]
    async fn built_in_scripts_that_only_print_an_error_fail() {
        if !cfg!(windows) {
            return;
        }
        let err = run_pwsh(
            &CancellationToken::new(),
            "Get-Item 'C:\\handoff-missing-zz'",
        )
        .await
        .unwrap_err();
        assert!(
            err.message
                .starts_with("powershell printed an error and no output: "),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("handoff-missing-zz"),
            "{}",
            err.message
        );
        assert_eq!(err.exit_code, Some(0));
    }

    #[tokio::test]
    async fn non_ascii_output_comes_back_intact() {
        if !cfg!(windows) {
            return;
        }
        let german = "Gr\u{fc}\u{df}e";
        let russian = "\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}, \u{43c}\u{438}\u{440}";
        let script = format!(
            "Write-Output '{german}'\nWrite-Output '{russian}'\n\
             [Console]::Error.WriteLine('{russian} {german}')"
        );
        let result = run_pwsh_full(&CancellationToken::new(), &script)
            .await
            .unwrap();
        let stdout = String::from_utf8(result.stdout).unwrap();
        let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
        assert_eq!(lines, [german, russian]);
        assert_eq!(
            String::from_utf8(result.stderr).unwrap().trim(),
            format!("{russian} {german}")
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn cancelling_stops_the_processes_the_script_started() {
        use super::super::pwsh_job::testing::{exits_within, watch};
        let script = concat!(
            "$info = New-Object System.Diagnostics.ProcessStartInfo ",
            "'ping.exe', '-n 120 127.0.0.1'\n",
            "$info.UseShellExecute = $false\n",
            "$info.CreateNoWindow = $true\n",
            "$info.RedirectStandardOutput = $true\n",
            "$child = [System.Diagnostics.Process]::Start($info)\n",
            "Write-Output \"child=$($child.Id)\"\n",
            "Start-Sleep 120\n",
        );
        let (found, mut children) = tokio::sync::mpsc::channel(64);
        let progress: Progress = std::sync::Arc::new(move |line: String| {
            if let Some(pid) = line
                .trim()
                .strip_prefix("child=")
                .and_then(|pid| pid.parse::<u32>().ok())
            {
                let _ = found.try_send(pid);
            }
        });
        let cancel = CancellationToken::new();
        let running = {
            let cancel = cancel.clone();
            tokio::spawn(
                async move { run_pwsh_echo(&cancel, script, Some(progress), Echo::Both).await },
            )
        };
        let pid = tokio::time::timeout(SLOT_AND_STARTUP, children.recv())
            .await
            .expect("the script started its child within 2 minutes")
            .expect("the script reported its child");
        let child = watch(pid);
        cancel.cancel();
        let failed = running.await.unwrap().unwrap_err();
        assert_eq!(failed.1.message, "powershell exited -1: cancelled");
        assert!(exits_within(child, std::time::Duration::from_secs(30)).await);
    }

    #[tokio::test]
    async fn huge_output_is_cut_off_and_flagged() {
        if !cfg!(windows) {
            return;
        }
        let cancel = CancellationToken::new();
        let script = "$chunk = 'x' * 1MB\n1..5 | ForEach-Object { [Console]::Out.Write($chunk) }";
        let result = run_pwsh_full(&cancel, script).await.unwrap();
        assert_eq!(result.stdout.len(), STDOUT_CAP);
        assert!(result.stdout_truncated);
        assert!(!result.stderr_truncated);
        assert_eq!(
            truncation_note(&result).unwrap(),
            "output was cut off at 4 MiB"
        );
        let err = run_pwsh(&cancel, script).await.unwrap_err();
        assert_eq!(
            err.message,
            "powershell printed more than 4 MiB, so its output was cut off"
        );

        let small = run_pwsh_full(&cancel, "'hi'").await.unwrap();
        assert!(!small.stdout_truncated);
        assert!(truncation_note(&small).is_none());
    }

    #[tokio::test]
    async fn no_more_than_four_powershells_run_at_once() {
        if !cfg!(windows) {
            return;
        }
        let never = CancellationToken::new();
        let mut held = Vec::new();
        for _ in 0..MAX_PROCESSES {
            held.push(process_slot(&never).await.unwrap());
        }
        let waiting =
            tokio::spawn(async { run_pwsh(&CancellationToken::new(), "Write-Output ran").await });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!waiting.is_finished());

        let gave_up = CancellationToken::new();
        let cancel_handle = gave_up.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            cancel_handle.cancel();
        });
        let err = run_pwsh(&gave_up, "Write-Output never").await.unwrap_err();
        assert_eq!(
            err.message,
            "cancelled while waiting for a free process slot"
        );

        drop(held);
        let out = waiting.await.unwrap().unwrap();
        assert_eq!(String::from_utf8_lossy(&out).trim(), "ran");
    }

    #[test]
    fn empty_output_is_an_empty_list() {
        assert_eq!(parse_pwsh_json(b"  \r\n").unwrap(), json!([]));
    }

    #[test]
    fn json_is_parsed() {
        assert_eq!(
            parse_pwsh_json(br#"{"a":[1,2,{"b":null}]}"#).unwrap(),
            json!({"a": [1, 2, {"b": null}]})
        );
    }

    fn recorder() -> (Progress, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&seen);
        let progress: Progress = std::sync::Arc::new(move |text| sink.lock().unwrap().push(text));
        (progress, seen)
    }

    fn trimmed(seen: &std::sync::Mutex<Vec<String>>) -> Vec<String> {
        let mut lines: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|line| line.trim().to_string())
            .collect();
        lines.sort();
        lines
    }

    #[tokio::test]
    async fn echo_reports_each_line_and_keeps_the_full_output() {
        let script = "'one'; [Console]::Error.WriteLine('two'); 'three'";
        let (progress, seen) = recorder();
        let result = run_pwsh_echo(
            &CancellationToken::new(),
            script,
            Some(progress),
            Echo::Stderr,
        )
        .await
        .unwrap();
        assert_eq!(trimmed(&seen), vec!["two"]);
        assert_eq!(
            String::from_utf8_lossy(&result.stdout).trim(),
            "one\r\nthree"
        );

        let (progress, seen) = recorder();
        run_pwsh_echo(
            &CancellationToken::new(),
            script,
            Some(progress),
            Echo::Both,
        )
        .await
        .unwrap();
        assert_eq!(trimmed(&seen), vec!["one", "three", "two"]);
    }

    #[test]
    fn leading_warnings_are_skipped() {
        let out = b"WARNING: something noisy\r\n{\"ok\":true}\r\n";
        assert_eq!(parse_pwsh_json(out).unwrap(), json!({"ok": true}));
    }

    #[test]
    fn garbage_is_an_error_with_a_byte_count() {
        let err = parse_pwsh_json(b"not json at all").unwrap_err();
        assert!(
            err.message.contains("decode powershell json"),
            "{}",
            err.message
        );
        assert!(err.message.contains("15 bytes"), "{}", err.message);
    }

    #[test]
    fn invalid_utf8_does_not_break_decoding() {
        let mut out = br#"{"name":"caf"#.to_vec();
        out.push(0x82);
        out.extend_from_slice(br#""}"#);
        let value = parse_pwsh_json(&out).unwrap();
        assert!(value["name"].as_str().unwrap().starts_with("caf"));
    }

    #[test]
    fn whole_floats_are_written_as_integers() {
        let value = parse_pwsh_json(br#"{"SizeGB":238.0,"Ratio":0.5,"n":3}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"{"Ratio":0.5,"SizeGB":238,"n":3}"#
        );
    }

    #[tokio::test]
    async fn missing_or_failing_shell_reports_a_failure() {
        if cfg!(windows) {
            let cancel = CancellationToken::new();
            let err = run_pwsh(&cancel, "exit 3").await.unwrap_err();
            assert_eq!(err.exit_code, Some(3));
            assert!(
                err.message.starts_with("powershell exited 3"),
                "{}",
                err.message
            );
            let ok = run_pwsh(&cancel, "Write-Output 'hi'").await.unwrap();
            assert_eq!(String::from_utf8_lossy(&ok).trim(), "hi");
        }
    }

    #[tokio::test]
    async fn cancellation_stops_the_script() {
        if !cfg!(windows) {
            return;
        }
        let (said, mut lines) = tokio::sync::mpsc::channel(64);
        let progress: Progress = std::sync::Arc::new(move |line: String| {
            let _ = said.try_send(line.trim().to_string());
        });
        let cancel = CancellationToken::new();
        let running = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                run_pwsh_echo(
                    &cancel,
                    "Write-Output started\nStart-Sleep 120",
                    Some(progress),
                    Echo::Both,
                )
                .await
            })
        };
        let first = tokio::time::timeout(SLOT_AND_STARTUP, lines.recv())
            .await
            .expect("the script started within 2 minutes");
        assert_eq!(first.as_deref(), Some("started"));
        cancel.cancel();
        let failed = tokio::time::timeout(std::time::Duration::from_secs(30), running)
            .await
            .expect("cancelling stops the script within 30 s")
            .unwrap()
            .unwrap_err();
        assert_eq!(failed.1.message, "powershell exited -1: cancelled");
    }
}
