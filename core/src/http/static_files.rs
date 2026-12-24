use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, HeaderValue, Response, StatusCode};
use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::OnceCell;
use tracing::warn;

use crate::config::{CompressionAlgorithm, CompressionConfig, StaticCacheConfig};
use crate::http::filters::compress;
use crate::http::fs_path;

const REVALIDATE_AFTER: Duration = Duration::from_secs(1);

struct CachedFile {
    body: Bytes,
    meta: FileMeta,
    full_headers: HeaderMap,

    file_path: PathBuf,

    checked_at: AtomicU64,

    variants: [OnceCell<Option<Bytes>>; 3],
}

#[derive(Clone)]
struct FileMeta {
    content_type: HeaderValue,
    len: u64,
    modified: Option<SystemTime>,
    etag: HeaderValue,
    last_modified: Option<HeaderValue>,
}

impl FileMeta {
    fn new(path: &Path, metadata: &std::fs::Metadata, types: &MimeTypes<'_>) -> Self {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        let custom = ext
            .as_deref()
            .and_then(|e| types.map.and_then(|m| m.get(e)));
        let content_type = match custom {
            Some(t) => HeaderValue::from_str(t).ok(),
            None => mime_guess::from_path(path)
                .first()
                .and_then(|m| HeaderValue::from_str(m.as_ref()).ok()),
        }
        .or_else(|| types.default.and_then(|d| HeaderValue::from_str(d).ok()))
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));
        let modified = metadata.modified().ok();
        let mtime = modified
            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let etag = HeaderValue::from_str(&format!("\"{:x}-{:x}\"", mtime, metadata.len()))
            .unwrap_or(HeaderValue::from_static("\"0\""));
        let last_modified = modified.and_then(|m| {
            let dt: chrono::DateTime<chrono::Utc> = m.into();
            HeaderValue::from_str(&dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string()).ok()
        });
        Self {
            content_type,
            len: metadata.len(),
            modified,
            etag,
            last_modified,
        }
    }

    fn mtime_secs(&self) -> Option<i64> {
        self.modified
            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
    }

    fn apply(&self, h: &mut HeaderMap) {
        h.insert(header::CONTENT_TYPE, self.content_type.clone());
        h.insert(header::ETAG, self.etag.clone());
        if let Some(lm) = &self.last_modified {
            h.insert(header::LAST_MODIFIED, lm.clone());
        }
        h.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=3600"),
        );
    }
}

#[derive(Default)]
struct FileCache {
    entries: crate::fasthash::FastMap<String, Arc<CachedFile>>,
    total_bytes: u64,
}

thread_local! {
    static KEY: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

static CACHE: LazyLock<RwLock<FileCache>> = LazyLock::new(|| RwLock::new(FileCache::default()));

pub struct StaticRequest<'a> {
    pub headers: &'a HeaderMap,
    pub encoding: Option<(CompressionAlgorithm, &'a CompressionConfig)>,
    pub cache: &'a StaticCacheConfig,
    pub types: MimeTypes<'a>,
    pub opts: StaticOpts,
}

#[derive(Clone, Copy)]
pub struct StaticOpts {
    pub etag: bool,
    pub if_modified_since: crate::config::IfModifiedSince,
    pub max_ranges: Option<usize>,
}

impl Default for StaticOpts {
    fn default() -> Self {
        Self {
            etag: true,
            if_modified_since: crate::config::IfModifiedSince::Before,
            max_ranges: None,
        }
    }
}

impl StaticOpts {
    pub fn from_http(http: &crate::config::HttpConfig) -> Self {
        Self {
            etag: http.etag,
            if_modified_since: http.if_modified_since,
            max_ranges: http.max_ranges,
        }
    }

    fn finish(&self, mut resp: Response<Body>) -> Response<Body> {
        if !self.etag {
            resp.headers_mut().remove(header::ETAG);
        }
        resp
    }
}

#[derive(Default, Clone, Copy)]
pub struct MimeTypes<'a> {
    pub map: Option<&'a HashMap<String, String>>,
    pub default: Option<&'a str>,
}

pub struct StaticFileServer;

impl StaticFileServer {
    pub async fn serve_file(
        root_dir: &str,
        path: &str,
        try_files: Option<&str>,
        req: &StaticRequest<'_>,
    ) -> Result<Response<Body>, StatusCode> {
        Self::serve_file_inner(root_dir, path, try_files, req)
            .await
            .map(|r| req.opts.finish(r))
    }

