use std::fmt::Write as _;
use std::process::Stdio;

use serde_json::{Value, json};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::dispatch::{Args, CapResult, Ctx, HandlerError, Router, Spec, handler};
use crate::picotool;

use super::consent::require_risk_consent;
use super::fs_guard::{guard_read_path, guard_write_path};
use super::fs_path::local_path;

const FAMILIES: [&str; 6] = [
    "rp2040",
    "rp2350-arm-s",
    "rp2350-arm-ns",
    "rp2350-riscv",
    "absolute",
    "data",
];

const CPUS: [&str; 2] = ["arm", "riscv"];

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn register(router: &mut Router) {
    let specs: Vec<Spec> = serde_json::from_str(include_str!("specs/pico.json"))
        .expect("embedded capability specs are valid JSON");
    for spec in specs {
        let handler_fn = match spec.kind.as_str() {
            "pico.list" => handler(pico_list),
            "pico.info" => handler(pico_info),
            "pico.bootsel" => handler(pico_bootsel),
            "pico.flash" => handler(pico_flash),
            "pico.verify" => handler(pico_verify),
            "pico.save" => handler(pico_save),
            "pico.reset" => handler(pico_reset),
            other => panic!("no handler for {other}"),
        };
        router.register_spec(spec, handler_fn);
    }
}

struct Run {
    stdout: String,
    stderr: String,
    error: Option<String>,
}

impl Run {
    fn failed(error: String) -> Run {
        Run {
            stdout: String::new(),
            stderr: String::new(),
            error: Some(error),
        }
    }
}

fn exit_text(status: std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit status {}", code.cast_unsigned()),
        None => "signal: killed".to_string(),
    }
}

async fn run_picotool(cancel: &CancellationToken, args: &[String]) -> Run {
    let pt = match picotool::path() {
        Ok(path) => path,
        Err(err) => return Run::failed(err),
    };
    let _slot = match crate::capabilities::pwsh::process_slot(cancel).await {
        Ok(slot) => slot,
        Err(failure) => return Run::failed(failure.message),
    };
    let mut command = Command::new(&pt);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return Run::failed(err.to_string()),
    };
    let output = tokio::select! {
        out = child.wait_with_output() => out,
        () = cancel.cancelled() => return Run::failed("signal: killed".to_string()),
    };
    match output {
        Ok(out) => Run {
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            error: if out.status.success() {
                None
            } else {
                Some(exit_text(out.status))
            },
        },
        Err(err) => Run::failed(err.to_string()),
    }
}

fn pico_string_arg(args: &Args, key: &str) -> String {
    match args.get(key) {
        Some(Value::String(text)) => text.trim().to_string(),
        _ => String::new(),
    }
}

fn validate_serial(kind: &str, serial: &str) -> Result<(), HandlerError> {
    if serial.is_empty() {
        return Ok(());
    }
    if serial.len() > 64 || !serial.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(HandlerError::plain(format!(
            "{kind}: invalid serial {}",
            go_quote(serial)
        )));
    }
    Ok(())
}

fn validate_partition(kind: &str, partition: &str) -> Result<(), HandlerError> {
    if partition.is_empty() {
        return Ok(());
    }
    let valid_head = partition
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric());
    let valid_body = partition
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if partition.len() > 64 || !valid_head || !valid_body {
        return Err(HandlerError::plain(format!(
            "{kind}: invalid partition {}",
            go_quote(partition)
        )));
    }
    Ok(())
}

fn with_serial(
    mut args: Vec<String>,
    serial: &str,
    kind: &str,
) -> Result<Vec<String>, HandlerError> {
    validate_serial(kind, serial)?;
    if !serial.is_empty() {
        args.push("--id".to_string());
        args.push(serial.to_string());
    }
    Ok(args)
}

fn strings(parts: &[&str]) -> Vec<String> {
    parts.iter().map(std::string::ToString::to_string).collect()
}

fn pico_info_args(args: &Args) -> Result<Vec<String>, HandlerError> {
    with_serial(
        strings(&["info", "-a", "-m", "-d", "-l"]),
        &pico_string_arg(args, "serial"),
        "pico.info",
    )
}

