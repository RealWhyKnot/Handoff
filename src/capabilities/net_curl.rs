use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use base64::Engine;
use reqwest::Method;
use reqwest::header::{HeaderMap, LOCATION, REFERER, USER_AGENT};
use serde_json::{Map, Value, json};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use crate::dispatch::{Args, CapResult, Ctx, HandlerError, Router, handler};
use crate::util::go_quote;

use super::net::arg_string;
use super::net_resolve::{go_ip, lookup_ip_addrs};

const BODY_CAP: usize = 1 << 20;
const CLIENT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_VIA: usize = 5;
const USER_AGENT_VALUE: &str = "Handoff/0.1 (+https://github.com/RealWhyKnot/Handoff)";

pub fn register(router: &mut Router) {
    super::register_specs(
        router,
        include_str!("specs/net_curl.json"),
        vec![("net.curl", handler(net_curl))],
    );
}

const BLOCKED_V4: &[(Ipv4Addr, u8)] = &[
    (Ipv4Addr::UNSPECIFIED, 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];

const BLOCKED_V6: &[(Ipv6Addr, u8)] = &[
    (Ipv6Addr::UNSPECIFIED, 96),
    (Ipv6Addr::new(0, 0, 0, 0, 0xffff, 0, 0, 0), 96),
    (Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, 0, 0), 48),
    (Ipv6Addr::new(0x100, 0, 0, 0, 0, 0, 0, 0), 64),
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2001, 2, 0, 0, 0, 0, 0, 0), 48),
    (Ipv6Addr::new(0x2001, 0x20, 0, 0, 0, 0, 0, 0), 28),
    (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20),
    (Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7),
    (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10),
    (Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0), 10),
    (Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8),
];

const NAT64_WELL_KNOWN: Ipv6Addr = Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0);

fn in_prefix(bits: u128, base: u128, prefix: u8, width: u8) -> bool {
    let shift = width - prefix;
    (bits >> shift) == (base >> shift)
}

fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return Some(v4);
    }
    let bits = ip.to_bits();
    if in_prefix(bits, NAT64_WELL_KNOWN.to_bits(), 96, 128) {
        let address =
            u32::try_from(bits & u128::from(u32::MAX)).expect("the lower 32 bits fit in u32");
        return Some(Ipv4Addr::from_bits(address));
    }
    let segments = ip.segments();
    (segments[0] == 0x2002)
        .then(|| Ipv4Addr::from_bits((u32::from(segments[1]) << 16) | u32::from(segments[2])))
}

fn v4_blocked(ip: Ipv4Addr) -> bool {
    let bits = u128::from(ip.to_bits());
    BLOCKED_V4
        .iter()
        .any(|(base, prefix)| in_prefix(bits, u128::from(base.to_bits()), *prefix, 32))
}

fn v6_blocked(ip: Ipv6Addr) -> bool {
    let bits = ip.to_bits();
    BLOCKED_V6
        .iter()
        .any(|(base, prefix)| in_prefix(bits, base.to_bits(), *prefix, 128))
}

#[must_use]
pub fn is_public_unicast(ip: IpAddr) -> bool {
    match go_ip(ip) {
        IpAddr::V4(address) => !v4_blocked(address),
        IpAddr::V6(address) => {
            !embedded_v4(address).map_or_else(|| v6_blocked(address), v4_blocked)
        }
    }
}

fn go_status_text(code: u16) -> &'static str {
    match code {
        100 => "Continue",
        101 => "Switching Protocols",
        102 => "Processing",
        103 => "Early Hints",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        203 => "Non-Authoritative Information",
        204 => "No Content",
        205 => "Reset Content",
        206 => "Partial Content",
        207 => "Multi-Status",
        208 => "Already Reported",
        226 => "IM Used",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        305 => "Use Proxy",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Request Entity Too Large",
        414 => "Request URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Requested Range Not Satisfiable",
        417 => "Expectation Failed",
        418 => "I'm a teapot",
        421 => "Misdirected Request",
        422 => "Unprocessable Entity",
        423 => "Locked",
        424 => "Failed Dependency",
        425 => "Too Early",
        426 => "Upgrade Required",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        451 => "Unavailable For Legal Reasons",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        506 => "Variant Also Negotiates",
        507 => "Insufficient Storage",
        508 => "Loop Detected",
        510 => "Not Extended",
        511 => "Network Authentication Required",
        _ => "",
    }
}

