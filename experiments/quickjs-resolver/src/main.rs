use reqwest::{Client, Method};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

type HttpCb = extern "C" fn(
    req_json: *const c_char,
    out_buf: *mut *mut c_char,
    out_len: *mut usize,
) -> c_int;

extern "C" {
    fn auralis_js_run_module(path: *const c_char, cb: HttpCb) -> c_int;
    fn malloc(size: usize) -> *mut std::ffi::c_void;
}

/// Hosts the JS resolver is allowed to reach through native HTTP fetch.
const HTTP_FETCH_ALLOWED_HOSTS: &[&str] = &[
    "www.youtube.com",
    "music.youtube.com",
    "youtubei.googleapis.com",
    "i.ytimg.com",
    "jnn-pa.googleapis.com",
    "www.google.com",
];

/// Subdomain-suffix hosts (`<anything>.suffix`).
const HTTP_FETCH_ALLOWED_SUFFIXES: &[&str] = &[
    "googlevideo.com",
    "ytimg.com",
    "youtube.com",
    "google.com",
    "googleapis.com",
];

/// Check whether `host` is on the native-fetch egress allowlist
/// (dot-boundary suffix match; case-insensitive; trailing dot tolerated).
fn host_is_allowed_egress(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if HTTP_FETCH_ALLOWED_HOSTS.contains(&host.as_str()) {
        return true;
    }
    HTTP_FETCH_ALLOWED_SUFFIXES.iter().any(|suffix| {
        host.len() > suffix.len()
            && host.ends_with(suffix)
            && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
    })
}

/// Reject hosts that are literal private/loopback/link-local IP addresses
/// (cloud metadata endpoints, internal services, localhost).
fn ensure_not_private_ip_host(host: &str) -> Result<(), String> {
    use std::net::IpAddr;

    let is_private_v4 = |ip: std::net::Ipv4Addr| {
        ip.is_loopback()
            || ip.is_private()
            || ip.is_link_local()
            || ip.is_unspecified()
            || ip.is_broadcast()
    };

    let stripped = host.trim().trim_start_matches('[').trim_end_matches(']');
    let Ok(ip) = stripped.parse::<IpAddr>() else {
        return Ok(());
    };

    let blocked = match ip {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                is_private_v4(v4)
            } else {
                let seg = v6.segments();
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (seg[0] & 0xfe00) == 0xfc00
                    || (seg[0] & 0xffc0) == 0xfe80
            }
        }
    };

    if blocked {
        Err(format!(
            "Blocked request to private/reserved address '{host}'"
        ))
    } else {
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct HttpFetchRequest {
    url: String,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    headers: Option<HashMap<String, String>>,
    #[serde(default)]
    body: Option<String>,
}

#[derive(Debug, Serialize)]
struct HttpFetchResponse {
    ok: bool,
    status: u16,
    status_text: String,
    headers: HashMap<String, String>,
    body: String,
}

struct BridgeState {
    handle: tokio::runtime::Handle,
    client: Client,
}

static BRIDGE: OnceLock<BridgeState> = OnceLock::new();

fn build_async_client() -> Client {
    let mut b = Client::builder()
        .use_rustls_tls()
        .user_agent("Mozilla/5.0 (Linux; Android 14; Pixel 8 Build/UD1A.230803.041) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Mobile Safari/537.36")
        .timeout(Duration::from_secs(30));
    if let Ok(pem_path) = std::env::var("SSL_CERT_FILE") {
        if let Ok(pem) = std::fs::read(&pem_path) {
            if let Ok(cert) = reqwest::Certificate::from_pem(&pem) {
                b = b.add_root_certificate(cert);
            }
        }
    }
    b.build().expect("failed to build async reqwest client")
}

fn write_out(s: &str, out_buf: *mut *mut c_char, out_len: *mut usize) {
    let bytes = s.as_bytes();
    unsafe {
        let ptr = malloc(bytes.len()) as *mut u8;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        *out_buf = ptr as *mut c_char;
        *out_len = bytes.len();
    }
}

async fn perform_http_fetch_async(client: &Client, req: HttpFetchRequest) -> Result<HttpFetchResponse, String> {
    let url = reqwest::Url::parse(&req.url)
        .map_err(|e| format!("Invalid URL '{}': {e}", req.url))?;
    if url.scheme() != "https" {
        return Err(format!("Only HTTPS URLs are permitted (got '{}')", url.scheme()));
    }
    let host = url.host_str().unwrap_or_default();
    if host.is_empty() {
        return Err("URL has no host".to_string());
    }
    if !host_is_allowed_egress(host) {
        return Err(format!("Host '{host}' is not on the native fetch allowlist"));
    }
    ensure_not_private_ip_host(host)?;

    let method = match req
        .method
        .as_deref()
        .unwrap_or("GET")
        .to_uppercase()
        .as_str()
    {
        "POST" => Method::POST,
        "PUT" => Method::PUT,
        "DELETE" => Method::DELETE,
        "HEAD" => Method::HEAD,
        "OPTIONS" => Method::OPTIONS,
        _ => Method::GET,
    };

    let mut builder = client.request(method, url);
    if let Some(headers) = req.headers {
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("accept-encoding") || k.eq_ignore_ascii_case("host") {
                continue;
            }
            builder = builder.header(k, v);
        }
    }
    if let Some(body) = req.body {
        if !body.is_empty() {
            builder = builder.body(body);
        }
    }

    let resp = builder.send().await.map_err(|e| format!("reqwest error: {e}"))?;
    let status = resp.status();
    let mut headers = HashMap::new();
    for (k, v) in resp.headers() {
        if let Ok(val) = v.to_str() {
            headers.insert(k.to_string(), val.to_string());
        }
    }
    let body = resp
        .text()
        .await
        .map_err(|e| format!("Failed reading response body: {e}"))?;

    Ok(HttpFetchResponse {
        ok: true,
        status: status.as_u16(),
        status_text: status.canonical_reason().unwrap_or("").to_string(),
        headers,
        body,
    })
}