fn reboot_options(
    mut cmd: Vec<String>,
    args: &Args,
    kind: &str,
) -> Result<Vec<String>, HandlerError> {
    let cpu = pico_string_arg(args, "cpu");
    if !cpu.is_empty() {
        if !CPUS.contains(&cpu.as_str()) {
            return Err(HandlerError::plain(format!(
                "{kind}: cpu must be 'arm' or 'riscv'"
            )));
        }
        cmd.push("-c".to_string());
        cmd.push(cpu);
    }
    let part = pico_string_arg(args, "partition");
    if !part.is_empty() {
        validate_partition(kind, &part)?;
        cmd.push("-g".to_string());
        cmd.push(part);
    }
    with_serial(cmd, &pico_string_arg(args, "serial"), kind)
}

fn pico_bootsel_args(args: &Args) -> Result<Vec<String>, HandlerError> {
    reboot_options(strings(&["reboot", "-f", "-u"]), args, "pico.bootsel")
}

fn pico_reset_args(args: &Args) -> Result<Vec<String>, HandlerError> {
    reboot_options(strings(&["reboot"]), args, "pico.reset")
}

fn family_option(cmd: &mut Vec<String>, args: &Args, kind: &str) -> Result<(), HandlerError> {
    let family = pico_string_arg(args, "family");
    if !family.is_empty() {
        if !FAMILIES.contains(&family.as_str()) {
            return Err(HandlerError::plain(format!(
                "{kind}: unknown family {}",
                go_quote(&family)
            )));
        }
        cmd.push("--family".to_string());
        cmd.push(family);
    }
    Ok(())
}

fn go_quote(raw: &str) -> String {
    let mut out = String::from("\"");
    for character in raw.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character if u32::from(character) < 0x20 || u32::from(character) == 0x7f => {
                let _ = write!(out, "\\x{:02x}", u32::from(character));
            }
            character => out.push(character),
        }
    }
    out.push('"');
    out
}

fn pico_flash_args(args: &Args) -> Result<(Vec<String>, String), HandlerError> {
    let raw = pico_string_arg(args, "uf2_path");
    if raw.is_empty() {
        return Err(HandlerError::plain("pico.flash: 'uf2_path' is required"));
    }
    let uf2 = local_path("pico.flash", &raw)?;
    guard_read_path("pico.flash", &uf2)?;
    let mut cmd = strings(&["load", "-fx"]);
    family_option(&mut cmd, args, "pico.flash")?;
    cmd.push(uf2.clone());
    let cmd = with_serial(cmd, &pico_string_arg(args, "serial"), "pico.flash")?;
    Ok((cmd, uf2))
}

fn pico_verify_args(args: &Args) -> Result<(Vec<String>, String), HandlerError> {
    let raw = pico_string_arg(args, "file_path");
    if raw.is_empty() {
        return Err(HandlerError::plain("pico.verify: 'file_path' is required"));
    }
    let path = local_path("pico.verify", &raw)?;
    guard_read_path("pico.verify", &path)?;
    let mut cmd = strings(&["verify", "-f"]);
    family_option(&mut cmd, args, "pico.verify")?;
    cmd.push(path.clone());
    let cmd = with_serial(cmd, &pico_string_arg(args, "serial"), "pico.verify")?;
    Ok((cmd, path))
}

fn pico_save_args(args: &Args) -> Result<(Vec<String>, String), HandlerError> {
    let raw = pico_string_arg(args, "out_path");
    if raw.is_empty() {
        return Err(HandlerError::plain("pico.save: 'out_path' is required"));
    }
    let out = local_path("pico.save", &raw)?;
    guard_write_path("pico.save", &out)?;
    let cmd = with_serial(
        vec!["save".to_string(), "-a".to_string(), out.clone()],
        &pico_string_arg(args, "serial"),
        "pico.save",
    )?;
    Ok((cmd, out))
}

fn failed(run: &Run, reason: &str) -> Value {
    json!({
        "ok": false,
        "reason": reason,
        "stderr": run.stderr.trim(),
        "stdout": run.stdout.trim(),
    })
}

async fn pico_list(ctx: Ctx, _args: Args) -> CapResult {
    let run = run_picotool(&ctx.cancel, &strings(&["info", "-a"])).await;
    if let Some(reason) = run.error.clone() {
        return Ok(failed(&run, &reason));
    }
    Ok(json!({"ok": true, "raw": run.stdout, "format": "picotool-info-text"}))
}

