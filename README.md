<p align="center">
  <img src=".github/assets/banner.png" alt="Handoff" width="100%">
</p>

<p align="center">Your helper only needs a browser.</p>

<p align="center">
  <a href="https://github.com/RealWhyKnot/Handoff/releases/latest"><img src=".github/assets/download.svg" alt="Download Handoff"></a>
  <a href="https://handoff.whyknot.dev"><img src=".github/assets/website.svg" alt="Handoff website"></a>
  <a href="https://handoff.whyknot.dev/docs"><img src=".github/assets/api.svg" alt="API docs"></a>
</p>

<p align="center">
  <a href="https://github.com/RealWhyKnot/Handoff/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/RealWhyKnot/Handoff?label=&amp;style=flat-square&amp;labelColor=0a246a&amp;color=1855ab"></a>
  <a href="https://github.com/RealWhyKnot/Handoff/releases"><img alt="Downloads" src="https://img.shields.io/github/downloads/RealWhyKnot/Handoff/total?label=downloads&amp;style=flat-square&amp;labelColor=0a246a&amp;color=386795"></a>
  <a href="https://handoff.whyknot.dev"><img alt="handoff.whyknot.dev status" src="https://img.shields.io/website?url=https%3A%2F%2Fhandoff.whyknot.dev%2Fhealth&amp;label=relay&amp;up_message=online&amp;down_message=offline&amp;style=flat-square&amp;labelColor=0a246a&amp;up_color=16705a&amp;down_color=af2842"></a>
</p>

Handoff lets someone troubleshoot your Windows PC while you watch each command in the console. Your PC only makes an outbound connection to `handoff.whyknot.dev`. You don't need port forwarding or a VPN.

## Quick start

Requires 64-bit Windows 10 or 11.

1. Download `handoff.exe` from the [latest release](https://github.com/RealWhyKnot/Handoff/releases/latest).
2. Run it for the menu, or `handoff new` to start a session immediately.
3. Send the link Handoff prints to someone you trust. They can open it in their browser.

> [!IMPORTANT]
> You can end the session at any time. Press <kbd>Ctrl</kbd> + <kbd>C</kbd> or <kbd>q</kbd> in the Handoff console.

## What the helper can run

A helper can check hardware, processes, services, drivers, event logs, registry keys, installed apps, Windows Update, and Defender. Network checks include ping, traceroute, DNS, HTTP, TLS, Wi-Fi, and the firewall.

They can also work with files, printers, scheduled tasks, startup items, and Raspberry Pi Pico boards. PowerShell commands and tunnels to ports on your PC or local network require your approval.

See the full list in the [command reference](https://handoff.whyknot.dev/docs#commands) or [OpenAPI spec](https://handoff.whyknot.dev/openapi.json).

## Consent and safety

Anything that modifies your PC waits for your approval first: killing processes, changing services, uploading/creating/deleting files, running PowerShell, opening tunnels, or putting a Pico into BOOTSEL / flashing / saving / resetting it. File and PowerShell approvals last 15 minutes by default, restarts and shutdowns ask every time, and other categories stay allowed until the session ends. Helpers can also ask for a one-time approval or a custom window up to 240 minutes. Saying no pauses repeat prompts for that category for 60 seconds instead of blocking it for the rest of the session.

For **read-only help**, start Handoff with this command. It automatically declines requests to change your PC.

```powershell
handoff new --consent deny
```

## Updating and uninstalling

Run `handoff update` to download the latest release and verify its SHA-256 (`handoff update --check` checks without installing). Pass `--beta` to follow pre-releases or `--stable` to switch back; Handoff saves the channel choice, including when paired with `--check`. Switching to `--stable` doesn't downgrade an installed beta; it stays put until a newer stable release comes out. Startup update checks can be disabled with `HANDOFF_NO_UPDATE_CHECK=1`.

To uninstall, delete `handoff.exe`. To wipe saved files too, delete:
- `%APPDATA%\whyknot\handoff\` (config)
- `%LOCALAPPDATA%\whyknot\handoff\` (logs)
- `%PROGRAMDATA%\whyknot\handoff\` (audit trail)

## Helpers, CLI, and API

Open the session link in a browser or use the CLI.

| What you want to do | Command |
| --- | --- |
| Open a session in your terminal | `handoff connect <link>` |
| Run one command and print the output | `handoff exec <token> <kind>` |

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

Open an [issue](https://github.com/RealWhyKnot/Handoff/issues/new) before sending a PR. See [CONTRIBUTING.md](CONTRIBUTING.md) or [report a security issue](.github/SECURITY.md).

## License and legal

GPL-3.0-or-later. See [LICENSE](LICENSE), [Terms of Service](TERMS.md), and [Privacy Policy](PRIVACY.md).
