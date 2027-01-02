use super::tunnel_args::clean_http_host;
use std::net::IpAddr;

pub const HTTP_HEADER_REWRITE_LIMIT: usize = 64 * 1024;

const HTTP_METHOD_PREFIXES: [&[u8]; 8] = [
    b"GET ",
    b"POST ",
    b"HEAD ",
    b"PUT ",
    b"DELETE ",
    b"OPTIONS ",
    b"PATCH ",
    b"TRACE ",
];

#[must_use]
pub fn default_tunnel_http_host(host: &str, port: i64) -> String {
    let host = host.trim();
    if host.is_empty() || is_loopback_tunnel_host(host) {
        return String::new();
    }
    if port <= 0 || port == 80 {
        return clean_http_host(host).unwrap_or_default();
    }
    let host_port = if host.parse::<IpAddr>().is_ok() && host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    clean_http_host(&host_port).unwrap_or_default()
}

fn is_loopback_tunnel_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Err(_) => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyFraming {
    Fixed(u64),
    Upgrade,
    ForceClose,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RewriterPhase {
    Header(Vec<u8>),
    Body(u64),
    Passthrough,
}

pub(super) struct HttpHostRewriter {
    host: String,
    phase: RewriterPhase,
}

impl HttpHostRewriter {
    pub(super) fn new(host: String) -> Self {
        let phase = if host.is_empty() {
            RewriterPhase::Passthrough
        } else {
            RewriterPhase::Header(Vec::new())
        };
        Self { host, phase }
    }

    pub(super) fn push(&mut self, incoming: &[u8]) -> Vec<u8> {
        if incoming.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(incoming.len());
        let mut slice = incoming;
        loop {
            match &mut self.phase {
                RewriterPhase::Passthrough => {
                    out.extend_from_slice(slice);
                    return out;
                }
                RewriterPhase::Body(remaining) => {
                    let avail = u64::try_from(slice.len()).unwrap_or(u64::MAX);
                    let take = usize::try_from(avail.min(*remaining)).unwrap_or(slice.len());
                    out.extend_from_slice(&slice[..take]);
                    *remaining -= u64::try_from(take).unwrap_or(0);
                    slice = &slice[take..];
                    if *remaining == 0 {
                        self.phase = RewriterPhase::Header(Vec::new());
                    }
                    if slice.is_empty() {
                        return out;
                    }
                }
                RewriterPhase::Header(pending) => {
                    pending.extend_from_slice(slice);
                    slice = &[];
                    if !has_http_method_prefix(pending) {
                        if may_become_http_method(pending) {
                            return out;
                        }
                        out.extend_from_slice(pending);
                        self.phase = RewriterPhase::Passthrough;
                        return out;
                    }
                    let Some(header_end) =
                        pending.windows(4).position(|window| window == b"\r\n\r\n")
                    else {
                        if pending.len() < HTTP_HEADER_REWRITE_LIMIT {
                            return out;
                        }
                        out.extend_from_slice(pending);
                        self.phase = RewriterPhase::Passthrough;
                        return out;
                    };
                    let header = &pending[..header_end];
                    let trailing = pending[header_end + 4..].to_vec();
                    let framing = inspect_framing(header);
                    let force_close = matches!(framing, BodyFraming::ForceClose);
                    out.extend_from_slice(&rewrite_header_block(header, &self.host, force_close));
                    out.extend_from_slice(b"\r\n\r\n");
                    match framing {
                        BodyFraming::Fixed(0) => {
                            self.phase = RewriterPhase::Header(Vec::new());
                            if trailing.is_empty() {
                                return out;
                            }
                            if let RewriterPhase::Header(next_buf) = &mut self.phase {
                                next_buf.extend_from_slice(&trailing);
                            }
                        }
                        BodyFraming::Fixed(body_len) => {
                            self.phase = RewriterPhase::Body(body_len);
                            if trailing.is_empty() {
                                return out;
                            }
                            let next = self.push(&trailing);
                            out.extend_from_slice(&next);
                            return out;
                        }
                        BodyFraming::Upgrade | BodyFraming::ForceClose => {
                            out.extend_from_slice(&trailing);
                            self.phase = RewriterPhase::Passthrough;
                            return out;
                        }
                    }
                }
            }
        }
    }

    pub(super) fn finish(&mut self) -> Vec<u8> {
        let pending = match &mut self.phase {
            RewriterPhase::Header(buf) => std::mem::take(buf),
            RewriterPhase::Body(_) | RewriterPhase::Passthrough => Vec::new(),
        };
        self.phase = RewriterPhase::Passthrough;
        pending
    }
}

#[must_use]
pub fn rewrite_http_host_header(data: &[u8], host: &str) -> Option<Vec<u8>> {
    if host.is_empty() {
        return Some(data.to_vec());
    }
    if !has_http_method_prefix(data) {
        if may_become_http_method(data) {
            return None;
        }
        return Some(data.to_vec());
    }
    let Some(header_end) = data.windows(4).position(|window| window == b"\r\n\r\n") else {
        if data.len() < HTTP_HEADER_REWRITE_LIMIT {
            return None;
        }
        return Some(data.to_vec());
    };

    let header = &data[..header_end];
    let body = &data[header_end + 4..];
    let mut rewritten = rewrite_header_block(header, host, false);
    rewritten.extend_from_slice(b"\r\n\r\n");
    rewritten.extend_from_slice(body);
    Some(rewritten)
}

fn rewrite_header_block(header: &[u8], host: &str, force_close: bool) -> Vec<u8> {
    let lines = split_crlf(header);
    let host_line = format!("Host: {host}").into_bytes();
    let mut out: Vec<Vec<u8>> = Vec::with_capacity(lines.len() + 2);
    out.push(lines[0].to_vec());
    let mut replaced_host = false;
    let mut replaced_conn = false;
    for line in &lines[1..] {
        if line.len() >= 5 && line[..5].eq_ignore_ascii_case(b"host:") {
            if !replaced_host {
                out.push(host_line.clone());
                replaced_host = true;
            }
            continue;
        }
        if force_close && line.len() >= 11 && line[..11].eq_ignore_ascii_case(b"connection:") {
            if !replaced_conn {
                out.push(b"Connection: close".to_vec());
                replaced_conn = true;
            }
            continue;
        }
        out.push(line.to_vec());
    }
    if !replaced_host {
        out.insert(1, host_line);
    }
    if force_close && !replaced_conn {
        out.push(b"Connection: close".to_vec());
    }
    out.join(&b"\r\n"[..])
}

fn inspect_framing(header: &[u8]) -> BodyFraming {
    let lines = split_crlf(header);
    let mut has_upgrade = false;
    let mut has_transfer_encoding = false;
    let mut content_length: Option<u64> = None;
    let mut bad_content_length = false;

    for line in &lines[1..] {
        let Some(colon) = line.iter().position(|byte| *byte == b':') else {
            continue;
        };
        let name = &line[..colon];
        let value = trim_ascii_ws(&line[colon + 1..]);
        if (name.eq_ignore_ascii_case(b"upgrade") && !value.is_empty())
            || (name.eq_ignore_ascii_case(b"connection")
                && value
                    .split(|byte| *byte == b',')
                    .any(|token| trim_ascii_ws(token).eq_ignore_ascii_case(b"upgrade")))
        {
            has_upgrade = true;
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            has_transfer_encoding = true;
        } else if name.eq_ignore_ascii_case(b"content-length") {
            match std::str::from_utf8(value)
                .ok()
                .and_then(|text| text.parse::<u64>().ok())
            {
                Some(parsed) => match content_length {
                    None => content_length = Some(parsed),
                    Some(prev) if prev == parsed => {}
                    Some(_) => bad_content_length = true,
                },
                None => bad_content_length = true,
            }
        }
    }

    if has_upgrade {
        return BodyFraming::Upgrade;
    }
    if has_transfer_encoding || bad_content_length {
        return BodyFraming::ForceClose;
    }
    BodyFraming::Fixed(content_length.unwrap_or(0))
}

fn trim_ascii_ws(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t'))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !matches!(byte, b' ' | b'\t'))
        .map_or(start, |index| index + 1);
    &bytes[start..end]
}

fn split_crlf(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index + 1 < data.len() {
        if data[index] == b'\r' && data[index + 1] == b'\n' {
            out.push(&data[start..index]);
            index += 2;
            start = index;
        } else {
            index += 1;
        }
    }
    out.push(&data[start..]);
    out
}

fn has_http_method_prefix(data: &[u8]) -> bool {
    HTTP_METHOD_PREFIXES
        .iter()
        .any(|method| data.starts_with(method))
}

fn may_become_http_method(data: &[u8]) -> bool {
    if data.is_empty() || data.len() > b"OPTIONS ".len() {
        return false;
    }
    HTTP_METHOD_PREFIXES
        .iter()
        .any(|method| data.len() <= method.len() && method.starts_with(data))
}