async fn pico_info(ctx: Ctx, args: Args) -> CapResult {
    let cmd = pico_info_args(&args)?;
    let run = run_picotool(&ctx.cancel, &cmd).await;
    if let Some(reason) = run.error {
        return Ok(json!({"ok": false, "reason": reason, "stderr": run.stderr.trim()}));
    }
    Ok(json!({"ok": true, "raw": run.stdout}))
}

async fn pico_bootsel(ctx: Ctx, args: Args) -> CapResult {
    let cmd = pico_bootsel_args(&args)?;
    require_risk_consent(
        &ctx,
        "pico.bootsel",
        "Reboots an attached Pico into BOOTSEL mode. \
         Connected software may lose its current device connection.",
    )
    .await?;
    let run = run_picotool(&ctx.cancel, &cmd).await;
    if let Some(reason) = run.error.clone() {
        return Ok(failed(&run, &reason));
    }
    Ok(json!({"ok": true, "raw": run.stdout}))
}

async fn pico_flash(ctx: Ctx, args: Args) -> CapResult {
    let (cmd, uf2) = pico_flash_args(&args)?;
    require_risk_consent(
        &ctx,
        "pico.flash",
        "Flashes firmware to an attached Pico from a UF2 file. \
         Bad firmware can make the device stop working until it is reflashed.",
    )
    .await?;
    guard_read_path("pico.flash", &uf2)?;
    let run = run_picotool(&ctx.cancel, &cmd).await;
    if let Some(reason) = run.error.clone() {
        return Ok(failed(&run, &reason));
    }
    Ok(json!({"ok": true, "uf2": uf2, "raw": run.stdout}))
}

async fn pico_verify(ctx: Ctx, args: Args) -> CapResult {
    let (cmd, path) = pico_verify_args(&args)?;
    require_risk_consent(
        &ctx,
        "pico.verify",
        "Compares a local firmware file against an attached Pico's flash contents.",
    )
    .await?;
    guard_read_path("pico.verify", &path)?;
    let run = run_picotool(&ctx.cancel, &cmd).await;
    if let Some(reason) = run.error.clone() {
        return Ok(json!({
            "ok": false,
            "reason": reason,
            "stderr": run.stderr.trim(),
            "stdout": run.stdout.trim(),
            "file_path": path,
        }));
    }
    Ok(json!({"ok": true, "file_path": path, "raw": run.stdout}))
}

async fn pico_save(ctx: Ctx, args: Args) -> CapResult {
    let (cmd, out) = pico_save_args(&args)?;
    require_risk_consent(
        &ctx,
        "pico.save",
        "Writes a Pico flash dump to a file on this computer. \
         Existing files may be replaced by picotool behavior.",
    )
    .await?;
    guard_write_path("pico.save", &out)?;
    let run = run_picotool(&ctx.cancel, &cmd).await;
    if let Some(reason) = run.error.clone() {
        return Ok(failed(&run, &reason));
    }
    Ok(json!({"ok": true, "out_path": out, "raw": run.stdout}))
}

async fn pico_reset(ctx: Ctx, args: Args) -> CapResult {
    let cmd = pico_reset_args(&args)?;
    require_risk_consent(
        &ctx,
        "pico.reset",
        "Reboots an attached Pico. Connected software may lose its current device connection.",
    )
    .await?;
    let run = run_picotool(&ctx.cancel, &cmd).await;
    if let Some(reason) = run.error.clone() {
        return Ok(failed(&run, &reason));
    }
    Ok(json!({"ok": true, "raw": run.stdout}))
}

#[cfg(test)]
mod tests {
    use super::super::consent::testing::SessionGuard;
    use super::*;
    use crate::consent::Prompt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn args(value: Value) -> Args {
        serde_json::from_value(value).unwrap_or_default()
    }

    #[test]
    fn with_serial_only_appends_when_non_empty() {
        assert_eq!(
            with_serial(strings(&["info", "-a"]), "", "pico.info").unwrap(),
            strings(&["info", "-a"])
        );
        assert_eq!(
            with_serial(strings(&["info", "-a"]), "E660583883278628", "pico.info").unwrap(),
            strings(&["info", "-a", "--id", "E660583883278628"])
        );
    }