    async fn serve_file_inner(
        root_dir: &str,
        path: &str,
        try_files: Option<&str>,
        req: &StaticRequest<'_>,
    ) -> Result<Response<Body>, StatusCode> {
        let hit = KEY.with(|k| {
            let mut k = k.borrow_mut();
            k.clear();
            k.push_str(root_dir);
            k.push('\0');
            k.push_str(path);
            k.push('\0');
            k.push_str(try_files.unwrap_or(""));
            CACHE
                .read()
                .ok()
                .and_then(|c| c.entries.get(k.as_str()).cloned())
        });
        let key = || format!("{}\0{}\0{}", root_dir, path, try_files.unwrap_or(""));
        if let Some(entry) = hit {
            let age = crate::event::clock::mono_ms()
                .saturating_sub(entry.checked_at.load(Ordering::Relaxed));
            let fresh = age < REVALIDATE_AFTER.as_millis() as u64;
            if fresh || still_same_file(&entry).await {
                return Ok(respond_cached(&entry, req).await);
            }
            if let Ok(mut c) = CACHE.write() {
                if let Some(old) = c.entries.remove(&key()) {
                    c.total_bytes -= old.meta.len;
                }
            }
        }

        let (root, file, tries) = (
            root_dir.to_string(),
            path.to_string(),
            try_files.map(str::to_string),
        );
        let (map, default) = (
            req.types.map.cloned(),
            req.types.default.map(str::to_string),
        );
        let max_file = req.cache.max_file_bytes;
        let loaded = tokio::task::spawn_blocking(move || {
            if !file.is_empty()
                && !file.ends_with('/')
                && fs_path::join(Path::new(&root), &file).is_some_and(|p| p.is_dir())
            {
                return Err(StatusCode::MOVED_PERMANENTLY);
            }
            let types = MimeTypes {
                map: map.as_ref(),
                default: default.as_deref(),
            };
            load_file(&root, &file, tries.as_deref(), max_file, &types)
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;

        match loaded {
            Loaded::Cacheable(entry) => {
                let entry: Arc<CachedFile> = Arc::from(entry);
                if let Ok(mut c) = CACHE.write() {
                    if c.total_bytes + entry.meta.len <= req.cache.max_total_bytes {
                        c.total_bytes += entry.meta.len;
                        if let Some(old) = c.entries.insert(key(), entry.clone()) {
                            c.total_bytes -= old.meta.len;
                        }
                    }
                }
                Ok(respond_cached(&entry, req).await)
            }
            Loaded::Large(path, meta) => respond_large(path, meta, req).await,
        }
    }
}

enum Loaded {
    Cacheable(Box<CachedFile>),
    Large(PathBuf, FileMeta),
}

enum Conditional {
    NotModified,
    Proceed,
}

fn check_conditional(meta: &FileMeta, headers: &HeaderMap, opts: &StaticOpts) -> Conditional {
    use crate::config::IfModifiedSince;
    if let Some(inm) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .filter(|_| opts.etag)
    {
        let ours = meta.etag.to_str().unwrap_or("");
        let matches = inm
            .split(',')
            .map(str::trim)
            .any(|t| t == "*" || t.trim_start_matches("W/") == ours.trim_start_matches("W/"));
        return if matches {
            Conditional::NotModified
        } else {
            Conditional::Proceed
        };
    }
    if let (Some(ims), Some(mtime)) = (
        headers
            .get(header::IF_MODIFIED_SINCE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_http_date),
        meta.mtime_secs(),
    ) {
        let hit = match opts.if_modified_since {
            IfModifiedSince::Off => false,
            IfModifiedSince::Exact => mtime == ims,
            IfModifiedSince::Before => mtime <= ims,
        };
        if hit {
            return Conditional::NotModified;
        }
    }
    Conditional::Proceed
}

fn parse_http_date(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc2822(s.trim())
        .ok()
        .map(|d| d.timestamp())
}

fn not_modified(meta: &FileMeta) -> Response<Body> {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::NOT_MODIFIED;
    let h = resp.headers_mut();
    h.insert(header::ETAG, meta.etag.clone());
    if let Some(lm) = &meta.last_modified {
        h.insert(header::LAST_MODIFIED, lm.clone());
    }
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    resp
}

enum RangeReq {
    None,
    Satisfiable(u64, u64),
    Multi(Vec<(u64, u64)>),
    Unsatisfiable,
}

const MAX_RANGES: usize = 64;
const BOUNDARY: &str = "00000000000000000001";

fn one_range(spec: &str, len: u64) -> Option<Option<(u64, u64)>> {
    let (start, end) = spec.trim().split_once('-')?;
    let r = match (start.trim(), end.trim()) {
        ("", "") => return None,
        ("", suffix) => match suffix.parse::<u64>().ok()? {
            0 => return Some(None),
            n => (len.saturating_sub(n), len.saturating_sub(1)),
        },
        (s, e) => {
            let s = s.parse::<u64>().ok()?;
            let e = if e.is_empty() {
                len.saturating_sub(1)
            } else {
                e.parse::<u64>().ok()?.min(len.saturating_sub(1))
            };
            (s, e)
        }
    };
    if len == 0 || r.0 >= len || r.0 > r.1 {
        return Some(None);
    }
    Some(Some(r))
}

fn multipart_head(meta: &FileMeta, s: u64, e: u64) -> String {
    format!(
        "\r\n--{BOUNDARY}\r\nContent-Type: {}\r\nContent-Range: bytes {s}-{e}/{}\r\n\r\n",
        meta.content_type
            .to_str()
            .unwrap_or("application/octet-stream"),
        meta.len
    )
}

fn multipart_tail() -> String {
    format!("\r\n--{BOUNDARY}--\r\n")
}

fn multipart_response(meta: &FileMeta, body: Body, total: u64) -> Response<Body> {
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
    let h = resp.headers_mut();
    meta.apply(h);
    if let Ok(v) = HeaderValue::from_str(&format!("multipart/byteranges; boundary={BOUNDARY}")) {
        h.insert(header::CONTENT_TYPE, v);
    }
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(total));
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    resp
}

fn multipart_len(meta: &FileMeta, ranges: &[(u64, u64)]) -> u64 {
    ranges
        .iter()
        .map(|&(s, e)| multipart_head(meta, s, e).len() as u64 + (e - s + 1))
        .sum::<u64>()
        + multipart_tail().len() as u64
}

fn parse_range(headers: &HeaderMap, meta: &FileMeta, opts: &StaticOpts) -> RangeReq {
    if opts.max_ranges == Some(0) {
        return RangeReq::None;
    }
    let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) else {
        return RangeReq::None;
    };
    if let Some(if_range) = headers.get(header::IF_RANGE).and_then(|v| v.to_str().ok()) {
        let etag_ok = if_range == meta.etag.to_str().unwrap_or("");
        let date_ok = meta
            .last_modified
            .as_ref()
            .is_some_and(|lm| lm.to_str().ok() == Some(if_range));
        if !etag_ok && !date_ok {
            return RangeReq::None;
        }
    }
    let Some(spec) = range.trim().strip_prefix("bytes=") else {
        return RangeReq::None;
    };
    let len = meta.len;
    let mut ranges = Vec::new();
    for part in spec.split(',') {
        match one_range(part, len) {
            None => return RangeReq::None,
            Some(Some(r)) => ranges.push(r),
            Some(None) => {}
        }
        if ranges.len() > opts.max_ranges.unwrap_or(MAX_RANGES).min(MAX_RANGES) {
            return RangeReq::None;
        }
    }
    match ranges.len() {
        0 => RangeReq::Unsatisfiable,
        1 => RangeReq::Satisfiable(ranges[0].0, ranges[0].1),
        _ => RangeReq::Multi(ranges),
    }
}

