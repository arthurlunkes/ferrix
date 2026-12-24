use axum::body::{Body, Bytes};
use axum::http::{
    header, HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Uri, Version,
};
use bytes::{Buf, BytesMut};
use http_body::Body as _;
use http_body_util::BodyExt;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

use crate::http::ProxyEngine;

const MAX_HEAD: usize = 64 * 1024;
const MAX_HEADERS: usize = 100;
const COALESCE_LIMIT: usize = 32 * 1024;

#[derive(Debug, Clone)]
pub struct SendFile {
    pub path: PathBuf,
    pub offset: u64,
    pub len: u64,
}

pub const SENDFILE_MIN: u64 = 32 * 1024;

pub(crate) type Span = (usize, usize, usize, usize);

pub struct Settings {
    pub header_timeout: Duration,
    pub keepalive_timeout: Duration,
    pub keepalive_requests: u32,
    pub keepalive_time: Duration,
}

pub enum Outcome {
    Done,
    Handoff(TcpStream, Bytes),
}

pub async fn serve(
    mut tcp: TcpStream,
    addr: SocketAddr,
    engine: &ProxyEngine,
    port: u16,
    settings: &Settings,
) -> Outcome {
    let mut buf = BytesMut::new();
    let mut out: Vec<u8> = Vec::new();
    let mut first = true;
    let limits = Limits::from(engine);
    let mut served: u32 = 0;
    let mut spans_buf: Vec<Span> = Vec::new();
    let opened = std::time::Instant::now();

    loop {
        if buf.is_empty() {
            if buf.capacity() > 0 {
                buf = BytesMut::new();
            }
            stash_out(&mut out);
        }
        let wait = if first && buf.is_empty() {
            settings.header_timeout
        } else if buf.is_empty() {
            settings.keepalive_timeout
        } else {
            settings.header_timeout
        };
        let head = match read_head(
            &mut tcp,
            &mut buf,
            wait,
            engine,
            port,
            &limits,
            &mut spans_buf,
        )
        .await
        {
            Ok(Some(h)) => h,
            Ok(None) => return Outcome::Done,
            Err(HeadError::Http09(uri)) => {
                let mut req = Request::new(Body::empty());
                *req.uri_mut() = uri;
                *req.version_mut() = Version::HTTP_09;
                let resp = Box::pin(engine.handle_request(port, false, addr, req)).await;
                if let Ok(body) = resp.into_body().collect().await {
                    let _ = tcp.write_all(&body.to_bytes()).await;
                }
                let _ = tcp.shutdown().await;
                return Outcome::Done;
            }
            Err(HeadError::Bad(status)) => {
                let cfg = engine.store.config();
                if crate::http::access_log::enabled(&cfg) {
                    let first = buf[..].split(|b: &u8| *b == b'\n').next().unwrap_or(&[]);
                    let line = String::from_utf8_lossy(first).trim_end().to_string();
                    crate::http::access_log::rejected(&cfg, addr.ip(), &line, status.as_u16());
                }
                let _ = write_error(&mut tcp, status, cfg.http.server_tokens).await;
                return Outcome::Done;
            }
            Err(HeadError::Handoff) => return Outcome::Handoff(tcp, buf.freeze()),
        };
        first = false;
        crate::event::clock::touch();
        if out.capacity() == 0 {
            out = OUT_BUF.with(|b| std::mem::take(&mut *b.borrow_mut()));
        }

        if head.needs_hyper {
            let mut prefix = BytesMut::with_capacity(head.raw.len() + buf.len());
            prefix.extend_from_slice(&head.raw);
            prefix.extend_from_slice(&buf);
            return Outcome::Handoff(tcp, prefix.freeze());
        }

        served += 1;
        let _busy = crate::event::drain::begin();
        let keep_alive = head.keep_alive
            && (settings.keepalive_requests == 0 || served < settings.keepalive_requests)
            && !crate::event::drain::draining()
            && (settings.keepalive_time.is_zero() || opened.elapsed() < settings.keepalive_time);
        let is_head = head.method == Method::HEAD;
        let http10 = head.version == Version::HTTP_10;

        if let Some(route) = head.raw_route {
            let path = head
                .uri
                .path_and_query()
                .map(|pq| pq.as_str())
                .unwrap_or("/");
            let kept = Box::pin(engine.raw_proxy(
                route,
                &head.raw,
                &spans_buf,
                &head.method,
                path,
                addr,
                &mut tcp,
                &mut out,
                keep_alive,
                http10,
            ))
            .await;
            if !matches!(kept, Ok(true)) {
                let _ = tcp.shutdown().await;
                return Outcome::Done;
            }
            continue;
        }

        let mut req = Request::new(Body::empty());
        *req.method_mut() = head.method;
        *req.uri_mut() = head.uri;
        *req.version_mut() = head.version;
        *req.headers_mut() = head.headers;

        let resp = Box::pin(engine.handle_request(port, false, addr, req)).await;
        if write_response(&mut tcp, &mut out, resp, is_head, http10, keep_alive)
            .await
            .is_err()
            || !keep_alive
        {
            let _ = tcp.shutdown().await;
            return Outcome::Done;
        }
    }
}

