use crate::mesh::{StorageMesh, VfsError};
use desksplice_protocol::{FileKind, StorageAttr};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
static NEXT_LOCK_ID: AtomicU64 = AtomicU64::new(1);

pub struct WebDavServer {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl WebDavServer {
    pub async fn start(mesh: StorageMesh) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        info!("embedded WebDAV server listening on http://{addr}/");
        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let mesh_clone = mesh.clone();
                        tokio::spawn(async move {
                            if let Err(err) = handle_connection(stream, mesh_clone).await {
                                debug!("webdav connection closed: {err}");
                            }
                        });
                    }
                    Err(err) => {
                        warn!("webdav accept error: {err}");
                        break;
                    }
                }
            }
        });
        // Yield once so the accept task moves out of the caller's LIFO slot.
        tokio::task::yield_now().await;
        Ok(Self { addr, task })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    pub fn stop(self) {
        self.task.abort();
    }
}

impl Drop for WebDavServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn handle_connection(stream: TcpStream, mesh: StorageMesh) -> Result<(), std::io::Error> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::with_capacity(64 * 1024, read_half);

    loop {
        let Some(req) = read_http_request(&mut reader, &mut write_half).await? else {
            break;
        };
        let keep_alive = !req
            .headers
            .get("connection")
            .map(|v| v.eq_ignore_ascii_case("close"))
            .unwrap_or(false);

        let resp = dispatch_request(&mesh, &req).await;
        write_http_response(&mut write_half, &resp, keep_alive).await?;
        if !keep_alive {
            break;
        }
    }
    Ok(())
}

async fn read_http_request<R: AsyncBufReadExt + AsyncReadExt + Unpin>(
    reader: &mut R,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
) -> Result<Option<HttpRequest>, std::io::Error> {
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line).await?;
    if n == 0 {
        return Ok(None);
    }
    let line = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_uppercase();
    let raw_target = parts.next().unwrap_or("/");
    if method.is_empty() {
        return Ok(None);
    }

    let mut headers = HashMap::new();
    let mut header_bytes = request_line.len();
    loop {
        let mut hline = String::new();
        let read = reader.read_line(&mut hline).await?;
        if read == 0 {
            return Ok(None);
        }
        header_bytes += read;
        if header_bytes > MAX_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "headers too large",
            ));
        }
        let trimmed = hline.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    // Handle Expect: 100-continue (Windows WebClient sends this before PUT bodies).
    if headers
        .get("expect")
        .map(|v| v.to_ascii_lowercase().contains("100-continue"))
        .unwrap_or(false)
    {
        writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
        writer.flush().await?;
    }

    let mut body = Vec::new();
    let is_chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);

    if is_chunked {
        loop {
            let mut size_line = String::new();
            if reader.read_line(&mut size_line).await? == 0 {
                break;
            }
            let size_hex = size_line.trim().split(';').next().unwrap_or("0");
            let chunk_len = usize::from_str_radix(size_hex, 16).unwrap_or(0);
            if chunk_len == 0 {
                let mut crlf = String::new();
                let _ = reader.read_line(&mut crlf).await;
                break;
            }
            if body.len() + chunk_len > MAX_BODY_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "chunked body too large",
                ));
            }
            let start = body.len();
            body.resize(start + chunk_len, 0);
            reader.read_exact(&mut body[start..]).await?;
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf).await;
        }
    } else if let Some(len_str) = headers.get("content-length")
        && let Ok(len) = len_str.parse::<usize>()
        && len > 0
    {
        if len > MAX_BODY_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "body too large",
            ));
        }
        body.resize(len, 0);
        reader.read_exact(&mut body).await?;
    }

    let path_only = raw_target.split('?').next().unwrap_or("/");
    let decoded_path = percent_decode(path_only);

    Ok(Some(HttpRequest {
        method,
        path: decoded_path,
        headers,
        body,
    }))
}

struct HttpResponse {
    status: u16,
    reason: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    override_content_length: Option<u64>,
}

impl HttpResponse {
    fn simple(status: u16, reason: &'static str) -> Self {
        Self {
            status,
            reason,
            headers: Vec::new(),
            body: Vec::new(),
            override_content_length: None,
        }
    }

    fn with_content_length(mut self, len: u64) -> Self {
        self.override_content_length = Some(len);
        self
    }

    fn with_header(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }

