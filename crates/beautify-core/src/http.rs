//! Blocking HTTP client over Windows WinHTTP.
//!
//! Used by both online lyric providers (`beautify-media`) and release
//! checking/downloading (`beautify-update`). Using WinHTTP avoids pulling in a
//! third-party TLS/HTTP stack (`reqwest`, `hyper`, `rustls`/`native-tls`) and
//! inherits the Windows system proxy and certificate store directly.

use std::fs::File;
use std::io::Write;
use std::path::Path;
use windows::core::{w, PCWSTR};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpQueryOption, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_URL, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE,
};

/// Largest in-memory text response we buffer (`get` / `get_with_headers`).
const MAX_BODY: usize = 1024 * 1024;
const STREAM_CHUNK: usize = 64 * 1024;

/// A parsed absolute `http://` or `https://` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Url {
    pub fn parse(input: &str) -> Option<Url> {
        let (secure, rest) = input
            .strip_prefix("https://")
            .map(|rest| (true, rest))
            .or_else(|| input.strip_prefix("http://").map(|rest| (false, rest)))?;

        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        if authority.is_empty() {
            return None;
        }

        let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
            let close = after_open.find(']')?;
            let h = &after_open[..close];
            let tail = &after_open[close + 1..];
            let p = if let Some(port_str) = tail.strip_prefix(':') {
                port_str.parse().ok()?
            } else if tail.is_empty() {
                if secure {
                    443
                } else {
                    80
                }
            } else {
                return None;
            };
            (h, p)
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h, p.parse().ok()?),
                None => (authority, if secure { 443 } else { 80 }),
            }
        };
        if host.is_empty() {
            return None;
        }

        Some(Url {
            secure,
            host: host.to_string(),
            port,
            path: path.to_string(),
        })
    }
}

/// RAII wrapper so a WinHTTP handle can never leak on an early return.
struct Handle(*mut core::ffi::c_void);

impl Handle {
    fn get(&self) -> *mut core::ffi::c_void {
        self.0
    }

