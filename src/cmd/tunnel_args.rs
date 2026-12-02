use super::connect::default_relay;
use super::tunnel::DEFAULT_LOCAL_PORT;
use super::tunnel::PORT_SCAN_RANGE;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelOptions {
    pub token: String,
    pub local_port: u16,
    pub relay: String,
    pub http_host: String,
    pub port_explicit: bool,
}

fn parse_port(raw: &str, shown: &str) -> Result<u16, String> {
    match raw
        .parse::<i64>()
        .ok()
        .and_then(|port| u16::try_from(port).ok())
    {
        Some(port) if port > 0 => Ok(port),
        _ => Err(format!(
            "invalid --local-port {}",
            crate::util::go_quote(shown)
        )),
    }
}

pub fn clean_http_host(host: &str) -> Result<String, String> {
    let host = host.trim();
    if host.is_empty() {
        return Err("--http-host requires a non-empty value".to_string());
    }
    if host.contains(['\r', '\n']) {
        return Err("--http-host must not contain newlines".to_string());
    }
    Ok(host.to_string())
}

pub fn parse_tunnel_args(args: &[String]) -> Result<TunnelOptions, String> {
    parse_tunnel_args_with(args, &default_relay())
}

pub fn parse_tunnel_args_with(
    args: &[String],
    default_relay: &str,
) -> Result<TunnelOptions, String> {
    let mut local_port: u16 = 0;
    let mut relay = default_relay.to_string();
    let mut http_host = String::new();
    let mut token = String::new();
    let mut positional = 0;

    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let value_of = |name: &str, cursor: &mut usize| -> Result<String, String> {
            if *cursor + 1 >= args.len() {
                return Err(format!("{name} requires a value"));
            }
            *cursor += 1;
            Ok(args[*cursor].clone())
        };
        match arg {
            "--local-port" | "-p" => {
                let raw_value = value_of("--local-port", &mut index)?;
                local_port = parse_port(&raw_value, &raw_value)?;
            }
            "--relay" => relay = value_of("--relay", &mut index)?,
            "--http-host" | "--host-header" => {
                let raw_value = value_of("--http-host", &mut index)?;
                http_host = clean_http_host(&raw_value)?;
            }
            _ if arg.starts_with("--local-port=") => {
                local_port = parse_port(&arg["--local-port=".len()..], arg)?;
            }
            _ if arg.starts_with("--relay=") => relay = arg["--relay=".len()..].to_string(),
            _ if arg.starts_with("--http-host=") => {
                http_host = clean_http_host(&arg["--http-host=".len()..])?;
            }
            _ if arg.starts_with("--host-header=") => {
                http_host = clean_http_host(&arg["--host-header=".len()..])?;
            }
            _ if arg.starts_with('-') => {
                return Err(format!("unknown flag {}", crate::util::go_quote(arg)));
            }
            _ => {
                if positional == 0 {
                    token = arg.to_string();
                    positional += 1;
                } else {
                    return Err(format!(
                        "unexpected argument {}",
                        crate::util::go_quote(arg)
                    ));
                }
            }
        }
        index += 1;
    }

    let token = token.trim().to_string();
    if token.is_empty() {
        return Err("connect token is required".to_string());
    }
    let port_explicit = local_port != 0;
    if local_port == 0 {
        local_port = DEFAULT_LOCAL_PORT;
    }
    Ok(TunnelOptions {
        token,
        local_port,
        relay,
        http_host,
        port_explicit,
    })
}

pub fn bind_local_listener(port: u16, explicit: bool) -> std::io::Result<TcpListener> {
    let attempts = if explicit { 1 } else { PORT_SCAN_RANGE };
    let mut last_err: Option<std::io::Error> = None;
    for offset in 0..attempts {
        let Ok(candidate) = u16::try_from(u32::from(port) + offset) else {
            break;
        };
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, candidate));
        match TcpListener::bind(addr) {
            Ok(listener) => return Ok(listener),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("no port available")))
}

#[must_use]
pub fn is_tunnel_url(token: &str) -> bool {
    ["http://", "https://", "ws://", "wss://"]
        .iter()
        .any(|prefix| token.starts_with(prefix))
}

fn swap_scheme(mut parsed: url::Url) -> url::Url {
    let target = match parsed.scheme() {
        "http" => Some("ws"),
        "https" => Some("wss"),
        _ => None,
    };
    if let Some(scheme) = target {
        let _ = parsed.set_scheme(scheme);
    }
    parsed
}

pub fn tunnel_ws_url(relay_base: &str, token: &str) -> Result<String, String> {
    if is_tunnel_url(token) {
        let parsed =
            url::Url::parse(token).map_err(|err| format!("parse the tunnel address: {err}"))?;
        return Ok(swap_scheme(parsed).to_string());
    }
    let base = relay_base.trim_end_matches('/');
    let parsed = url::Url::parse(&format!("{base}/api/tunnel/{token}"))
        .map_err(|err| format!("build the tunnel address: {err}"))?;
    Ok(swap_scheme(parsed).to_string())
}