extern "C" fn rust_http_fetch(
    req_json: *const c_char,
    out_buf: *mut *mut c_char,
    out_len: *mut usize,
) -> c_int {
    let raw = unsafe { CStr::from_ptr(req_json) }.to_string_lossy();
    let req: HttpFetchRequest = match serde_json::from_str(&raw) {
        Ok(r) => r,
        Err(e) => {
            let payload = serde_json::json!({ "ok": false, "error": format!("Invalid request JSON: {e}") });
            write_out(&payload.to_string(), out_buf, out_len);
            return 0;
        }
    };

    let state = BRIDGE.get().expect("BRIDGE initialized before JS execution");
    match state.handle.block_on(perform_http_fetch_async(&state.client, req)) {
        Ok(resp) => {
            let json = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string());
            write_out(&json, out_buf, out_len);
            0
        }
        Err(err) => {
            let payload = serde_json::json!({ "ok": false, "error": err });
            write_out(&payload.to_string(), out_buf, out_len);
            0
        }
    }
}

#[tokio::main]
async fn main() {
    let _ = BRIDGE.set(BridgeState {
        handle: tokio::runtime::Handle::current(),
        client: build_async_client(),
    });

    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "experiments/quickjs-resolver/test_innertube.mjs".to_string());

    let t0 = Instant::now();
    // Run QuickJS-ng completely off Tokio worker threads.
    let rc = tokio::task::spawn_blocking(move || {
        let c_path = CString::new(path).expect("valid C path");
        unsafe { auralis_js_run_module(c_path.as_ptr(), rust_http_fetch) }
    })
    .await
    .expect("QuickJS worker panicked");
    let dt = t0.elapsed();

    println!(
        "[TOKIO+REQWEST+QJS HOST] exit_code={} total_elapsed_ms={:.2}",
        rc,
        dt.as_secs_f64() * 1000.0
    );
    std::process::exit(rc);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_accepts_youtube_and_rejects_spoofs() {
        assert!(host_is_allowed_egress("www.youtube.com"));
        assert!(host_is_allowed_egress("WWW.YOUTUBE.COM."));
        assert!(host_is_allowed_egress("rr3---sn-abc.googlevideo.com"));
        assert!(host_is_allowed_egress("youtubei.googleapis.com"));
        assert!(!host_is_allowed_egress("evil-youtube.com"));
        assert!(!host_is_allowed_egress("youtube.com.evil.org"));
        assert!(!host_is_allowed_egress("example.com"));
    }

    #[test]
    fn private_ip_guard_blocks_reserved_addresses() {
        assert!(ensure_not_private_ip_host("127.0.0.1").is_err());
        assert!(ensure_not_private_ip_host("10.0.0.1").is_err());
        assert!(ensure_not_private_ip_host("169.254.169.254").is_err());
        assert!(ensure_not_private_ip_host("[::1]").is_err());
        assert!(ensure_not_private_ip_host("[::ffff:127.0.0.1]").is_err());
        assert!(ensure_not_private_ip_host("www.youtube.com").is_ok());
    }
}