fn canonical_header_key(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper = true;
    for character in name.chars() {
        if upper {
            out.push(character.to_ascii_uppercase());
        } else {
            out.push(character.to_ascii_lowercase());
        }
        upper = character == '-';
    }
    out
}

fn header_map(headers: &HeaderMap) -> Map<String, Value> {
    let mut out: Map<String, Value> = Map::new();
    let mut seen: Vec<String> = Vec::new();
    for name in headers.keys() {
        if name.as_str() == "transfer-encoding" {
            continue;
        }
        let key = canonical_header_key(name.as_str());
        if seen.contains(&key) {
            continue;
        }
        let joined = headers
            .get_all(name)
            .iter()
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
            .collect::<Vec<_>>()
            .join(", ");
        seen.push(key.clone());
        out.insert(key, Value::String(joined));
    }
    out
}

fn parse_go_url(raw: &str) -> Result<Url, String> {
    let bad = |message: &str| format!("net.curl: bad url: parse {}: {message}", go_quote(raw));
    if raw
        .chars()
        .any(|character| u32::from(character) < 0x20 || u32::from(character) == 0x7f)
    {
        return Err(bad("net/url: invalid control character in URL"));
    }
    let mut scheme = String::new();
    for (index, character) in raw.char_indices() {
        if character.is_ascii_alphabetic() {
            continue;
        }
        if character.is_ascii_digit() || character == '+' || character == '-' || character == '.' {
            if index == 0 {
                break;
            }
            continue;
        }
        if character == ':' {
            if index == 0 {
                return Err(bad("missing protocol scheme"));
            }
            scheme = raw[..index].to_lowercase();
        }
        break;
    }
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "net.curl: scheme must be http or https (got {})",
            go_quote(&scheme)
        ));
    }
    match Url::parse(raw) {
        Ok(parsed) => Ok(parsed),
        Err(url::ParseError::EmptyHost) => Err(format!(
            "net.curl: resolve {}: lookup : no such host",
            go_quote("")
        )),
        Err(err) => Err(bad(&err.to_string())),
    }
}

fn hostname(url: &Url) -> String {
    match url.host() {
        Some(Host::Domain(domain)) => domain.to_string(),
        Some(Host::Ipv4(address)) => address.to_string(),
        Some(Host::Ipv6(address)) => address.to_string(),
        None => String::new(),
    }
}

fn shown_url(url: &Url, first_raw: Option<&str>) -> String {
    if url.password().is_some() {
        let mut masked = url.clone();
        let _ = masked.set_password(Some("***"));
        return masked.to_string();
    }
    match first_raw {
        Some(raw) => raw.to_string(),
        None => url.to_string(),
    }
}

fn error_chain(err: &reqwest::Error) -> String {
    let mut text = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(inner) = source {
        let part = inner.to_string();
        let part = match part.rfind(" (os error ") {
            Some(index) => part[..index].to_string(),
            None => part,
        };
        text = format!("{text}: {part}");
        source = inner.source();
    }
    text
}

fn op_name(method: &Method) -> &'static str {
    if method == Method::HEAD {
        "Head"
    } else {
        "Get"
    }
}

async fn guard_lookup(
    cancel: &CancellationToken,
    host: &str,
    deadline: Option<Instant>,
    allow_private: bool,
) -> Result<Vec<IpAddr>, GuardError> {
    let addrs = lookup_ip_addrs(cancel, host, deadline)
        .await
        .map_err(GuardError::Lookup)?;
    if !allow_private {
        for address in &addrs {
            if !is_public_unicast(*address) {
                return Err(GuardError::Private(go_ip(*address).to_string()));
            }
        }
    }
    Ok(addrs)
}

enum GuardError {
    Lookup(String),
    Private(String),
}