const OUT_KEEP: usize = 64 * 1024;

thread_local! {
    static OUT_BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn stash_out(out: &mut Vec<u8>) {
    if out.capacity() == 0 {
        return;
    }
    let mut spare = std::mem::take(out);
    spare.clear();
    if spare.capacity() <= OUT_KEEP {
        OUT_BUF.with(|b| {
            let mut slot = b.borrow_mut();
            if slot.capacity() < spare.capacity() {
                *slot = spare;
            }
        });
    }
}

struct Head {
    method: Method,
    uri: Uri,
    version: Version,
    headers: HeaderMap,
    keep_alive: bool,
    needs_hyper: bool,
    raw: Bytes,
    raw_route: Option<crate::http::raw_proxy::RawRoute>,
}

enum HeadError {
    Bad(StatusCode),
    Handoff,
    Http09(Uri),
}

struct Limits {
    cfg: std::sync::Arc<crate::config::FerrixConfig>,
}

impl Limits {
    #[cfg(test)]
    fn test() -> Self {
        Self {
            cfg: std::sync::Arc::new(crate::config::FerrixConfig::default()),
        }
    }

    fn from(engine: &ProxyEngine) -> Self {
        Self {
            cfg: engine.store.config(),
        }
    }

    fn max_line(&self) -> usize {
        self.cfg.http.max_header_line_bytes.max(256)
    }
}

fn first_line_has_version(buf: &[u8]) -> bool {
    let end = buf.iter().position(|&b| b == b'\n').unwrap_or(buf.len());
    buf[..end].windows(5).any(|w| w == b"HTTP/")
}

fn http09_target(buf: &[u8]) -> Option<Option<Uri>> {
    let end = buf.iter().position(|&b| b == b'\n')?;
    let line = buf[..end].strip_suffix(b"\r").unwrap_or(&buf[..end]);
    let mut parts = line.split(|&b| b == b' ').filter(|p| !p.is_empty());
    let (Some(m), Some(path), None) = (parts.next(), parts.next(), parts.next()) else {
        return Some(None);
    };
    if m != b"GET" || !path.starts_with(b"/") {
        return Some(None);
    }
    Some(Uri::try_from(path).ok())
}

async fn read_head(
    tcp: &mut TcpStream,
    buf: &mut BytesMut,
    wait: Duration,
    engine: &ProxyEngine,
    port: u16,
    limits: &Limits,
    spans_out: &mut Vec<Span>,
) -> Result<Option<Head>, HeadError> {
    let deadline = crate::event::clock::mono_ms() + wait.as_millis() as u64;
    loop {
        if !buf.is_empty() {
            if buf.starts_with(b"PRI * HTTP/2.0")
                || (buf.len() < 14 && b"PRI * HTTP/2.0".starts_with(&buf[..]))
            {
                if buf.len() >= 14 {
                    return Err(HeadError::Handoff);
                }
            } else if let Some(head) = parse(
                buf,
                limits,
                |host, path| engine.raw_route(port, host, path),
                spans_out,
            )? {
                return Ok(Some(head));
            } else if let Some(target) = http09_target(buf) {
                if !first_line_has_version(buf) {
                    return Err(match target {
                        Some(uri) => HeadError::Http09(uri),
                        None => HeadError::Bad(StatusCode::BAD_REQUEST),
                    });
                }
            }
            if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                if nl > limits.max_line() {
                    return Err(HeadError::Bad(StatusCode::URI_TOO_LONG));
                }
            } else if buf.len() > limits.max_line() {
                return Err(HeadError::Bad(StatusCode::URI_TOO_LONG));
            }
        }
        if buf.len() >= MAX_HEAD {
            return Err(HeadError::Bad(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE));
        }
        if buf.is_empty() {
            match crate::event::clock::timeout_at_ms(deadline, tcp.readable()).await {
                Ok(Ok(())) => {}
                _ => return Ok(None),
            }
        }
        buf.reserve(2 * 1024);
        let read = crate::event::clock::timeout_at_ms(deadline, tcp.read_buf(buf)).await;
        match read {
            Ok(Ok(0)) | Ok(Err(_)) => return Ok(None),
            Ok(Ok(_)) => {}
            Err(_) => return Ok(None),
        }
    }
}

