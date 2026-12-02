<p align="center">
  <img src=".github/assets/banner.png" alt="Handoff" width="100%">
</p>

<p align="center">
  <a href="https://github.com/RealWhyKnot/Handoff/actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/RealWhyKnot/Handoff/ci.yml?branch=main&label=ci&style=flat-square&labelColor=0a246a"></a>
  <a href="https://github.com/RealWhyKnot/Handoff/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/RealWhyKnot/Handoff?label=release&style=flat-square&labelColor=0a246a&color=3a6ea5"></a>
  <a href="https://github.com/RealWhyKnot/Handoff/releases"><img alt="Downloads" src="https://img.shields.io/github/downloads/RealWhyKnot/Handoff/total?label=downloads&style=flat-square&labelColor=0a246a&color=3a6ea5"></a>
  <a href="https://handoff.whyknot.dev"><img alt="handoff.whyknot.dev status" src="https://img.shields.io/website?url=https%3A%2F%2Fhandoff.whyknot.dev%2Fhealth&label=handoff.whyknot.dev&up_message=online&down_message=offline&style=flat-square&labelColor=0a246a"></a>
  <img alt="Windows 10 and 11, 64-bit" src="https://img.shields.io/badge/windows-10%20%7C%2011%20x64-3a6ea5?style=flat-square&labelColor=0a246a">
  <a href="LICENSE"><img alt="License: GPL-3.0-or-later" src="https://img.shields.io/badge/license-GPL--3.0--or--later-3a6ea5?style=flat-square&labelColor=0a246a"></a>
</p>

<p align="center">
  <a href="https://github.com/RealWhyKnot/Handoff/releases/latest">Download</a> ·
  <a href="https://handoff.whyknot.dev">Website</a> ·
  <a href="https://handoff.whyknot.dev/docs">API docs</a> ·
  <a href="https://github.com/RealWhyKnot/Handoff/issues/new">Report a bug</a> ·
  <a href=".github/SECURITY.md">Security</a>
</p>

Let someone troubleshoot your Windows PC from their browser. Run `handoff.exe`, send them the session link it prints, and watch every command they run right in your console.

Your PC only opens an outbound connection to `handoff.whyknot.dev`, so you don't need port forwarding or a VPN.

## Quick start

Requires 64-bit Windows 10 or 11.

1. Download `handoff.exe` from the [latest release](https://github.com/RealWhyKnot/Handoff/releases/latest).
2. Run it for the menu, or `handoff new` to start a session immediately.
3. Send the printed link to whoever is helping you.

Press `Ctrl+C` or `q` to end the session.

## What the helper can run

Helpers can inspect hardware and system info, run network checks (ping, traceroute, DNS, HTTP, TLS, Wi-Fi, firewall), check processes, services, drivers, event logs, registry keys, Windows Update, Defender, installed apps, startup items, scheduled tasks, printers, files, Raspberry Pi Pico boards, and PowerShell, or tunnel to a port on your PC or local network (like a router admin page).

See the full list in the [command reference](https://handoff.whyknot.dev/docs#commands) or [OpenAPI spec](https://handoff.whyknot.dev/openapi.json).

## Consent and safety

Anything that modifies your PC waits for your approval first: killing processes, changing services, uploading/creating/deleting files, running PowerShell, opening tunnels, or putting a Pico into BOOTSEL / flashing / saving / resetting it. Saying yes allows that command for the rest of the session; saying no blocks it until the session ends.

For read-only help, start with `handoff new --consent deny` to automatically turn down all modifying commands.

## Updating and uninstalling

Run `handoff update` to download the latest release and verify its SHA-256 (`handoff update --check` checks without installing). Pass `--beta` to follow pre-releases or `--stable` to switch back; Handoff saves the channel choice, including when paired with `--check`. Switching to `--stable` doesn't downgrade an installed beta; it stays put until a newer stable release comes out. Startup update checks can be disabled with `HANDOFF_NO_UPDATE_CHECK=1`.

To uninstall, delete `handoff.exe`. To wipe saved files too, delete:
- `%APPDATA%\whyknot\handoff\` (config)
- `%LOCALAPPDATA%\whyknot\handoff\` (logs)
- `%PROGRAMDATA%\whyknot\handoff\` (audit trail)

## Helpers, CLI, and API

Open the session link in a browser, or use the CLI:
- `handoff connect <link>` opens a session from your terminal.
- `handoff exec <token> <kind>` runs one command and prints the output.

You can also script against the relay's HTTP API ([docs](https://handoff.whyknot.dev/docs), [OpenAPI](https://handoff.whyknot.dev/openapi.json)):

```sh
curl -sS -X POST 'https://handoff.whyknot.dev/api/sessions/<view-token>/run' \
  -H 'Content-Type: application/json' \
  -d '{"kind":"sys.uptime"}'
```

## How it works

```
handoff.exe            on the PC that needs help
   v  WebSocket, outbound only
handoff.whyknot.dev    relay
   v  HTTPS and WebSocket
browser or script      the person helping
```

`handoff new` creates a one-time session on the relay and keeps an outbound WebSocket open until you close the app.

## Building

Requires Rust (version pinned in `rust-toolchain.toml`).

```powershell
git clone https://github.com/RealWhyKnot/Handoff
cd Handoff
cargo build --release
```

Output goes to `target/release/handoff.exe`. `pico.*` commands use `picotool` from `PATH`, or you can embed it into the binary:

```powershell
./scripts/fetch-picotool.ps1
cargo build --release --features embed_picotool
```

Open an [issue](https://github.com/RealWhyKnot/Handoff/issues/new) before sending a PR. See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