fn build_client(host: &str, addrs: &[IpAddr], port: u16) -> Result<reqwest::Client, String> {
    crate::util::install_crypto_provider();
    let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    if host.parse::<IpAddr>().is_err() {
        let socks: Vec<SocketAddr> = addrs.iter().map(|ip| SocketAddr::new(*ip, port)).collect();
        builder = builder.resolve_to_addrs(host, &socks);
    }
    builder
        .build()
        .map_err(|err| format!("build the HTTP client: {err}"))
}

fn is_redirect(code: u16) -> bool {
    matches!(code, 301 | 302 | 303 | 307 | 308)
}

async fn first_lookup(
    cancel: &CancellationToken,
    host: &str,
    deadline: Instant,
    allow_private: bool,
) -> Result<Vec<IpAddr>, HandlerError> {
    guard_lookup(cancel, host, Some(deadline), allow_private)
        .await
        .map_err(|err| match err {
            GuardError::Lookup(message) => {
                HandlerError::plain(format!("net.curl: resolve {}: {message}", go_quote(host)))
            }
            GuardError::Private(ip) => HandlerError::plain(format!(
                "net.curl: refusing private/loopback destination {ip}"
            )),
        })
}

fn check_scheme(op: &str, next: &Url) -> Result<(), HandlerError> {
    if next.scheme() == "http" || next.scheme() == "https" {
        return Ok(());
    }
    Err(HandlerError::plain(format!(
        "{op} {}: unsupported protocol scheme {}",
        go_quote(&shown_url(next, None)),
        go_quote(next.scheme())
    )))
}

fn referer_for(cur: &Url, next: &Url) -> Option<String> {
    if cur.scheme() == "https" && next.scheme() == "http" {
        return None;
    }
    let mut cleaned = cur.clone();
    let _ = cleaned.set_username("");
    let _ = cleaned.set_password(None);
    Some(cleaned.to_string())
}

async fn read_body(
    resp: &mut reqwest::Response,
    cancel: &CancellationToken,
    deadline: Instant,
) -> (Vec<u8>, bool) {
    let mut body: Vec<u8> = Vec::new();
    loop {
        let chunk = tokio::select! {
            () = cancel.cancelled() => break,
            result = tokio::time::timeout_at(deadline, resp.chunk()) => result,
        };
        match chunk {
            Ok(Ok(Some(bytes))) => {
                body.extend_from_slice(&bytes);
                if body.len() > BODY_CAP {
                    break;
                }
            }
            _ => break,
        }
    }
    let truncated = body.len() > BODY_CAP;
    body.truncate(BODY_CAP);
    (body, truncated)
}