fn unsatisfiable(meta: &FileMeta) -> Response<Body> {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
    if let Ok(v) = HeaderValue::from_str(&format!("bytes */{}", meta.len)) {
        resp.headers_mut().insert(header::CONTENT_RANGE, v);
    }
    resp
}

fn partial(meta: &FileMeta, start: u64, end: u64, body: Body) -> Response<Body> {
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
    let h = resp.headers_mut();
    meta.apply(h);
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(end - start + 1));
    if let Ok(v) = HeaderValue::from_str(&format!("bytes {}-{}/{}", start, end, meta.len)) {
        h.insert(header::CONTENT_RANGE, v);
    }
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    resp
}

fn variant_index(algo: CompressionAlgorithm) -> usize {
    match algo {
        CompressionAlgorithm::Zstd => 0,
        CompressionAlgorithm::Br => 1,
        CompressionAlgorithm::Gzip => 2,
    }
}

async fn respond_cached(entry: &CachedFile, req: &StaticRequest<'_>) -> Response<Body> {
    let meta = &entry.meta;
    if let Conditional::NotModified = check_conditional(meta, req.headers, &req.opts) {
        return not_modified(meta);
    }
    match parse_range(req.headers, meta, &req.opts) {
        RangeReq::Satisfiable(s, e) => {
            let body = Body::from(entry.body.slice(s as usize..=e as usize));
            let mut resp = partial(meta, s, e, body);
            mark_sendfile(&mut resp, &entry.file_path, s, e - s + 1);
            return resp;
        }
        RangeReq::Multi(ranges) => {
            let mut out = Vec::with_capacity(multipart_len(meta, &ranges) as usize);
            for &(s, e) in &ranges {
                out.extend_from_slice(multipart_head(meta, s, e).as_bytes());
                out.extend_from_slice(&entry.body[s as usize..=e as usize]);
            }
            out.extend_from_slice(multipart_tail().as_bytes());
            let total = out.len() as u64;
            return multipart_response(meta, Body::from(out), total);
        }
        RangeReq::Unsatisfiable => return unsatisfiable(meta),
        RangeReq::None => {}
    }

    if let Some((algo, cfg)) = req.encoding {
        if meta.len >= cfg.min_length && compress::type_matches(Some(&meta.content_type), cfg) {
            let variant = entry.variants[variant_index(algo)]
                .get_or_init(|| async {
                    let data = entry.body.clone();
                    compress::compress_bytes(data, algo, cfg)
                        .await
                        .ok()
                        .filter(|c| (c.len() as u64) < meta.len)
                })
                .await;
            if let Some(bytes) = variant {
                let mut resp = Response::new(Body::from(bytes.clone()));
                let h = resp.headers_mut();
                meta.apply(h);
                h.insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
                compress::mark_encoded(h, algo);
                return resp;
            }
        }
    }

    let mut resp = Response::new(Body::from(entry.body.clone()));
    *resp.headers_mut() = entry.full_headers.clone();
    mark_sendfile(&mut resp, &entry.file_path, 0, meta.len);
    resp
}