fn parse(
    buf: &mut BytesMut,
    limits: &Limits,
    raw_route: impl FnOnce(&str, &str) -> Option<crate::http::raw_proxy::RawRoute>,
    spans_out: &mut Vec<Span>,
) -> Result<Option<Head>, HeadError> {
    let mut spans = [std::mem::MaybeUninit::<(usize, usize, usize, usize)>::uninit(); MAX_HEADERS];
    let (len, method, path, minor, count) = {
        let mut headers = [std::mem::MaybeUninit::<httparse::Header<'_>>::uninit(); MAX_HEADERS];
        let mut req = httparse::Request::new(&mut []);
        let base = buf.as_ptr() as usize;
        let mut cfg = httparse::ParserConfig::default();
        cfg.ignore_invalid_headers_in_requests(limits.cfg.http.ignore_invalid_headers);
        let len = match cfg.parse_request_with_uninit_headers(&mut req, buf, &mut headers) {
            Ok(httparse::Status::Complete(n)) => n,
            Ok(httparse::Status::Partial) => return Ok(None),
            Err(_) if !first_line_has_version(buf) => return Ok(None),
            Err(httparse::Error::TooManyHeaders) => {
                return Err(HeadError::Bad(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE))
            }
            Err(_) => return Err(HeadError::Bad(StatusCode::BAD_REQUEST)),
        };
        let max_line = limits.max_line();
        let mut count = 0;
        for h in req.headers.iter() {
            if h.name.len() + h.value.len() + 2 > max_line {
                return Err(HeadError::Bad(StatusCode::BAD_REQUEST));
            }
            let n = h.name.as_ptr() as usize - base;
            let v = h.value.as_ptr() as usize - base;
            spans[count].write((n, n + h.name.len(), v, v + h.value.len()));
            count += 1;
        }
        let mbytes = req.method.unwrap_or("").as_bytes();
        if !crate::http::request_check::method_token_ok(mbytes) {
            return Err(HeadError::Bad(StatusCode::BAD_REQUEST));
        }
        let method =
            Method::from_bytes(mbytes).map_err(|_| HeadError::Bad(StatusCode::BAD_REQUEST))?;
        if !crate::http::request_check::method_allowed(&limits.cfg.http, &method) {
            return Err(HeadError::Bad(StatusCode::METHOD_NOT_ALLOWED));
        }

        let path = req.path.unwrap_or("/");
        let p = path.as_ptr() as usize - base;
        (
            len,
            method,
            (p, p + path.len()),
            req.version.unwrap_or(1),
            count,
        )
    };

    let raw = buf.split_to(len).freeze();
    let uri = Uri::from_maybe_shared(raw.slice(path.0..path.1))
        .map_err(|_| HeadError::Bad(StatusCode::BAD_REQUEST))?;

    let mut keep_alive = minor == 1;
    let mut needs_hyper = false;
    let mut host: &[u8] = b"";
    let mut hosts = 0;
    let mut content_length: Option<&[u8]> = None;
    let mut has_te = false;
    let mut underscore = false;
    for span in &spans[..count] {
        let (ns, ne, vs, ve) = unsafe { span.assume_init() };
        let name = &raw[ns..ne];
        let value = &raw[vs..ve];
        underscore |= name.contains(&b'_');
        if name.eq_ignore_ascii_case(b"content-length") {
            if content_length.is_some_and(|c| c != value)
                || std::str::from_utf8(value)
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .is_none()
            {
                return Err(HeadError::Bad(StatusCode::BAD_REQUEST));
            }
            content_length = Some(value);
            if value != b"0" {
                needs_hyper = true;
            }
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            has_te = true;
            needs_hyper = true;
        } else if name.eq_ignore_ascii_case(b"upgrade") || name.eq_ignore_ascii_case(b"expect") {
            needs_hyper = true;
        } else if name.eq_ignore_ascii_case(b"connection") {
            for token in std::str::from_utf8(value)
                .unwrap_or("")
                .split(',')
                .map(str::trim)
            {
                if token.eq_ignore_ascii_case("close") {
                    keep_alive = false;
                } else if token.eq_ignore_ascii_case("keep-alive") {
                    keep_alive = true;
                } else if token.eq_ignore_ascii_case("upgrade") {
                    needs_hyper = true;
                }
            }
        } else if name.eq_ignore_ascii_case(b"host") {
            host = value;
            hosts += 1;
        }
    }
    if hosts > 1 || (hosts == 0 && minor == 1) || (has_te && content_length.is_some()) {
        return Err(HeadError::Bad(StatusCode::BAD_REQUEST));
    }

    if method == Method::CONNECT {
        needs_hyper = true;
    }
    let raw_route = if needs_hyper
        || method == Method::HEAD
        || (underscore && !limits.cfg.http.underscores_in_headers)
    {
        None
    } else {
        raw_route(std::str::from_utf8(host).unwrap_or(""), uri.path())
    };

    let mut headers = HeaderMap::new();
    if raw_route.is_some() {
        spans_out.clear();
        spans_out.extend(spans[..count].iter().map(|s| unsafe { s.assume_init() }));
    } else {
        headers.reserve(count);
        for span in &spans[..count] {
            let (ns, ne, vs, ve) = unsafe { span.assume_init() };
            let name = HeaderName::from_bytes(&raw[ns..ne])
                .map_err(|_| HeadError::Bad(StatusCode::BAD_REQUEST))?;
            let value = HeaderValue::from_maybe_shared(raw.slice(vs..ve))
                .map_err(|_| HeadError::Bad(StatusCode::BAD_REQUEST))?;
            headers.append(name, value);
        }
    }

    Ok(Some(Head {
        method,
        uri,
        version: if minor == 0 {
            Version::HTTP_10
        } else {
            Version::HTTP_11
        },
        headers,
        keep_alive,
        needs_hyper,
        raw,
        raw_route,
    }))
}

fn push_u64(out: &mut Vec<u8>, n: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    let mut n = n;
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[i..]);
}