    fn with_body(mut self, content_type: &str, body: Vec<u8>) -> Self {
        self.headers
            .push(("Content-Type".into(), content_type.into()));
        self.body = body;
        self
    }
}

async fn write_http_response(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    resp: &HttpResponse,
    keep_alive: bool,
) -> Result<(), std::io::Error> {
    let content_len = resp
        .override_content_length
        .unwrap_or(resp.body.len() as u64);
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: {}\r\n",
        resp.status,
        resp.reason,
        content_len,
        if keep_alive { "keep-alive" } else { "close" }
    );
    for (k, v) in &resp.headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes()).await?;
    if !resp.body.is_empty() {
        writer.write_all(&resp.body).await?;
    }
    writer.flush().await?;
    Ok(())
}

async fn dispatch_request(mesh: &StorageMesh, req: &HttpRequest) -> HttpResponse {
    match req.method.as_str() {
        "OPTIONS" => HttpResponse::simple(200, "OK")
            .with_header("DAV", "1, 2")
            .with_header("MS-Author-Via", "DAV")
            .with_header(
                "Allow",
                "OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, LOCK, UNLOCK",
            ),
        "PROPFIND" => handle_propfind(mesh, req).await,
        "PROPPATCH" => handle_proppatch(req),
        "HEAD" => handle_get_or_head(mesh, req, true).await,
        "GET" => handle_get_or_head(mesh, req, false).await,
        "PUT" => handle_put(mesh, req).await,
        "MKCOL" => match mesh.mkdir(&req.path).await {
            Ok(_) => HttpResponse::simple(201, "Created"),
            Err(e) => vfs_err_response(e),
        },
        "DELETE" => match mesh.remove(&req.path, true).await {
            Ok(()) => HttpResponse::simple(204, "No Content"),
            Err(e) => vfs_err_response(e),
        },
        "MOVE" => handle_move(mesh, req).await,
        "COPY" => handle_copy(mesh, req).await,
        "LOCK" => handle_lock(req),
        "UNLOCK" => HttpResponse::simple(204, "No Content"),
        _ => HttpResponse::simple(405, "Method Not Allowed"),
    }
}

async fn handle_propfind(mesh: &StorageMesh, req: &HttpRequest) -> HttpResponse {
    let depth = req
        .headers
        .get("depth")
        .map(|s| s.as_str())
        .unwrap_or("1");
    let attr = match mesh.stat(&req.path).await {
        Ok(a) => a,
        Err(e) => return vfs_err_response(e),
    };

    let mut xml = String::from(r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:">"#);
    let base_clean = req.path.trim_matches('/');
    let base_href = format_href(base_clean, attr.kind == FileKind::Directory);
    let base_name = if base_clean.is_empty() {
        "DeskSplice"
    } else {
        base_clean.rsplit('/').next().unwrap_or("DeskSplice")
    };
    append_prop_response(&mut xml, &base_href, base_name, &attr);

    if depth != "0" && attr.kind == FileKind::Directory {
        match mesh.readdir(&req.path).await {
            Ok(entries) => {
                for entry in entries {
                    let child_rel = if base_clean.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{base_clean}/{}", entry.name)
                    };
                    let href = format_href(&child_rel, entry.attr.kind == FileKind::Directory);
                    append_prop_response(&mut xml, &href, &entry.name, &entry.attr);
                }
            }
            Err(e) => return vfs_err_response(e),
        }
    }

    xml.push_str("</D:multistatus>");
    HttpResponse::simple(207, "Multi-Status")
        .with_body("application/xml; charset=utf-8", xml.into_bytes())
}

fn handle_proppatch(req: &HttpRequest) -> HttpResponse {
    let href = format_href(req.path.trim_matches('/'), false);
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:"><D:response><D:href>{href}</D:href><D:propstat><D:prop/><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"#
    );
    HttpResponse::simple(207, "Multi-Status")
        .with_body("application/xml; charset=utf-8", xml.into_bytes())
}