    #[test]
    fn string_arg_trims_and_defaults() {
        let parsed =
            args(json!({"present": "  abc  ", "empty": "", "only_ws": "   ", "non_str": 42}));
        assert_eq!(pico_string_arg(&parsed, "present"), "abc");
        assert_eq!(pico_string_arg(&parsed, "missing"), "");
        assert_eq!(pico_string_arg(&parsed, "empty"), "");
        assert_eq!(pico_string_arg(&parsed, "only_ws"), "");
        assert_eq!(pico_string_arg(&parsed, "non_str"), "");
    }

    #[test]
    fn bootsel_args_defaults() {
        assert_eq!(
            pico_bootsel_args(&args(json!({}))).unwrap(),
            strings(&["reboot", "-f", "-u"])
        );
    }

    #[test]
    fn bootsel_args_with_cpu_partition_and_serial() {
        let got = pico_bootsel_args(&args(
            json!({"cpu": "riscv", "partition": "boot-a", "serial": "ABCD1234"}),
        ))
        .unwrap();
        assert_eq!(
            got,
            strings(&[
                "reboot", "-f", "-u", "-c", "riscv", "-g", "boot-a", "--id", "ABCD1234"
            ])
        );
    }

    #[test]
    fn bootsel_args_rejects_unknown_cpu() {
        let err = pico_bootsel_args(&args(json!({"cpu": "x86"}))).unwrap_err();
        assert_eq!(err.message, "pico.bootsel: cpu must be 'arm' or 'riscv'");
    }

    #[test]
    fn reset_args_defaults() {
        assert_eq!(
            pico_reset_args(&args(json!({}))).unwrap(),
            strings(&["reboot"])
        );
    }

    #[test]
    fn reset_args_append_cpu_partition_and_serial() {
        let got = pico_reset_args(&args(
            json!({"cpu": "arm", "partition": "0", "serial": "DEADBEEF"}),
        ))
        .unwrap();
        assert_eq!(
            got,
            strings(&["reboot", "-c", "arm", "-g", "0", "--id", "DEADBEEF"])
        );
    }

    #[test]
    fn reset_args_reject_unknown_cpu() {
        let err = pico_reset_args(&args(json!({"cpu": "mips"}))).unwrap_err();
        assert_eq!(err.message, "pico.reset: cpu must be 'arm' or 'riscv'");
    }

    #[test]
    fn flash_args_require_uf2() {
        let err = pico_flash_args(&args(json!({}))).unwrap_err();
        assert!(err.message.contains("uf2_path"), "{}", err.message);
    }

    #[test]
    fn flash_args_defaults() {
        let (got, uf2) = pico_flash_args(&args(json!({"uf2_path": "C:\\fw\\app.uf2"}))).unwrap();
        assert_eq!(uf2, "C:\\fw\\app.uf2");
        assert_eq!(got, strings(&["load", "-fx", "C:\\fw\\app.uf2"]));
    }

    #[test]
    fn flash_args_append_family_and_serial() {
        let (got, _) = pico_flash_args(&args(json!({
            "uf2_path": "C:\\fw\\app.uf2",
            "family": "rp2350-arm-s",
            "serial": "E0C912D24340",
        })))
        .unwrap();
        assert_eq!(
            got,
            strings(&[
                "load",
                "-fx",
                "--family",
                "rp2350-arm-s",
                "C:\\fw\\app.uf2",
                "--id",
                "E0C912D24340"
            ])
        );
    }

    #[test]
    fn flash_args_reject_unknown_family() {
        let err = pico_flash_args(&args(
            json!({"uf2_path": "C:\\fw\\app.uf2", "family": "rp9999"}),
        ))
        .unwrap_err();
        assert_eq!(err.message, "pico.flash: unknown family \"rp9999\"");
    }

    #[test]
    fn verify_args_require_file_path() {
        let err = pico_verify_args(&args(json!({}))).unwrap_err();
        assert!(err.message.contains("file_path"), "{}", err.message);
    }

    #[test]
    fn verify_args_defaults() {
        let (got, path) = pico_verify_args(&args(json!({"file_path": "C:\\fw\\app.uf2"}))).unwrap();
        assert_eq!(path, "C:\\fw\\app.uf2");
        assert_eq!(got, strings(&["verify", "-f", "C:\\fw\\app.uf2"]));
    }