pub async fn run_curl(
    cancel: &CancellationToken,
    url_str: &str,
    method: &str,
    allow_private: bool,
    timeout: Duration,
) -> CapResult {
    let http_method = if method == "HEAD" {
        Method::HEAD
    } else {
        Method::GET
    };
    let op = op_name(&http_method);

    let deadline = Instant::now() + timeout;
    let mut cur = parse_go_url(url_str).map_err(HandlerError::plain)?;
    let host = hostname(&cur);
    let mut addrs = first_lookup(cancel, &host, deadline, allow_private).await?;

    let mut hops = 0usize;
    let mut first = true;
    let mut referer: Option<String> = None;

    let mut resp = loop {
        let shown = shown_url(&cur, if first { Some(url_str) } else { None });
        let fail =
            |message: String| HandlerError::plain(format!("{op} {}: {message}", go_quote(&shown)));
        let cur_host = hostname(&cur);
        let port = cur.port_or_known_default().unwrap_or(80);
        let client = build_client(&cur_host, &addrs, port).map_err(fail)?;
        let mut req = client
            .request(http_method.clone(), cur.clone())
            .header(USER_AGENT, USER_AGENT_VALUE);
        if let Some(referer_url) = &referer {
            req = req.header(REFERER, referer_url.as_str());
        }
        hops += 1;
        let sent = tokio::select! {
            () = cancel.cancelled() => return Err(fail("context canceled".to_string())),
            result = tokio::time::timeout_at(deadline, req.send()) => result,
        };
        let resp =
            match sent {
                Err(_) => return Err(fail(
                    "context deadline exceeded (Client.Timeout exceeded while awaiting headers)"
                        .to_string(),
                )),
                Ok(Err(err)) => return Err(fail(error_chain(&err))),
                Ok(Ok(reply)) => reply,
            };

        let code = resp.status().as_u16();
        let loc = resp
            .headers()
            .get(LOCATION)
            .map_or_default(|value| String::from_utf8_lossy(value.as_bytes()).into_owned());
        if !is_redirect(code) || loc.is_empty() {
            break resp;
        }

        let next = match cur.join(&loc) {
            Ok(parsed) => parsed,
            Err(err) => {
                return Err(fail(format!(
                    "failed to parse Location header {}: {err}",
                    go_quote(&loc)
                )));
            }
        };
        if hops >= MAX_VIA {
            return Err(fail("too many redirects".to_string()));
        }
        check_scheme(op, &next)?;
        let next_host = hostname(&next);
        match guard_lookup(cancel, &next_host, Some(deadline), allow_private).await {
            Ok(resolved) => addrs = resolved,
            Err(GuardError::Lookup(message)) => return Err(fail(message)),
            Err(GuardError::Private(ip)) => {
                return Err(fail(format!("redirect to private dest {ip}")));
            }
        }
        referer = referer_for(&cur, &next);
        cur = next;
        first = false;
    };

    let status = resp.status().as_u16();
    let headers = header_map(resp.headers());

    let (body, truncated) = if http_method == Method::GET {
        read_body(&mut resp, cancel, deadline).await
    } else {
        (Vec::new(), false)
    };

    let mut out = Map::new();
    out.insert("status".into(), json!(status));
    out.insert(
        "status_text".into(),
        json!(format!("{status} {}", go_status_text(status))),
    );
    out.insert("headers".into(), Value::Object(headers));
    out.insert("body_size".into(), json!(body.len()));
    out.insert("body_truncated".into(), json!(truncated));
    if http_method == Method::GET {
        out.insert(
            "body_base64".into(),
            json!(base64::engine::general_purpose::STANDARD.encode(&body)),
        );
    }
    Ok(Value::Object(out))
}