async fn handle_get_or_head(mesh: &StorageMesh, req: &HttpRequest, head_only: bool) -> HttpResponse {
    let attr = match mesh.stat(&req.path).await {
        Ok(a) => a,
        Err(e) => return vfs_err_response(e),
    };
    if attr.kind == FileKind::Directory {
        return HttpResponse::simple(200, "OK")
            .with_header("Last-Modified", format_http_date(attr.modified_ms))
            .with_header("ETag", format_etag(&attr));
    }

    let total_size = attr.size;
    if head_only {
        return HttpResponse::simple(200, "OK")
            .with_content_length(total_size)
            .with_header("Accept-Ranges", "bytes")
            .with_header("Last-Modified", format_http_date(attr.modified_ms))
            .with_header("ETag", format_etag(&attr))
            .with_header("Content-Type", "application/octet-stream");
    }

    // Handle HTTP Range requests (used for seeking/partial reads).
    if let Some(range_hdr) = req.headers.get("range")
        && let Some((start, end)) = parse_byte_range(range_hdr, total_size)
    {
        let to_read = (end - start + 1) as u32;
        match mesh.read(&req.path, start, to_read).await {
            Ok((data, _)) => {
                let actual_end = start + data.len().saturating_sub(1) as u64;
                return HttpResponse::simple(206, "Partial Content")
                    .with_header("Accept-Ranges", "bytes")
                    .with_header(
                        "Content-Range",
                        format!("bytes {start}-{actual_end}/{total_size}"),
                    )
                    .with_header("Last-Modified", format_http_date(attr.modified_ms))
                    .with_header("ETag", format_etag(&attr))
                    .with_body("application/octet-stream", data);
            }
            Err(e) => return vfs_err_response(e),
        }
    }

    match mesh.read_all(&req.path).await {
        Ok(data) => HttpResponse::simple(200, "OK")
            .with_header("Accept-Ranges", "bytes")
            .with_header("Last-Modified", format_http_date(attr.modified_ms))
            .with_header("ETag", format_etag(&attr))
            .with_body("application/octet-stream", data),
        Err(e) => vfs_err_response(e),
    }
}

async fn handle_put(mesh: &StorageMesh, req: &HttpRequest) -> HttpResponse {
    let existed = mesh.stat(&req.path).await.is_ok();
    match mesh.write(&req.path, 0, &req.body, true).await {
        Ok((_, attr)) => {
            let (status, reason) = if existed {
                (204, "No Content")
            } else {
                (201, "Created")
            };
            HttpResponse::simple(status, reason).with_header("ETag", format_etag(&attr))
        }
        Err(e) => vfs_err_response(e),
    }
}

async fn handle_move(mesh: &StorageMesh, req: &HttpRequest) -> HttpResponse {
    let Some(dst_path) = extract_destination_path(req) else {
        return HttpResponse::simple(400, "Bad Request");
    };
    let overwrite = req
        .headers
        .get("overwrite")
        .map(|v| !v.eq_ignore_ascii_case("F"))
        .unwrap_or(true);
    let existed = mesh.stat(&dst_path).await.is_ok();
    match mesh.rename(&req.path, &dst_path, overwrite).await {
        Ok(()) => {
            if existed {
                HttpResponse::simple(204, "No Content")
            } else {
                HttpResponse::simple(201, "Created")
            }
        }
        Err(e) => vfs_err_response(e),
    }
}

async fn handle_copy(mesh: &StorageMesh, req: &HttpRequest) -> HttpResponse {
    let Some(dst_path) = extract_destination_path(req) else {
        return HttpResponse::simple(400, "Bad Request");
    };
    match mesh.read_all(&req.path).await {
        Ok(bytes) => match mesh.write(&dst_path, 0, &bytes, true).await {
            Ok(_) => HttpResponse::simple(201, "Created"),
            Err(e) => vfs_err_response(e),
        },
        Err(e) => vfs_err_response(e),
    }
}

fn handle_lock(req: &HttpRequest) -> HttpResponse {
    let id = NEXT_LOCK_ID.fetch_add(1, Ordering::Relaxed);
    let token = format!("opaquelocktoken:desksplice-{id}");
    let href = format_href(req.path.trim_matches('/'), false);
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><D:prop xmlns:D="DAV:"><D:lockdiscovery><D:activelock><D:locktype><D:write/></D:locktype><D:lockscope><D:exclusive/></D:lockscope><D:depth>0</D:depth><D:timeout>Second-3600</D:timeout><D:locktoken><D:href>{token}</D:href></D:locktoken><D:lockroot><D:href>{href}</D:href></D:lockroot></D:activelock></D:lockdiscovery></D:prop>"#
    );
    HttpResponse::simple(200, "OK")
        .with_header("Lock-Token", format!("<{token}>"))
        .with_body("application/xml; charset=utf-8", xml.into_bytes())
}