fn mark_sendfile(resp: &mut Response<Body>, path: &Path, offset: u64, len: u64) {
    if len >= crate::http::server::SENDFILE_MIN {
        resp.extensions_mut().insert(crate::http::server::SendFile {
            path: path.to_path_buf(),
            offset,
            len,
        });
    }
}

async fn respond_large(
    path: PathBuf,
    meta: FileMeta,
    req: &StaticRequest<'_>,
) -> Result<Response<Body>, StatusCode> {
    if let Conditional::NotModified = check_conditional(&meta, req.headers, &req.opts) {
        return Ok(not_modified(&meta));
    }
    let mut file = std::fs::File::open(&path)
        .map(tokio::fs::File::from_std)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match parse_range(req.headers, &meta, &req.opts) {
        RangeReq::Satisfiable(s, e) => {
            file.seek(SeekFrom::Start(s))
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let stream =
                tokio_util::io::ReaderStream::with_capacity(file.take(e - s + 1), 64 * 1024);
            Ok(partial(&meta, s, e, Body::from_stream(stream)))
        }
        RangeReq::Multi(ranges) if multipart_len(&meta, &ranges) > 16 << 20 => {
            let (s, e) = ranges[0];
            file.seek(SeekFrom::Start(s))
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let stream =
                tokio_util::io::ReaderStream::with_capacity(file.take(e - s + 1), 64 * 1024);
            Ok(partial(&meta, s, e, Body::from_stream(stream)))
        }
        RangeReq::Multi(ranges) => {
            let total = multipart_len(&meta, &ranges);
            let mut out = Vec::with_capacity(total.min(8 << 20) as usize);
            for &(s, e) in &ranges {
                out.extend_from_slice(multipart_head(&meta, s, e).as_bytes());
                file.seek(SeekFrom::Start(s))
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                let mut part = vec![0u8; (e - s + 1) as usize];
                file.read_exact(&mut part)
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                out.extend_from_slice(&part);
            }
            out.extend_from_slice(multipart_tail().as_bytes());
            Ok(multipart_response(&meta, Body::from(out), total))
        }
        RangeReq::Unsatisfiable => Ok(unsatisfiable(&meta)),
        RangeReq::None => {
            let stream = tokio_util::io::ReaderStream::with_capacity(file, 64 * 1024);
            let mut resp = Response::new(Body::from_stream(stream));
            let h = resp.headers_mut();
            meta.apply(h);
            h.insert(header::CONTENT_LENGTH, HeaderValue::from(meta.len));
            h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            mark_sendfile(&mut resp, &path, 0, meta.len);
            Ok(resp)
        }
    }
}

async fn still_same_file(entry: &Arc<CachedFile>) -> bool {
    let meta = std::fs::metadata(&entry.file_path);
    let same = match meta {
        Ok(m) => {
            m.is_file() && m.len() == entry.meta.len && m.modified().ok() == entry.meta.modified
        }
        Err(_) => false,
    };
    if same {
        entry
            .checked_at
            .store(crate::event::clock::mono_ms(), Ordering::Relaxed);
    }
    same
}