async fn net_curl(ctx: Ctx, args: Args) -> CapResult {
    let url_str = arg_string(&args, "url").unwrap_or_default();
    let mut method = "GET".to_string();
    if args.contains_key("method") {
        if let Some(value) = arg_string(&args, "method") {
            method = value;
        }
        method = method.to_uppercase();
    }
    if method != "GET" && method != "HEAD" {
        return Err(HandlerError::plain(format!(
            "net.curl: method must be GET or HEAD (got {})",
            go_quote(&method)
        )));
    }
    if url_str.is_empty() {
        return Err(HandlerError::plain("net.curl: 'url' is required"));
    }
    run_curl(&ctx.cancel, &url_str, &method, false, CLIENT_TIMEOUT).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn args(value: Value) -> Args {
        serde_json::from_value(value).unwrap_or_default()
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn serve_reply(path: &str, method: &str, referer: &str, user_agent: &str) -> Vec<u8> {
        match path {
            "/small" => b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\
                          X-Multi: 1\r\nX-Multi: 2\r\nContent-Length: 5\r\n\
                          Connection: close\r\n\r\nhello"
                .to_vec(),
            "/big" => {
                let mut bytes = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    BODY_CAP + 5000
                )
                .into_bytes();
                bytes.extend(std::iter::repeat_n(b'a', BODY_CAP + 5000));
                bytes
            }
            "/exact" => {
                let mut bytes = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {BODY_CAP}\r\n\
                     Connection: close\r\n\r\n"
                )
                .into_bytes();
                bytes.extend(std::iter::repeat_n(b'b', BODY_CAP));
                bytes
            }
            "/loop" => b"HTTP/1.1 302 Found\r\nLocation: /loop\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
            "/to-small" => b"HTTP/1.1 301 Moved Permanently\r\nLocation: /small\r\n\
                             Content-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
            "/no-location" => b"HTTP/1.1 302 Found\r\nContent-Length: 0\r\n\
                                Connection: close\r\n\r\n"
                .to_vec(),
            "/echo" => {
                let body = format!("{method}|{referer}|{user_agent}");
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                )
                .into_bytes()
            }
            "/to-echo" => b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /echo\r\n\
                            Content-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
            "/to-ftp" => b"HTTP/1.1 302 Found\r\nLocation: ftp://127.0.0.1/x\r\n\
                           Content-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
            "/to-ftp-unresolvable" => {
                b"HTTP/1.1 302 Found\r\nLocation: ftp://nonexistent-host.invalid/x\r\n\
                  Content-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            }
            _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\
                   Connection: close\r\n\r\n"
                .to_vec(),
        }
    }

    async fn serve() -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 1024];
                    while !buf.windows(4).any(|window| window == b"\r\n\r\n") {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(bytes_read) => buf.extend_from_slice(&tmp[..bytes_read]),
                        }
                    }
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    let mut lines = text.split("\r\n");
                    let first = lines.next().unwrap_or("");
                    let mut parts = first.split(' ');
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let referer = lines
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("referer: ")
                                .map(|_| line[9..].to_string())
                        })
                        .unwrap_or_default();
                    let user_agent = text
                        .split("\r\n")
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("user-agent: ")
                                .map(|_| line[12..].to_string())
                        })
                        .unwrap_or_default();
                    match path.as_str() {
                        "/stall-headers" => {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                        "/stall-body" => {
                            let _ = sock
                                .write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\
                                      Connection: close\r\n\r\npartial",
                                )
                                .await;
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                        _ => {
                            let reply = serve_reply(&path, &method, &referer, &user_agent);
                            let _ = sock.write_all(&reply).await;
                            let _ = sock.shutdown().await;
                        }
                    }
                });
            }
        });
        (port, hits)
    }

    async fn fetch(port: u16, path: &str, method: &str, timeout: Duration) -> CapResult {
        run_curl(
            &CancellationToken::new(),
            &format!("http://127.0.0.1:{port}{path}"),
            method,
            true,
            timeout,
        )
        .await
    }

    fn body_of(value: &Value) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(value["body_base64"].as_str().unwrap())
            .unwrap()
    }

    #[test]
    fn registers_net_curl() {
        let mut router = Router::new();
        register(&mut router);
        assert_eq!(router.kinds(), vec!["net.curl"]);
        assert!(router.spec_for("net.curl").unwrap().default_timeout_ms > 0);
    }

    #[test]
    fn public_unicast_matches_go_rules() {
        for bad in [
            "127.0.0.1",
            "127.9.9.9",
            "::1",
            "0.0.0.0",
            "::",
            "169.254.1.1",
            "fe80::1",
            "224.0.0.1",
            "224.5.5.5",
            "239.1.1.1",
            "ff02::1",
            "ff05::1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "fc00::1",
            "fd12:3456::1",
            "100.64.0.1",
            "100.127.255.255",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:0:127.0.0.1",
            "::ffff:0:10.0.0.1",
            "0.1.2.3",
            "255.255.255.255",
            "240.0.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b:1::1.1.1.1",
            "2002:7f00:1::1",
            "2002:0a00:1::1",
            "2001::1",
            "2001:2::1",
            "2001:20::1",
            "2001:db8::1",
            "3fff::1",
            "100::1",
            "fec0::1",
        ] {
            assert!(!is_public_unicast(ip(bad)), "{bad}");
        }
        for good in [
            "1.1.1.1",
            "8.8.8.8",
            "172.15.0.1",
            "172.32.0.1",
            "192.169.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
            "64:ff9b::1.1.1.1",
            "2002:0101:0101::1",
        ] {
            assert!(is_public_unicast(ip(good)), "{good}");
        }
    }

    #[tokio::test]
    async fn validates_method_url_and_scheme() {
        let mut router = Router::new();
        register(&mut router);
        let cases = [
            (
                json!({"url": "http://1.1.1.1", "method": "post"}),
                "net.curl: 'method' must be one of: GET, HEAD",
            ),
            (json!({}), "net.curl: 'url' is required"),
            (
                json!({"url": "ftp://example.com"}),
                "net.curl: scheme must be http or https (got \"ftp\")",
            ),
            (
                json!({"url": "example.com"}),
                "net.curl: scheme must be http or https (got \"\")",
            ),
            (
                json!({"url": "FILE:///c:/x"}),
                "net.curl: scheme must be http or https (got \"file\")",
            ),
        ];
        for (input, want) in cases {
            let out = router
                .dispatch(Ctx::default(), "net.curl", args(input.clone()))
                .await;
            assert!(!out.ok, "{input}");
            assert_eq!(out.error, want);
        }
        let out = router
            .dispatch(Ctx::default(), "net.curl", args(json!({"url": ":foo"})))
            .await;
        assert_eq!(
            out.error,
            "net.curl: bad url: parse \":foo\": missing protocol scheme"
        );
        let out = router
            .dispatch(
                Ctx::default(),
                "net.curl",
                args(json!({"url": "http://a\u{1}b"})),
            )
            .await;
        assert!(
            out.error.contains("invalid control character in URL"),
            "{}",
            out.error
        );
    }

    #[tokio::test]
    async fn refuses_private_and_loopback_destinations() {
        let mut router = Router::new();
        register(&mut router);
        for (url, ipstr) in [
            ("http://127.0.0.1:9/", "127.0.0.1"),
            ("http://[::1]:9/", "::1"),
            ("http://10.0.0.5/", "10.0.0.5"),
            ("http://192.168.0.1/", "192.168.0.1"),
            ("http://100.64.0.1/", "100.64.0.1"),
        ] {
            let out = router
                .dispatch(Ctx::default(), "net.curl", args(json!({"url": url})))
                .await;
            assert!(!out.ok, "{url}");
            assert_eq!(
                out.error,
                format!("net.curl: refusing private/loopback destination {ipstr}")
            );
        }
        let out = router
            .dispatch(
                Ctx::default(),
                "net.curl",
                args(json!({"url": "http://localhost/"})),
            )
            .await;
        assert!(
            out.error
                .starts_with("net.curl: refusing private/loopback destination ")
                || out.error.starts_with("net.curl: resolve"),
            "{}",
            out.error
        );
    }

    #[tokio::test]
    async fn get_returns_status_headers_and_base64_body() {
        let (port, _) = serve().await;
        let out = fetch(port, "/small", "GET", CLIENT_TIMEOUT).await.unwrap();
        assert_eq!(out["status"], json!(200));
        assert_eq!(out["status_text"], json!("200 OK"));
        assert_eq!(out["body_size"], json!(5));
        assert_eq!(out["body_truncated"], json!(false));
        assert_eq!(body_of(&out), b"hello");
        assert_eq!(out["headers"]["Content-Type"], json!("text/plain"));
        assert_eq!(out["headers"]["X-Multi"], json!("1, 2"));
        assert_eq!(out["headers"]["Content-Length"], json!("5"));
    }

    #[tokio::test]
    async fn head_has_no_body_fields() {
        let (port, _) = serve().await;
        let out = fetch(port, "/small", "HEAD", CLIENT_TIMEOUT).await.unwrap();
        assert_eq!(out["status"], json!(200));
        assert_eq!(out["body_size"], json!(0));
        assert_eq!(out["body_truncated"], json!(false));
        assert!(out.get("body_base64").is_none());
    }

    #[tokio::test]
    async fn bodies_are_capped_at_one_mebibyte() {
        let (port, _) = serve().await;
        let out = fetch(port, "/big", "GET", CLIENT_TIMEOUT).await.unwrap();
        assert_eq!(out["body_size"], json!(BODY_CAP));
        assert_eq!(out["body_truncated"], json!(true));
        assert_eq!(body_of(&out).len(), BODY_CAP);

        let out = fetch(port, "/exact", "GET", CLIENT_TIMEOUT).await.unwrap();
        assert_eq!(out["body_size"], json!(BODY_CAP));
        assert_eq!(out["body_truncated"], json!(false));
    }

    #[tokio::test]
    async fn unknown_status_text_and_404() {
        let (port, _) = serve().await;
        let out = fetch(port, "/nope", "GET", CLIENT_TIMEOUT).await.unwrap();
        assert_eq!(out["status"], json!(404));
        assert_eq!(out["status_text"], json!("404 Not Found"));
        assert_eq!(out["body_size"], json!(0));
        assert_eq!(body_of(&out), b"");
    }

    #[tokio::test]
    async fn redirects_are_followed_with_referer_and_user_agent() {
        let (port, hits) = serve().await;
        let out = fetch(port, "/to-small", "GET", CLIENT_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(body_of(&out), b"hello");
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        let out = fetch(port, "/to-echo", "GET", CLIENT_TIMEOUT)
            .await
            .unwrap();
        let body = String::from_utf8(body_of(&out)).unwrap();
        assert_eq!(
            body,
            format!("GET|http://127.0.0.1:{port}/to-echo|{USER_AGENT_VALUE}")
        );
    }

    #[tokio::test]
    async fn redirect_without_location_is_returned_as_is() {
        let (port, _) = serve().await;
        let out = fetch(port, "/no-location", "GET", CLIENT_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(out["status"], json!(302));
        assert_eq!(out["status_text"], json!("302 Found"));
    }

    #[tokio::test]
    async fn stops_after_five_requests_with_too_many_redirects() {
        let (port, hits) = serve().await;
        let err = fetch(port, "/loop", "GET", CLIENT_TIMEOUT)
            .await
            .unwrap_err();
        assert_eq!(
            err.message,
            format!("Get \"http://127.0.0.1:{port}/loop\": too many redirects")
        );
        assert_eq!(hits.load(Ordering::SeqCst), 5);
        let err = fetch(port, "/loop", "HEAD", CLIENT_TIMEOUT)
            .await
            .unwrap_err();
        assert!(err.message.starts_with("Head \""), "{}", err.message);
    }

    #[tokio::test]
    async fn redirect_to_another_scheme_is_unsupported() {
        let (port, _) = serve().await;
        let err = fetch(port, "/to-ftp", "GET", CLIENT_TIMEOUT)
            .await
            .unwrap_err();
        assert_eq!(
            err.message,
            "Get \"ftp://127.0.0.1/x\": unsupported protocol scheme \"ftp\""
        );
    }

    #[tokio::test]
    async fn redirect_to_disallowed_scheme_fails_before_dns_lookup() {
        let (port, _) = serve().await;
        let err = fetch(port, "/to-ftp-unresolvable", "GET", CLIENT_TIMEOUT)
            .await
            .unwrap_err();
        assert_eq!(
            err.message,
            "Get \"ftp://nonexistent-host.invalid/x\": unsupported protocol scheme \"ftp\""
        );
    }

    #[tokio::test]
    async fn header_wait_is_bounded_by_the_client_timeout() {
        let (port, _) = serve().await;
        let started = std::time::Instant::now();
        let err = fetch(port, "/stall-headers", "GET", Duration::from_millis(600))
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(
            err.message,
            format!(
                "Get \"http://127.0.0.1:{port}/stall-headers\": \
                 context deadline exceeded (Client.Timeout exceeded while awaiting headers)"
            )
        );
    }

    #[tokio::test]
    async fn a_stalled_body_returns_what_arrived() {
        let (port, _) = serve().await;
        let out = fetch(port, "/stall-body", "GET", Duration::from_millis(800))
            .await
            .unwrap();
        assert_eq!(out["status"], json!(200));
        assert_eq!(body_of(&out), b"partial");
        assert_eq!(out["body_size"], json!(7));
        assert_eq!(out["body_truncated"], json!(false));
    }

    #[tokio::test]
    async fn cancellation_aborts_the_request() {
        let (port, _) = serve().await;
        let cancel = CancellationToken::new();
        let cancel_handle = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel_handle.cancel();
        });
        let err = run_curl(
            &cancel,
            &format!("http://127.0.0.1:{port}/stall-headers"),
            "GET",
            true,
            CLIENT_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(
            err.message.ends_with(": context canceled"),
            "{}",
            err.message
        );
    }

    #[test]
    fn header_keys_are_canonicalized() {
        assert_eq!(canonical_header_key("content-type"), "Content-Type");
        assert_eq!(canonical_header_key("x-multi"), "X-Multi");
        assert_eq!(canonical_header_key("etag"), "Etag");
    }
}