fn extract_destination_path(req: &HttpRequest) -> Option<String> {
    let raw = req.headers.get("destination")?;
    let path_part = if let Some(idx) = raw.find("://") {
        let after_scheme = &raw[idx + 3..];
        match after_scheme.find('/') {
            Some(slash) => &after_scheme[slash..],
            None => "/",
        }
    } else {
        raw.as_str()
    };
    Some(percent_decode(path_part.split('?').next().unwrap_or("/")))
}

fn append_prop_response(xml: &mut String, href: &str, display_name: &str, attr: &StorageAttr) {
    let is_dir = attr.kind == FileKind::Directory;
    let res_type = if is_dir {
        "<D:resourcetype><D:collection/></D:resourcetype>"
    } else {
        "<D:resourcetype/>"
    };
    let len_tag = if is_dir {
        String::new()
    } else {
        format!("<D:getcontentlength>{}</D:getcontentlength>", attr.size)
    };
    let last_mod = format_http_date(attr.modified_ms);
    let created = format_iso_date(attr.created_ms);
    let etag = format_etag(attr);
    let escaped_name = xml_escape(display_name);
    xml.push_str(&format!(
        "<D:response><D:href>{href}</D:href><D:propstat><D:prop>\
        <D:displayname>{escaped_name}</D:displayname>{res_type}{len_tag}\
        <D:getlastmodified>{last_mod}</D:getlastmodified>\
        <D:creationdate>{created}</D:creationdate>\
        <D:getetag>{etag}</D:getetag>\
        </D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
    ));
}

fn vfs_err_response(err: VfsError) -> HttpResponse {
    match err {
        VfsError::NotFound(_) => HttpResponse::simple(404, "Not Found"),
        VfsError::AlreadyExists(_) => HttpResponse::simple(405, "Method Not Allowed"),
        VfsError::PermissionDenied(_) | VfsError::ReadOnly(_) => {
            HttpResponse::simple(403, "Forbidden")
        }
        VfsError::NotDirectory(_) | VfsError::IsDirectory(_) | VfsError::NotEmpty(_) => {
            HttpResponse::simple(409, "Conflict")
        }
        VfsError::InvalidPath(_) => HttpResponse::simple(400, "Bad Request"),
        VfsError::Io(_) => HttpResponse::simple(500, "Internal Server Error"),
    }
}

fn format_etag(attr: &StorageAttr) -> String {
    format!("\"{:x}-{:x}\"", attr.size, attr.modified_ms)
}

fn format_href(clean_rel: &str, is_dir: bool) -> String {
    if clean_rel.is_empty() {
        return "/".to_string();
    }
    let encoded: Vec<String> = clean_rel.split('/').map(percent_encode_segment).collect();
    if is_dir {
        format!("/{}/", encoded.join("/"))
    } else {
        format!("/{}", encoded.join("/"))
    }
}

fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn parse_byte_range(hdr: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = hdr.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (s, e) = first.split_once('-')?;
    if s.is_empty() {
        let suffix: u64 = e.parse().ok()?;
        let start = total.saturating_sub(suffix);
        Some((start, total - 1))
    } else {
        let start: u64 = s.parse().ok()?;
        if start >= total {
            return None;
        }
        let end = if e.is_empty() {
            total - 1
        } else {
            e.parse::<u64>().ok()?.min(total - 1)
        };
        if start <= end {
            Some((start, end))
        } else {
            None
        }
    }
}

fn format_http_date(ms: u64) -> String {
    let secs = (UNIX_EPOCH + Duration::from_millis(ms))
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, m, d, hh, mm, ss, wd) = unix_secs_to_ymd_hms(secs);
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        DAYS[wd as usize % 7],
        d,
        MONTHS[(m.saturating_sub(1) as usize).min(11)],
        y,
        hh,
        mm,
        ss
    )
}

fn format_iso_date(ms: u64) -> String {
    let secs = ms / 1000;
    let (y, m, d, hh, mm, ss, _) = unix_secs_to_ymd_hms(secs);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// Civil date conversion from Unix seconds (Howard Hinnant algorithm, zero dependencies).
fn unix_secs_to_ymd_hms(secs: u64) -> (i64, u32, u32, u32, u32, u32, u64) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = (rem / 3600) as u32;
    let mm = ((rem % 3600) / 60) as u32;
    let ss = (rem % 60) as u32;
    let wd = (secs / 86_400) % 7; // 1970-01-01 was Thursday

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d, hh, mm, ss, wd)
}