fn resolve_path(base_root: &Path, clean_path: &str, try_files: Option<&str>) -> Option<PathBuf> {
    let candidate = fs_path::join(base_root, clean_path);
    if let Some(candidate) = &candidate {
        if candidate.is_file() {
            return Some(candidate.clone());
        } else if candidate.is_dir() {
            let index_html = candidate.join("index.html");
            if index_html.is_file() {
                return Some(index_html);
            }
        }
    }

    for token in try_files?.split_whitespace() {
        let p = match token {
            "$uri" => candidate.clone(),
            "$uri/" => candidate.as_ref().map(|c| c.join("index.html")),

            other => fs_path::join(base_root, other),
        };
        if let Some(p) = p.filter(|p| p.is_file()) {
            return Some(p);
        }
    }
    None
}

fn load_file(
    root_dir: &str,
    path: &str,
    try_files: Option<&str>,
    max_cached_file: u64,
    types: &MimeTypes<'_>,
) -> Result<Loaded, StatusCode> {
    let clean_path = path.trim_start_matches('/');
    let base_root = PathBuf::from(root_dir);

    let file_path = resolve_path(&base_root, clean_path, try_files).ok_or(StatusCode::NOT_FOUND)?;

    if let (Ok(canon_file), Ok(canon_root)) = (file_path.canonicalize(), base_root.canonicalize()) {
        if !canon_file.starts_with(&canon_root) {
            warn!(file = %file_path.display(), root = %base_root.display(), "Directory traversal attempt blocked");
            return Err(StatusCode::FORBIDDEN);
        }
    }

    let metadata = std::fs::metadata(&file_path).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let meta = FileMeta::new(&file_path, &metadata, types);

    if meta.len > max_cached_file {
        return Ok(Loaded::Large(file_path, meta));
    }

    let contents = std::fs::read(&file_path).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut meta = meta;
    meta.len = contents.len() as u64;
    let mut full_headers = HeaderMap::with_capacity(8);
    meta.apply(&mut full_headers);
    full_headers.insert(header::CONTENT_LENGTH, HeaderValue::from(meta.len));
    full_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    Ok(Loaded::Cacheable(Box::new(CachedFile {
        body: Bytes::from(contents),
        full_headers,
        meta,
        file_path,
        checked_at: AtomicU64::new(crate::event::clock::mono_ms()),
        variants: Default::default(),
    })))
}

pub const EMPTY_GIF: &[u8] = &[
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x01, 0x00, 0x00, 0x00, 0x00,
    0xff, 0xff, 0xff, 0x21, 0xf9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3b,
];

pub fn empty_gif() -> Response<Body> {
    let mut r = Response::new(Body::from(EMPTY_GIF));
    r.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/gif"));
    r
}

pub fn random_index(root_dir: &str, path: &str) -> Option<String> {
    if !path.ends_with('/') {
        return None;
    }
    let base = PathBuf::from(root_dir).canonicalize().ok()?;
    let dir = fs_path::join(&base, path)?.canonicalize().ok()?;
    if !dir.starts_with(&base) {
        return None;
    }
    let files: Vec<String> = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .collect();
    if files.is_empty() {
        return None;
    }
    let pick = (crate::event::clock::mono_ms() as usize ^ uuid::Uuid::new_v4().as_u128() as usize)
        % files.len();
    Some(format!("{path}{}", files[pick]))
}

const FLV_HEADER: &[u8] = b"FLV\x01\x05\0\0\0\x09\0\0\0\0";

pub async fn flv(root_dir: &str, path: &str, query: Option<&str>) -> Option<Response<Body>> {
    if !path.ends_with(".flv") {
        return None;
    }
    let start: u64 = query?
        .split('&')
        .find_map(|kv| kv.strip_prefix("start="))?
        .parse()
        .ok()?;
    if start == 0 {
        return None;
    }
    let base = PathBuf::from(root_dir).canonicalize().ok()?;
    let file = fs_path::join(&base, path)?.canonicalize().ok()?;
    if !file.starts_with(&base) {
        return None;
    }
    let mut f = tokio::fs::File::open(&file).await.ok()?;
    let len = f.metadata().await.ok()?.len();
    if start >= len {
        return None;
    }
    f.seek(SeekFrom::Start(start)).await.ok()?;
    let stream = futures_util::StreamExt::chain(
        futures_util::stream::once(async {
            Ok::<_, std::io::Error>(Bytes::from_static(FLV_HEADER))
        }),
        tokio_util::io::ReaderStream::new(f),
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "video/x-flv")
        .header(
            header::CONTENT_LENGTH,
            len - start + FLV_HEADER.len() as u64,
        )
        .body(Body::from_stream(stream))
        .ok()
}