#[derive(Clone, Copy)]
pub(super) enum Framing {
    Length(u64),
    Chunked,
    None,
}

fn encode_head(
    out: &mut Vec<u8>,
    status: StatusCode,
    headers: &HeaderMap,
    framing: Framing,
    keep_alive: bool,
) {
    out.extend_from_slice(b"HTTP/1.1 ");
    out.extend_from_slice(status.as_str().as_bytes());
    out.push(b' ');
    out.extend_from_slice(status.canonical_reason().unwrap_or("").as_bytes());
    out.extend_from_slice(b"\r\n");
    for (name, value) in headers {
        if name == header::CONTENT_LENGTH
            || name == header::TRANSFER_ENCODING
            || name == header::CONNECTION
        {
            continue;
        }
        out.extend_from_slice(name.as_str().as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if !headers.contains_key(header::DATE) {
        out.extend_from_slice(b"date: ");
        out.extend_from_slice(crate::event::clock::http_date().as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    finish_head(out, framing, keep_alive);
}

pub(super) fn finish_head(out: &mut Vec<u8>, framing: Framing, keep_alive: bool) {
    match framing {
        Framing::Length(n) => {
            out.extend_from_slice(b"content-length: ");
            push_u64(out, n);
            out.extend_from_slice(b"\r\n");
        }
        Framing::Chunked => out.extend_from_slice(b"transfer-encoding: chunked\r\n"),
        Framing::None => {}
    }
    if !keep_alive {
        out.extend_from_slice(b"connection: close\r\n");
    }
    out.extend_from_slice(b"\r\n");
}

async fn write_chunk(tcp: &mut TcpStream, out: &mut Vec<u8>, data: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    out.clear();
    let _ = write!(out, "{:x}\r\n", data.len());
    if data.len() <= COALESCE_LIMIT {
        out.extend_from_slice(data);
        out.extend_from_slice(b"\r\n");
        return tcp.write_all(out).await;
    }
    tcp.write_all(out).await?;
    tcp.write_all(data).await?;
    tcp.write_all(b"\r\n").await
}

pub(super) async fn write_body<B>(
    tcp: &mut TcpStream,
    out: &mut Vec<u8>,
    mut body: B,
    framing: Framing,
) -> io::Result<()>
where
    B: http_body::Body<Data = Bytes> + Unpin,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    match framing {
        Framing::Length(len) if len as usize <= COALESCE_LIMIT => {
            while let Some(frame) = body.frame().await {
                if let Ok(data) = frame.map_err(io::Error::other)?.into_data() {
                    out.extend_from_slice(&data);
                }
            }
            tcp.write_all(out).await
        }
        Framing::Chunked => {
            tcp.write_all(out).await?;
            while let Some(frame) = body.frame().await {
                let Ok(data) = frame.map_err(io::Error::other)?.into_data() else {
                    continue;
                };
                if data.is_empty() {
                    continue;
                }
                write_chunk(tcp, out, &data).await?;
            }
            tcp.write_all(b"0\r\n\r\n").await
        }
        Framing::Length(_) | Framing::None => {
            tcp.write_all(out).await?;
            while let Some(frame) = body.frame().await {
                if let Ok(data) = frame.map_err(io::Error::other)?.into_data() {
                    tcp.write_all(&data).await?;
                }
            }
            Ok(())
        }
    }
}

fn bodiless(status: StatusCode) -> bool {
    status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
}

pub(super) async fn write_response(
    tcp: &mut TcpStream,
    out: &mut Vec<u8>,
    resp: axum::response::Response,
    is_head: bool,
    http10: bool,
    keep_alive: bool,
) -> io::Result<()> {
    let (parts, mut body) = resp.into_parts();
    let status = parts.status;
    out.clear();

    if bodiless(status) {
        encode_head(out, status, &parts.headers, Framing::None, keep_alive);
        return tcp.write_all(out).await;
    }

    let declared = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());

    if is_head {
        let framing = match declared.or(body.size_hint().exact()) {
            Some(n) => Framing::Length(n),
            None => Framing::None,
        };
        encode_head(out, status, &parts.headers, framing, keep_alive);
        return tcp.write_all(out).await;
    }

    if let Some(sf) = parts.extensions.get::<SendFile>() {
        encode_head(
            out,
            status,
            &parts.headers,
            Framing::Length(sf.len),
            keep_alive,
        );
        set_cork(tcp, true);
        let sent = async {
            tcp.write_all(out).await?;
            sendfile(tcp, sf).await
        }
        .await;
        set_cork(tcp, false);
        return sent;
    }

    match body.size_hint().exact() {
        Some(len) => {
            encode_head(
                out,
                status,
                &parts.headers,
                Framing::Length(len),
                keep_alive,
            );
            if len as usize <= COALESCE_LIMIT {
                while let Some(frame) = body.frame().await {
                    if let Ok(data) = frame.map_err(io::Error::other)?.into_data() {
                        out.extend_from_slice(&data);
                    }
                }
                return tcp.write_all(out).await;
            }
            tcp.write_all(out).await?;
            while let Some(frame) = body.frame().await {
                if let Ok(data) = frame.map_err(io::Error::other)?.into_data() {
                    tcp.write_all(&data).await?;
                }
            }
            Ok(())
        }
        None if http10 => {
            encode_head(out, status, &parts.headers, Framing::None, false);
            tcp.write_all(out).await?;
            while let Some(frame) = body.frame().await {
                if let Ok(data) = frame.map_err(io::Error::other)?.into_data() {
                    tcp.write_all(&data).await?;
                }
            }
            Err(io::Error::other("close after HTTP/1.0 body"))
        }
        None => {
            encode_head(out, status, &parts.headers, Framing::Chunked, keep_alive);
            tcp.write_all(out).await?;
            while let Some(frame) = body.frame().await {
                let Ok(data) = frame.map_err(io::Error::other)?.into_data() else {
                    continue;
                };
                if data.is_empty() {
                    continue;
                }
                write_chunk(tcp, out, &data).await?;
            }
            tcp.write_all(b"0\r\n\r\n").await
        }
    }
}

async fn write_error(
    tcp: &mut TcpStream,
    status: StatusCode,
    server_tokens: bool,
) -> io::Result<()> {
    let page = crate::http::filters::default_pages::render(status, None, server_tokens);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    let mut out = Vec::with_capacity(page.len() + 128);
    encode_head(
        &mut out,
        status,
        &headers,
        Framing::Length(page.len() as u64),
        false,
    );
    out.extend_from_slice(page.as_bytes());
    tcp.write_all(&out).await
}

#[cfg(target_os = "linux")]
fn set_cork(tcp: &TcpStream, on: bool) {
    use std::os::fd::AsRawFd;
    let v: libc::c_int = on as libc::c_int;
    unsafe {
        libc::setsockopt(
            tcp.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_CORK,
            &v as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn set_cork(_tcp: &TcpStream, _on: bool) {}

#[cfg(target_os = "linux")]
async fn sendfile(tcp: &mut TcpStream, sf: &SendFile) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let file = std::fs::File::open(&sf.path)?;
    let mut offset = sf.offset as libc::off_t;
    let end = (sf.offset + sf.len) as libc::off_t;
    while offset < end {
        let want = (end - offset).min(1 << 30) as usize;
        let res = tcp.try_io(tokio::io::Interest::WRITABLE, || {
            let n = unsafe { libc::sendfile(tcp.as_raw_fd(), file.as_raw_fd(), &mut offset, want) };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        });
        match res {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "file shrank while being sent",
                ))
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => tcp.writable().await?,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
async fn sendfile(tcp: &mut TcpStream, sf: &SendFile) -> io::Result<()> {
    use tokio::io::AsyncSeekExt;
    let mut file = tokio::fs::File::open(&sf.path).await?;
    file.seek(std::io::SeekFrom::Start(sf.offset)).await?;
    let mut limited = file.take(sf.len);
    tokio::io::copy(&mut limited, tcp).await?;
    Ok(())
}

pub struct Rewind {
    prefix: Bytes,
    inner: TcpStream,
}

impl Rewind {
    pub fn new(inner: TcpStream, prefix: Bytes) -> Self {
        Self { prefix, inner }
    }
}

impl AsyncRead for Rewind {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.prefix.is_empty() {
            let n = self.prefix.len().min(buf.remaining());
            buf.put_slice(&self.prefix[..n]);
            self.prefix.advance(n);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Rewind {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(s: &str) -> Result<Option<Head>, HeadError> {
        let mut buf = BytesMut::from(s.as_bytes());
        parse(&mut buf, &Limits::test(), |_, _| None, &mut Vec::new())
    }

    #[test]
    fn simple_get_stays_on_the_fast_path() {
        let Ok(Some(h)) = parse_str("GET /a?b=1 HTTP/1.1\r\nHost: x\r\n\r\n") else {
            panic!("should parse");
        };
        assert_eq!(h.method, Method::GET);
        assert_eq!(h.uri, "/a?b=1");
        assert_eq!(h.headers["host"], "x");
        assert!(h.keep_alive && !h.needs_hyper);
    }

    #[test]
    fn bodies_and_upgrades_go_to_hyper() {
        for req in [
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
            "PUT / HTTP/1.1\r\nHost: x\r\nExpect: 100-continue\r\nContent-Length: 9\r\n\r\n",
        ] {
            let Ok(Some(h)) = parse_str(req) else {
                panic!("{req}")
            };
            assert!(h.needs_hyper, "{req}");
        }
    }

    #[test]
    fn ambiguous_requests_are_rejected_like_nginx() {
        for req in [
            "GET / HTTP/1.1\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 3\r\nContent-Length: 4\r\n\r\n",
            "get / HTTP/1.1\r\nHost: a\r\n\r\n",
        ] {
            assert!(
                matches!(parse_str(req), Err(HeadError::Bad(StatusCode::BAD_REQUEST))),
                "{req}"
            );
        }
        assert!(matches!(
            parse_str("TRACE / HTTP/1.1\r\nHost: a\r\n\r\n"),
            Err(HeadError::Bad(StatusCode::METHOD_NOT_ALLOWED))
        ));
        let Ok(Some(h)) = parse_str("GET / HTTP/1.1\r\nHost: a\r\nNoColonHere\r\nX: 1\r\n\r\n")
        else {
            panic!("invalid header lines are skipped")
        };
        assert_eq!(h.headers["x"], "1");
        let big = format!(
            "GET / HTTP/1.1\r\nHost: a\r\nX-Big: {}\r\n\r\n",
            "a".repeat(9000)
        );
        assert!(matches!(
            parse_str(&big),
            Err(HeadError::Bad(StatusCode::BAD_REQUEST))
        ));
        assert!(matches!(
            http09_target(b"GET /index.html\r\n"),
            Some(Some(_))
        ));
        assert!(matches!(http09_target(b"POST /x\r\n"), Some(None)));
    }

    #[test]
    fn http10_closes_unless_asked_to_keep_alive() {
        let Ok(Some(h)) = parse_str("GET / HTTP/1.0\r\n\r\n") else {
            panic!()
        };
        assert!(!h.keep_alive);
        let Ok(Some(h)) = parse_str("GET / HTTP/1.0\r\nConnection: keep-alive\r\n\r\n") else {
            panic!()
        };
        assert!(h.keep_alive);
    }

    #[test]
    fn partial_and_malformed_heads() {
        assert!(matches!(parse_str("GET / HTTP/1.1\r\nHost:"), Ok(None)));
        assert!(matches!(parse_str("GARBAGE\r\n\r\n"), Ok(None)));
        assert!(matches!(http09_target(b"GARBAGE\r\n\r\n"), Some(None)));
    }

    #[test]
    fn head_encoding() {
        let mut out = Vec::new();
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        h.insert(header::CONTENT_LENGTH, HeaderValue::from_static("999"));
        encode_head(&mut out, StatusCode::OK, &h, Framing::Length(5), true);
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(s.contains("content-length: 5\r\n") && !s.contains("999"));
        assert!(s.contains("date: ") && s.ends_with("\r\n\r\n"));
    }
}

#[cfg(test)]
mod footprint {
    use std::sync::Arc;

    #[tokio::test]
    async fn idle_connections_stay_small() {
        let store = Arc::new(crate::config::store::ConfigStore::new(
            Default::default(),
            "x",
        ));
        let engine = crate::http::ProxyEngine::new(
            store,
            crate::metrics::MetricsCollector::new(0),
            Arc::new(crate::health::HealthChecker::new()),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = tokio::net::TcpStream::connect(l.local_addr().unwrap())
            .await
            .unwrap();
        let settings = super::Settings {
            header_timeout: std::time::Duration::ZERO,
            keepalive_timeout: std::time::Duration::ZERO,
            keepalive_requests: 0,
            keepalive_time: std::time::Duration::ZERO,
        };
        let addr = "127.0.0.1:1".parse().unwrap();
        let fut = super::serve(tcp, addr, &engine, 1, &settings);
        let conn = std::mem::size_of_val(&fut);
        assert!(conn < 4096, "connection future grew to {} bytes", conn);

        let req = axum::http::Request::new(axum::body::Body::empty());
        let hr = engine.handle_request(1, false, addr, req);
        let per_request = std::mem::size_of_val(&hr);
        let limit = if cfg!(windows) { 8448 } else { 8192 };
        assert!(
            per_request < limit,
            "request future grew to {} bytes",
            per_request
        );
    }
}