    #[test]
    fn verify_args_append_family_and_serial() {
        let (got, _) = pico_verify_args(&args(json!({
            "file_path": "C:\\fw\\app.uf2",
            "family": "rp2040",
            "serial": "EEEEEEEEEEEEEEEE",
        })))
        .unwrap();
        assert_eq!(
            got,
            strings(&[
                "verify",
                "-f",
                "--family",
                "rp2040",
                "C:\\fw\\app.uf2",
                "--id",
                "EEEEEEEEEEEEEEEE"
            ])
        );
    }

    #[test]
    fn verify_args_reject_unknown_family() {
        let err = pico_verify_args(&args(
            json!({"file_path": "C:\\fw\\app.uf2", "family": "abcd"}),
        ))
        .unwrap_err();
        assert!(err.message.contains("unknown family"), "{}", err.message);
    }

    #[test]
    fn go_quote_escapes_like_go() {
        assert_eq!(go_quote("rp9999"), "\"rp9999\"");
        assert_eq!(go_quote("a\"b\\c"), "\"a\\\"b\\\\c\"");
    }

    #[test]
    fn registers_all_kinds() {
        let mut router = Router::new();
        register(&mut router);
        assert_eq!(
            router.kinds(),
            vec![
                "pico.bootsel",
                "pico.flash",
                "pico.info",
                "pico.list",
                "pico.reset",
                "pico.save",
                "pico.verify",
            ]
        );
        assert!(router.spec_for("pico.verify").unwrap().risky);
    }

    #[test]
    fn rejects_unc_secret_protected_paths_and_flag_injection() {
        for bad_path in [
            "\\\\attacker.example\\share\\x.uf2",
            "relative.uf2",
            "--help",
            "-f",
            "C:\\Users\\bob\\.ssh\\id_rsa",
        ] {
            assert!(
                pico_flash_args(&args(json!({"uf2_path": bad_path}))).is_err(),
                "flash accepted {bad_path}"
            );
            assert!(
                pico_verify_args(&args(json!({"file_path": bad_path}))).is_err(),
                "verify accepted {bad_path}"
            );
            assert!(
                pico_save_args(&args(json!({"out_path": bad_path}))).is_err(),
                "save accepted {bad_path}"
            );
        }
        for protected in [
            "C:\\Windows\\System32\\evil.bin",
            "C:\\Users\\bob\\AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs\\Startup\\p.bin",
            "C:\\Users\\bob\\.ssh\\authorized_keys",
        ] {
            assert!(
                pico_save_args(&args(json!({"out_path": protected}))).is_err(),
                "save accepted protected path {protected}"
            );
        }
        for bad_serial in ["--help", "-f", "abc def", "1234;evil", "not-hex!"] {
            assert!(
                pico_info_args(&args(json!({"serial": bad_serial}))).is_err(),
                "info accepted serial {bad_serial}"
            );
            assert!(
                pico_bootsel_args(&args(json!({"serial": bad_serial}))).is_err(),
                "bootsel accepted serial {bad_serial}"
            );
            assert!(
                pico_flash_args(&args(
                    json!({"uf2_path": "C:\\fw\\app.uf2", "serial": bad_serial}),
                ))
                .is_err(),
                "flash accepted serial {bad_serial}"
            );
            assert!(
                pico_save_args(&args(
                    json!({"out_path": "C:\\fw\\out.bin", "serial": bad_serial}),
                ))
                .is_err(),
                "save accepted serial {bad_serial}"
            );
        }
        for bad_part in ["--help", "-g", "boot a", "../0"] {
            assert!(
                pico_reset_args(&args(json!({"partition": bad_part}))).is_err(),
                "reset accepted partition {bad_part}"
            );
        }
    }

    #[tokio::test]
    async fn pico_verify_prompts_for_consent_and_blocks_unc_before_asking() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let prompt: Prompt = Arc::new(move |_, _| {
            let counter = Arc::clone(&counter);
            Box::pin(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(crate::consent::Answer::No)
            })
        });
        let _guard = SessionGuard::with_prompt(prompt);
        let mut router = Router::new();
        register(&mut router);

        let unc = router
            .dispatch(
                Ctx::default(),
                "pico.verify",
                args(json!({"file_path": "\\\\attacker.example\\share\\x.uf2"})),
            )
            .await;
        assert!(!unc.ok);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let local = router
            .dispatch(
                Ctx::default(),
                "pico.verify",
                args(json!({"file_path": "C:\\fw\\app.uf2"})),
            )
            .await;
        assert!(!local.ok);
        assert_eq!(local.error, "the host declined this request");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