pub fn has_symlink(root_dir: &str, path: &str) -> bool {
    let mut p = PathBuf::from(root_dir);
    if !fs_path::is_safe(&p, path.trim_start_matches('/')) {
        return false;
    }
    for part in path.split('/').filter(|s| !s.is_empty() && *s != ".") {
        p.push(part);
        match std::fs::symlink_metadata(&p) {
            Ok(md) if md.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

fn human_size(len: u64) -> String {
    const UNITS: [(&str, u64); 3] = [("G", 1 << 30), ("M", 1 << 20), ("K", 1 << 10)];
    for (unit, size) in UNITS {
        if len >= size {
            return format!("{}{}", len / size, unit);
        }
    }
    len.to_string()
}

fn json_escape(s: &str) -> String {
    serde_json::Value::String(s.to_string()).to_string()
}

pub fn autoindex(
    root_dir: &str,
    path: &str,
    uri: &str,
    route: &crate::config::RouteRule,
) -> Option<Response<Body>> {
    use crate::config::AutoindexFormat;
    let base_root = PathBuf::from(root_dir).canonicalize().ok()?;
    let dir = fs_path::join(&base_root, path)?.canonicalize().ok()?;
    if !dir.starts_with(&base_root) || !dir.is_dir() {
        return None;
    }
    if !uri.ends_with('/') {
        return Response::builder()
            .status(StatusCode::MOVED_PERMANENTLY)
            .header(header::LOCATION, format!("{uri}/"))
            .body(Body::empty())
            .ok();
    }

    let mut entries: Vec<(String, bool, u64, Option<chrono::DateTime<chrono::Utc>>)> =
        std::fs::read_dir(&dir)
            .ok()?
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                if name.starts_with('.') {
                    return None;
                }
                let md = e.metadata().ok()?;
                let mtime = md
                    .modified()
                    .ok()
                    .map(chrono::DateTime::<chrono::Utc>::from);
                Some((name, md.is_dir(), md.len(), mtime))
            })
            .collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let stamp = |t: &Option<chrono::DateTime<chrono::Utc>>, fmt: &str| -> String {
        match t {
            Some(t) if route.autoindex_localtime => {
                t.with_timezone(&chrono::Local).format(fmt).to_string()
            }
            Some(t) => t.format(fmt).to_string(),
            None => String::new(),
        }
    };

    let (body, content_type) = match route.autoindex_format {
        AutoindexFormat::Json => {
            let items: Vec<String> = entries
                .iter()
                .map(|(name, is_dir, len, mtime)| {
                    let m = match mtime {
                        Some(t) if route.autoindex_localtime => t
                            .with_timezone(&chrono::Local)
                            .format("%a, %d %b %Y %H:%M:%S %Z")
                            .to_string(),
                        Some(t) => t.format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
                        None => String::new(),
                    };
                    if *is_dir {
                        format!(
                            "{{ \"name\":{}, \"type\":\"directory\", \"mtime\":\"{m}\" }}",
                            json_escape(name)
                        )
                    } else {
                        format!(
                            "{{ \"name\":{}, \"type\":\"file\", \"mtime\":\"{m}\", \"size\":{len} }}",
                            json_escape(name)
                        )
                    }
                })
                .collect();
            (format!("[\n{}\n]\n", items.join(",\n")), "application/json")
        }
        AutoindexFormat::Xml => {
            let mut xml = String::from("<?xml version=\"1.0\"?>\n<list>\n");
            for (name, is_dir, len, mtime) in &entries {
                let m = stamp(mtime, "%Y-%m-%dT%H:%M:%SZ");
                if *is_dir {
                    xml.push_str(&format!(
                        "<directory mtime=\"{m}\">{}</directory>\n",
                        html_escape(name)
                    ));
                } else {
                    xml.push_str(&format!(
                        "<file mtime=\"{m}\" size=\"{len}\">{}</file>\n",
                        html_escape(name)
                    ));
                }
            }
            xml.push_str("</list>\n");
            (xml, "text/xml")
        }
        AutoindexFormat::Html => {
            let title = html_escape(uri);
            let mut html = format!(
                "<html>\r\n<head><title>Index of {title}</title></head>\r\n<body>\r\n\
                 <h1>Index of {title}</h1><hr><pre><a href=\"../\">../</a>\r\n"
            );
            for (name, is_dir, len, mtime) in &entries {
                let shown = if *is_dir {
                    format!("{name}/")
                } else {
                    name.clone()
                };
                let href = percent_encode_segment(&shown);
                let size = if *is_dir {
                    "-".to_string()
                } else if route.autoindex_exact_size {
                    len.to_string()
                } else {
                    human_size(*len)
                };
                let mtime = stamp(mtime, "%d-%b-%Y %H:%M");
                let pad = 51usize.saturating_sub(shown.chars().count()).max(1);
                html.push_str(&format!(
                    "<a href=\"{href}\">{}</a>{}{mtime} {size:>19}\r\n",
                    html_escape(&shown),
                    " ".repeat(pad)
                ));
            }
            html.push_str("</pre><hr></body>\r\n</html>\r\n");
            (html, "text/html; charset=utf-8")
        }
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
        .ok()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    fn dir_with(name: &str, contents: &str) -> tempdir::Dir {
        tempdir::Dir::new(name, contents)
    }

    mod tempdir {
        pub struct Dir(pub std::path::PathBuf);
        impl Dir {
            pub fn new(file: &str, contents: &str) -> Self {
                let p = std::env::temp_dir().join(format!(
                    "ferrix-static-{}-{}",
                    std::process::id(),
                    uuid::Uuid::new_v4()
                ));
                std::fs::create_dir_all(&p).unwrap();
                std::fs::write(p.join(file), contents).unwrap();
                Dir(p)
            }
            pub fn root(&self) -> &str {
                self.0.to_str().unwrap()
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    async fn get(root: &str, path: &str, headers: HeaderMap) -> Response<Body> {
        let req = StaticRequest {
            headers: &headers,
            encoding: None,
            cache: &StaticCacheConfig::default(),
            types: MimeTypes::default(),
            opts: StaticOpts::default(),
        };
        StaticFileServer::serve_file(root, path, None, &req)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn etag_revalidation_returns_304() {
        let d = dir_with("a.txt", "hello world");
        let first = get(d.root(), "/a.txt", HeaderMap::new()).await;
        let etag = first.headers()[header::ETAG].clone();
        assert!(first.headers().contains_key(header::LAST_MODIFIED));

        let mut h = HeaderMap::new();
        h.insert(header::IF_NONE_MATCH, etag);
        let second = get(d.root(), "/a.txt", h).await;
        assert_eq!(second.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn files_above_max_file_bytes_are_not_cached() {
        let d = dir_with("big.txt", &"x".repeat(4096));
        let headers = HeaderMap::new();
        let limits = StaticCacheConfig {
            max_file_bytes: 1024,
            ..Default::default()
        };
        let req = StaticRequest {
            headers: &headers,
            encoding: None,
            cache: &limits,
            types: MimeTypes::default(),
            opts: StaticOpts::default(),
        };
        let r = StaticFileServer::serve_file(d.root(), "/big.txt", None, &req)
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let key = format!("{}\0/big.txt\0", d.root());
        assert!(!CACHE.read().unwrap().entries.contains_key(&key));
    }

    #[tokio::test]
    async fn byte_ranges() {
        let d = dir_with("r.txt", "0123456789");
        let mut h = HeaderMap::new();
        h.insert(header::RANGE, HeaderValue::from_static("bytes=2-5"));
        let r = get(d.root(), "/r.txt", h).await;
        assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(r.headers()[header::CONTENT_RANGE], "bytes 2-5/10");
        assert_eq!(r.into_body().collect().await.unwrap().to_bytes(), "2345");

        let mut h = HeaderMap::new();
        h.insert(header::RANGE, HeaderValue::from_static("bytes=-3"));
        let r = get(d.root(), "/r.txt", h).await;
        assert_eq!(r.into_body().collect().await.unwrap().to_bytes(), "789");

        let mut h = HeaderMap::new();
        h.insert(header::RANGE, HeaderValue::from_static("bytes=50-"));
        let r = get(d.root(), "/r.txt", h).await;
        assert_eq!(r.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    }

    #[test]
    fn autoindex_json_and_symlinks() {
        let d = dir_with("a.txt", "abc");
        let route = crate::config::RouteRule {
            autoindex_format: crate::config::AutoindexFormat::Json,
            ..Default::default()
        };
        let r = autoindex(d.root(), "/", "/", &route).unwrap();
        assert_eq!(r.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(human_size(3 << 20), "3M");
        assert!(!has_symlink(d.root(), "/a.txt"));
        #[cfg(unix)]
        {
            let link = PathBuf::from(d.root()).join("l.txt");
            std::os::unix::fs::symlink(PathBuf::from(d.root()).join("a.txt"), &link).unwrap();
            assert!(has_symlink(d.root(), "/l.txt"));
        }
    }

    #[tokio::test]
    async fn etag_and_ranges_can_be_turned_off() {
        let d = dir_with("o.txt", "0123456789");
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-1,3-4"));
        let req = StaticRequest {
            headers: &headers,
            encoding: None,
            cache: &StaticCacheConfig::default(),
            types: MimeTypes::default(),
            opts: StaticOpts {
                etag: false,
                if_modified_since: crate::config::IfModifiedSince::Off,
                max_ranges: Some(1),
            },
        };
        let r = StaticFileServer::serve_file(d.root(), "/o.txt", None, &req)
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(!r.headers().contains_key(header::ETAG));
    }

    #[tokio::test]
    async fn precompressed_variant_is_served() {
        let text = "compress me ".repeat(500);
        let d = dir_with("c.txt", &text);
        let cfg = CompressionConfig {
            enabled: true,
            ..Default::default()
        };
        let headers = HeaderMap::new();
        let req = StaticRequest {
            headers: &headers,
            encoding: Some((CompressionAlgorithm::Gzip, &cfg)),
            cache: &StaticCacheConfig::default(),
            types: MimeTypes::default(),
            opts: StaticOpts::default(),
        };
        let r = StaticFileServer::serve_file(d.root(), "/c.txt", None, &req)
            .await
            .unwrap();
        assert_eq!(r.headers()[header::CONTENT_ENCODING], "gzip");
        let len: usize = r.headers()[header::CONTENT_LENGTH]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(len < text.len());
        assert_eq!(r.into_body().collect().await.unwrap().to_bytes().len(), len);
    }

    #[test]
    fn autoindex_lists_directory() {
        let d = dir_with("a&b.txt", "hi");
        std::fs::create_dir(d.0.join("sub")).unwrap();
        let r = autoindex(d.root(), "/", "/", &Default::default()).unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let r = autoindex(d.root(), "/sub", "/sub", &Default::default()).unwrap();
        assert_eq!(r.status(), StatusCode::MOVED_PERMANENTLY);
        assert!(autoindex(d.root(), "/a&b.txt", "/a&b.txt", &Default::default()).is_none());
        assert!(autoindex(d.root(), "/../", "/../", &Default::default()).is_none());
    }

    #[tokio::test]
    async fn autoindex_html_escapes_and_sorts_dirs_first() {
        let d = dir_with("a&b.txt", "hi");
        std::fs::create_dir(d.0.join("zdir")).unwrap();
        let r = autoindex(d.root(), "/", "/", &Default::default()).unwrap();
        let body = r.into_body().collect().await.unwrap().to_bytes();
        let html = std::str::from_utf8(&body).unwrap();
        assert!(html.contains("href=\"a%26b.txt\">a&amp;b.txt</a>"));
        assert!(html.find("zdir/").unwrap() < html.find("a&amp;b").unwrap());
    }

    #[tokio::test]
    async fn flv_start_prepends_header() {
        let d = dir_with("v.flv", "0123456789");
        assert!(flv(d.root(), "/v.flv", None).await.is_none());
        assert!(flv(d.root(), "/v.flv", Some("start=0")).await.is_none());
        let r = flv(d.root(), "/v.flv", Some("start=7")).await.unwrap();
        let b = r.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&b[..13], FLV_HEADER);
        assert_eq!(&b[13..], b"789");
    }

    #[test]
    fn random_index_picks_a_visible_file() {
        let d = dir_with("a.html", "a");
        std::fs::write(d.0.join(".hidden"), "x").unwrap();
        for _ in 0..10 {
            assert_eq!(random_index(d.root(), "/").as_deref(), Some("/a.html"));
        }
        assert!(random_index(d.root(), "/a.html").is_none());
        assert_eq!(EMPTY_GIF.len(), 43);
    }

    #[tokio::test]
    async fn multiple_ranges_are_multipart() {
        let d = dir_with("f.txt", "hello static\n");
        let mut h = HeaderMap::new();
        h.insert(header::RANGE, "bytes=0-1,4-5".parse().unwrap());
        let r = get(d.root(), "/f.txt", h).await;
        assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            r.headers()[header::CONTENT_TYPE],
            "multipart/byteranges; boundary=00000000000000000001"
        );
        let len: usize = r.headers()[header::CONTENT_LENGTH]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let b = r.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(b.len(), len);
        let text = String::from_utf8(b.to_vec()).unwrap();
        assert!(
            text.contains("Content-Range: bytes 0-1/13\r\n\r\nhe"),
            "{text}"
        );
        assert!(text.contains("Content-Range: bytes 4-5/13\r\n\r\no "));
        assert!(text.ends_with("--00000000000000000001--\r\n"));
    }
}