    fn is_null(&self) -> bool {
        self.0.is_null()
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

pub fn is_success_status(code: u32) -> bool {
    (200..300).contains(&code)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct OpenRequest {
    request: Handle,
    _connection: Handle,
    _session: Handle,
    status: u32,
}

fn send_request(
    url: &str,
    connect_and_resolve_ms: i32,
    transfer_timeout_ms: i32,
    headers: &[(&str, &str)],
) -> Result<OpenRequest, String> {
    let parsed = Url::parse(url).ok_or_else(|| format!("unsupported url: {url}"))?;
    let mut header_text = String::new();
    for (name, value) in headers {
        header_text.push_str(name);
        header_text.push_str(": ");
        header_text.push_str(value);
        header_text.push_str("\r\n");
    }
    let header_block: Vec<u16> = header_text.encode_utf16().collect();

    let host = wide(&parsed.host);
    let path = wide(&parsed.path);
    let agent = wide(concat!("WinBeautify/", env!("CARGO_PKG_VERSION")));

    unsafe {
        let session = Handle(WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ));
        if session.is_null() {
            return Err("WinHttpOpen failed".into());
        }
        let _ = WinHttpSetTimeouts(
            session.get(),
            connect_and_resolve_ms,
            connect_and_resolve_ms,
            transfer_timeout_ms,
            transfer_timeout_ms,
        );

        let connection = Handle(WinHttpConnect(
            session.get(),
            PCWSTR(host.as_ptr()),
            parsed.port,
            0,
        ));
        if connection.is_null() {
            return Err("WinHttpConnect failed".into());
        }

        let flags: WINHTTP_OPEN_REQUEST_FLAGS = if parsed.secure {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let request = Handle(WinHttpOpenRequest(
            connection.get(),
            w!("GET"),
            PCWSTR(path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        ));
        if request.is_null() {
            return Err("WinHttpOpenRequest failed".into());
        }

        let header_slice = (!header_block.is_empty()).then_some(header_block.as_slice());
        WinHttpSendRequest(request.get(), header_slice, None, 0, 0, 0)
            .map_err(|e| format!("WinHttpSendRequest: {e}"))?;
        WinHttpReceiveResponse(request.get(), std::ptr::null_mut())
            .map_err(|e| format!("WinHttpReceiveResponse: {e}"))?;

        let mut status: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        let mut index = 0u32;
        WinHttpQueryHeaders(
            request.get(),
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status as *mut u32).cast::<core::ffi::c_void>()),
            &mut status_len,
            &mut index,
        )
        .map_err(|e| format!("WinHttpQueryHeaders: {e}"))?;

        Ok(OpenRequest {
            _session: session,
            _connection: connection,
            request,
            status,
        })
    }
}

/// Blocking GET with no extra headers. Returns the body as UTF-8.
pub fn get(url: &str, timeout_ms: i32) -> Result<String, String> {
    get_with_headers(url, timeout_ms, &[])
}

/// Blocking GET returning the response body as UTF-8 (lossily decoded).
pub fn get_with_headers(
    url: &str,
    timeout_ms: i32,
    headers: &[(&str, &str)],
) -> Result<String, String> {
    let req = send_request(url, timeout_ms, timeout_ms, headers)?;
    if !is_success_status(req.status) {
        return Err(format!("HTTP {}", req.status));
    }

    let mut body: Vec<u8> = Vec::new();
    unsafe {
        loop {
            let mut available: u32 = 0;
            WinHttpQueryDataAvailable(req.request.get(), &mut available)
                .map_err(|e| format!("WinHttpQueryDataAvailable: {e}"))?;
            if available == 0 {
                break;
            }
            let take = (available as usize).min(MAX_BODY - body.len());
            if take == 0 {
                break;
            }
            let mut buf = vec![0u8; take];
            let mut read: u32 = 0;
            WinHttpReadData(
                req.request.get(),
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                take as u32,
                &mut read,
            )
            .map_err(|e| format!("WinHttpReadData: {e}"))?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&buf[..read as usize]);
        }
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Stream a binary download directly to `dest` without buffering the whole payload in RAM.
pub fn download_to_file(url: &str, timeout_ms: i32, dest: &Path) -> Result<(), String> {
    let req = send_request(url, 15_000, timeout_ms, &[])?;
    if !is_success_status(req.status) {
        return Err(format!("HTTP {}", req.status));
    }

    let mut file = File::create(dest).map_err(|e| format!("无法写入 {}: {e}", dest.display()))?;
    let mut buf = vec![0u8; STREAM_CHUNK];
    unsafe {
        loop {
            let mut available: u32 = 0;
            WinHttpQueryDataAvailable(req.request.get(), &mut available)
                .map_err(|e| format!("WinHttpQueryDataAvailable: {e}"))?;
            if available == 0 {
                break;
            }
            let take = (available as usize).min(buf.len());
            let mut read: u32 = 0;
            WinHttpReadData(
                req.request.get(),
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                take as u32,
                &mut read,
            )
            .map_err(|e| format!("WinHttpReadData: {e}"))?;
            if read == 0 {
                break;
            }
            file.write_all(&buf[..read as usize])
                .map_err(|e| format!("写入 {} 失败: {e}", dest.display()))?;
        }
    }
    file.flush()
        .map_err(|e| format!("刷新 {} 失败: {e}", dest.display()))?;
    Ok(())
}

/// Follow redirects for `url` and return `(http_status, final_url)` without downloading the body.
pub fn resolve_redirect_location(url: &str, timeout_ms: i32) -> Result<(u32, String), String> {
    let req = send_request(url, timeout_ms, timeout_ms, &[])?;
    let mut bytes_len: u32 = 0;
    unsafe {
        let _ = WinHttpQueryOption(req.request.get(), WINHTTP_OPTION_URL, None, &mut bytes_len);
    }
    if bytes_len == 0 {
        return Ok((req.status, url.to_string()));
    }
    let mut wide_buf = vec![0u16; (bytes_len as usize).div_ceil(2)];
    unsafe {
        WinHttpQueryOption(
            req.request.get(),
            WINHTTP_OPTION_URL,
            Some(wide_buf.as_mut_ptr().cast()),
            &mut bytes_len,
        )
        .map_err(|e| format!("WinHttpQueryOption(URL): {e}"))?;
    }
    let end = wide_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(wide_buf.len());
    let final_url = String::from_utf16_lossy(&wide_buf[..end]);
    Ok((req.status, final_url))
}

/// Percent-encode a query parameter value.
pub fn encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The URL to fetch for a track, expanding the configured template.
pub fn build_lyric_url(template: &str, title: &str, artist: &str, album: &str) -> Option<String> {
    if template.trim().is_empty() {
        return None;
    }
    Some(
        template
            .replace("{title}", &encode_component(title))
            .replace("{artist}", &encode_component(artist))
            .replace("{album}", &encode_component(album)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_https_urls() {
        let u = Url::parse("https://example.com/api/lrc?a=1").unwrap();
        assert!(u.secure);
        assert_eq!(u.host, "example.com");
        assert_eq!(u.port, 443);
        assert_eq!(u.path, "/api/lrc?a=1");
    }

    #[test]
    fn parses_http_with_explicit_port_and_missing_path() {
        let u = Url::parse("http://localhost:8080").unwrap();
        assert!(!u.secure);
        assert_eq!(u.host, "localhost");
        assert_eq!(u.port, 8080);
        assert_eq!(u.path, "/");
    }

    #[test]
    fn parses_ipv6_urls_with_and_without_port() {
        let u = Url::parse("http://[::1]:8080/a").unwrap();
        assert!(!u.secure);
        assert_eq!(u.host, "::1");
        assert_eq!(u.port, 8080);
        assert_eq!(u.path, "/a");

        let v = Url::parse("https://[2001:db8::1]/b").unwrap();
        assert!(v.secure);
        assert_eq!(v.host, "2001:db8::1");
        assert_eq!(v.port, 443);
        assert_eq!(v.path, "/b");
    }

    #[test]
    fn rejects_non_http_and_malformed_urls() {
        assert!(Url::parse("ftp://example.com").is_none());
        assert!(Url::parse("http://").is_none());
        assert!(Url::parse("http://host:notaport/x").is_none());
    }

    #[test]
    fn success_status_only_accepts_2xx() {
        assert!(is_success_status(200));
        assert!(is_success_status(204));
        assert!(!is_success_status(302));
        assert!(!is_success_status(404));
        assert!(!is_success_status(500));
    }

    #[test]
    fn encodes_non_ascii_and_reserved_characters() {
        assert_eq!(
            encode_component("晴天 周杰伦"),
            "%E6%99%B4%E5%A4%A9%20%E5%91%A8%E6%9D%B0%E4%BC%A6"
        );
        assert_eq!(encode_component("a-b_c.d~e"), "a-b_c.d~e");
    }

    #[test]
    fn skips_empty_template() {
        assert!(build_lyric_url("   ", "t", "a", "").is_none());
        assert_eq!(
            build_lyric_url("https://x/{title}/{artist}/{album}", "hi!", "a b", ""),
            Some("https://x/hi%21/a%20b/".into())
        );
    }
}
