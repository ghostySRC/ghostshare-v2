use crate::transfer::{TransferManifest, TransferProgress};
use axum::{
    body::Body,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::StreamExt;
use qrcode::{render::svg, QrCode};
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;

#[derive(RustEmbed)]
#[folder = "web/"]
struct WebAssets;

#[derive(Clone)]
pub struct ServerState {
    pub manifest: TransferManifest,
    pub source: PathBuf,
    pub share_url: String,
    pub progress: Arc<TransferProgress>,
    pub pin: Option<String>,
    pub failed_pins: Arc<AtomicU32>,
    pub text_preview: Option<String>,
    pub shutdown: Option<Arc<tokio::sync::Notify>>,
}

#[derive(Serialize)]
struct InfoResponse {
    #[serde(flatten)]
    manifest: TransferManifest,
    pin_required: bool,
    text_preview: Option<String>,
}

#[derive(Deserialize)]
pub struct PinQuery {
    pub pin: Option<String>,
}

#[derive(Clone)]
pub struct UploadServerState {
    pub transfer_id: String,
    pub output_dir: PathBuf,
    pub share_url: String,
    pub progress: Arc<TransferProgress>,
}

#[derive(Deserialize)]
pub struct UploadQuery {
    pub name: Option<String>,
    pub code: Option<String>,
}

#[derive(Serialize)]
struct WsTelemetry {
    bytes_transferred: u64,
    total_bytes: u64,
    mbps: f64,
    eta_secs: f64,
    completed: bool,
}

/// Builds the Axum HTTP + WebSocket router for the embedded dropzone and metadata API.
pub fn build_router(state: ServerState) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/:code", get(serve_index))
        .route("/api/info", get(serve_info))
        .route("/api/qr", get(serve_qr))
        .route("/api/download", get(serve_download))
        .route("/ws", get(ws_handler))
        .with_state(state)
}

/// Builds the Axum HTTP router for the Phone-to-PC web upload dropzone.
pub fn build_upload_router(state: UploadServerState) -> Router {
    Router::new()
        .route("/", get(serve_upload_index))
        .route("/:code", get(serve_upload_index))
        .route("/api/qr", get(serve_upload_qr))
        .route("/api/upload", post(handle_upload))
        .with_state(state)
}

async fn serve_upload_index() -> impl IntoResponse {
    match WebAssets::get("upload.html") {
        Some(content) => {
            let html = String::from_utf8_lossy(content.data.as_ref()).to_string();
            Html(html).into_response()
        }
        None => (StatusCode::NOT_FOUND, "embedded web/upload.html missing").into_response(),
    }
}

async fn serve_upload_qr(State(state): State<UploadServerState>) -> impl IntoResponse {
    let svg_str = render_svg_qr(&state.share_url);
    (
        [(header::CONTENT_TYPE, "image/svg+xml; charset=utf-8")],
        svg_str,
    )
}

fn sanitize_upload_name(raw: Option<&str>) -> String {
    let raw_str = raw.unwrap_or("upload.bin");
    let last_segment = raw_str.rsplit(['/', '\\']).next().unwrap_or("upload.bin");
    let cleaned: String = last_segment
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\' && *c != '"')
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "upload.bin".to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_header_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control() && *c != '"' && *c != '\\' && *c != '/')
        .collect();
    if cleaned.is_empty() {
        "download.bin".to_string()
    } else {
        cleaned
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn unique_dest_path(dir: &Path, filename: &str) -> PathBuf {
    let base = dir.join(filename);
    if !base.exists() {
        return base;
    }
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("upload");
    let ext = path.extension().and_then(|e| e.to_str());
    for idx in 1..10_000 {
        let next_name = match ext {
            Some(e) => format!("{stem}-{idx}.{e}"),
            None => format!("{stem}-{idx}"),
        };
        let candidate = dir.join(next_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem}-{}", rand::random::<u32>()))
}

async fn handle_upload(
    State(state): State<UploadServerState>,
    axum::extract::Query(query): axum::extract::Query<UploadQuery>,
    headers: axum::http::HeaderMap,
    body: Body,
) -> impl IntoResponse {
    let provided_code = query.code.as_deref().unwrap_or("");
    if !constant_time_eq(provided_code.as_bytes(), state.transfer_id.as_bytes()) {
        return (StatusCode::UNAUTHORIZED, "invalid or missing session code").into_response();
    }

    let filename = sanitize_upload_name(query.name.as_deref());
    if let Err(e) = tokio::fs::create_dir_all(&state.output_dir).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to create output directory: {e}"),
        )
            .into_response();
    }

    let content_len = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);

    state
        .progress
        .bytes_transferred
        .store(0, std::sync::atomic::Ordering::Relaxed);
    state
        .progress
        .total_bytes
        .store(content_len, std::sync::atomic::Ordering::Relaxed);
    state
        .progress
        .completed
        .store(false, std::sync::atomic::Ordering::Release);

    let dest = unique_dest_path(&state.output_dir, &filename);
    let mut file = match tokio::fs::File::create(&dest).await {
        Ok(f) => f,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to create file: {e}"),
            )
                .into_response();
        }
    };

    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(bytes) => {
                if let Err(e) = file.write_all(&bytes).await {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("write error: {e}"),
                    )
                        .into_response();
                }
                state.progress.add_bytes(bytes.len() as u64);
            }
            Err(e) => {
                return (StatusCode::BAD_REQUEST, format!("upload stream error: {e}"))
                    .into_response();
            }
        }
    }
    let _ = file.flush().await;
    state.progress.mark_done();

    (StatusCode::OK, format!("saved to {}", dest.display())).into_response()
}

async fn serve_index() -> impl IntoResponse {
    match WebAssets::get("index.html") {
        Some(content) => {
            let html = String::from_utf8_lossy(content.data.as_ref()).to_string();
            Html(html).into_response()
        }
        None => (StatusCode::NOT_FOUND, "embedded web/index.html missing").into_response(),
    }
}

async fn serve_info(State(state): State<ServerState>) -> Json<InfoResponse> {
    let text_preview = if state.pin.is_some() {
        None
    } else {
        state.text_preview.clone()
    };
    Json(InfoResponse {
        manifest: state.manifest,
        pin_required: state.pin.is_some(),
        text_preview,
    })
}

async fn serve_qr(State(state): State<ServerState>) -> impl IntoResponse {
    let svg_str = render_svg_qr(&state.share_url);
    (
        [(header::CONTENT_TYPE, "image/svg+xml; charset=utf-8")],
        svg_str,
    )
}

const MAX_PIN_ATTEMPTS: u32 = 5;

async fn serve_download(
    State(state): State<ServerState>,
    axum::extract::Query(query): axum::extract::Query<PinQuery>,
) -> Response {
    if let Some(ref expected) = state.pin {
        if state.failed_pins.load(Ordering::Relaxed) >= MAX_PIN_ATTEMPTS {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                "PIN locked after too many failed attempts",
            )
                .into_response();
        }
        let provided = query.pin.as_deref().unwrap_or("");
        if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
            state.failed_pins.fetch_add(1, Ordering::Relaxed);
            return (StatusCode::UNAUTHORIZED, "invalid or missing PIN").into_response();
        }
        state.failed_pins.store(0, Ordering::Relaxed);
    }

    state
        .progress
        .bytes_transferred
        .store(0, std::sync::atomic::Ordering::Relaxed);
    state
        .progress
        .completed
        .store(false, std::sync::atomic::Ordering::Release);

    if state.manifest.is_dir {
        let filename = if state.manifest.compressed {
            format!("{}.tar.zst", state.manifest.name)
        } else {
            format!("{}.tar", state.manifest.name)
        };
        let source = state.source.clone();
        let compressed = state.manifest.compressed;
        let progress = Arc::clone(&state.progress);
        let shutdown = state.shutdown.clone();

        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(16);
        std::thread::spawn(move || {
            let res = (|| -> std::io::Result<()> {
                struct HttpPipe {
                    tx: tokio::sync::mpsc::Sender<Result<Vec<u8>, std::io::Error>>,
                    progress: Arc<TransferProgress>,
                }
                impl std::io::Write for HttpPipe {
                    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                        self.progress.add_bytes(buf.len() as u64);
                        self.tx.blocking_send(Ok(buf.to_vec())).map_err(|_| {
                            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "closed")
                        })?;
                        Ok(buf.len())
                    }
                    fn flush(&mut self) -> std::io::Result<()> {
                        Ok(())
                    }
                }
                let pipe = HttpPipe {
                    tx: tx.clone(),
                    progress: Arc::clone(&progress),
                };
                if compressed {
                    let mut enc = zstd::Encoder::new(pipe, 3)?;
                    let mut tar_b = tar::Builder::new(&mut enc);
                    tar_b.append_dir_all(".", &source)?;
                    tar_b.finish()?;
                    drop(tar_b);
                    enc.finish()?;
                } else {
                    let mut tar_b = tar::Builder::new(pipe);
                    tar_b.append_dir_all(".", &source)?;
                    tar_b.finish()?;
                }
                progress.mark_done();
                if let Some(ref notify) = shutdown {
                    notify.notify_one();
                }
                Ok(())
            })();
            if let Err(e) = res {
                let _ = tx.blocking_send(Err(e));
            }
        });

        let stream = tokio_util::io::ReaderStream::new(ChannelAsyncReader::new(rx));
        let body = Body::from_stream(stream);
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(
                header::CONTENT_DISPOSITION,
                format!(
                    "attachment; filename=\"{}\"",
                    sanitize_header_filename(&filename)
                ),
            )
            .body(body)
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    match tokio::fs::File::open(&state.source).await {
        Ok(file) => {
            let progress = Arc::clone(&state.progress);
            let total = state.manifest.total_size;
            let shutdown = state.shutdown.clone();
            let stream = ReaderStream::with_capacity(file, 256 * 1024).map(move |res| {
                if let Ok(ref bytes) = res {
                    let prev = progress
                        .bytes_transferred
                        .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
                    if total > 0 && prev + bytes.len() as u64 >= total {
                        progress.mark_done();
                        if let Some(ref notify) = shutdown {
                            notify.notify_one();
                        }
                    }
                }
                res
            });
            let body = Body::from_stream(stream);
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(
                    header::CONTENT_DISPOSITION,
                    format!(
                        "attachment; filename=\"{}\"",
                        sanitize_header_filename(&state.manifest.name)
                    ),
                )
                .header(
                    header::CONTENT_LENGTH,
                    state.manifest.total_size.to_string(),
                )
                .body(body)
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(_) => (StatusCode::NOT_FOUND, "file not found").into_response(),
    }
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<ServerState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(mut socket: WebSocket, state: ServerState) {
    let mut transfer_start: Option<Instant> = None;
    let mut interval = tokio::time::interval(Duration::from_millis(150));

    loop {
        interval.tick().await;
        let transferred = state.progress.bytes();
        let total = state
            .progress
            .total_bytes
            .load(std::sync::atomic::Ordering::Relaxed);

        if transferred == 0 {
            transfer_start = None;
        } else if transfer_start.is_none() {
            transfer_start = Some(Instant::now());
        }

        let mbps = match transfer_start {
            Some(start) if transferred > 0 => {
                let elapsed = start.elapsed().as_secs_f64().max(0.001);
                (transferred as f64 / (1024.0 * 1024.0)) / elapsed
            }
            _ => 0.0,
        };
        let remaining = total.saturating_sub(transferred) as f64 / (1024.0 * 1024.0);
        let eta_secs = if mbps > 0.01 && transferred < total {
            remaining / mbps
        } else {
            -1.0
        };

        let payload = WsTelemetry {
            bytes_transferred: transferred,
            total_bytes: total,
            mbps,
            eta_secs,
            completed: state
                .progress
                .completed
                .load(std::sync::atomic::Ordering::Acquire)
                || (total > 0 && transferred >= total),
        };

        let Ok(json) = serde_json::to_string(&payload) else {
            break;
        };
        if socket.send(Message::Text(json)).await.is_err() {
            break;
        }
    }
}

/// Renders a compact Unicode half-block QR code for terminal display.
pub fn render_terminal_qr(url: &str) -> String {
    let Ok(code) = QrCode::new(url.as_bytes()) else {
        return String::new();
    };
    let width = code.width();
    let colors = code.to_colors();
    let is_dark = |x: isize, y: isize| -> bool {
        if x < 0 || y < 0 || x >= width as isize || y >= width as isize {
            false
        } else {
            colors[y as usize * width + x as usize] == qrcode::Color::Dark
        }
    };

    let mut out = String::new();
    let pad = 1isize;
    let mut y = -pad;
    while y < width as isize + pad {
        for x in -pad..(width as isize + pad) {
            let top = is_dark(x, y);
            let bot = is_dark(x, y + 1);
            let ch = match (top, bot) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            out.push(ch);
        }
        out.push('\n');
        y += 2;
    }
    out
}

/// Renders a clean black-on-white SVG QR code for the embedded web dropzone.
pub fn render_svg_qr(url: &str) -> String {
    match QrCode::new(url.as_bytes()) {
        Ok(code) => code
            .render::<svg::Color>()
            .min_dimensions(200, 200)
            .dark_color(svg::Color("#0a0a0a"))
            .light_color(svg::Color("#ffffff"))
            .build(),
        Err(_) => String::new(),
    }
}

struct ChannelAsyncReader {
    rx: tokio::sync::mpsc::Receiver<Result<Vec<u8>, std::io::Error>>,
    buf: Vec<u8>,
    pos: usize,
}

impl ChannelAsyncReader {
    fn new(rx: tokio::sync::mpsc::Receiver<Result<Vec<u8>, std::io::Error>>) -> Self {
        Self {
            rx,
            buf: Vec::new(),
            pos: 0,
        }
    }
}

impl tokio::io::AsyncRead for ChannelAsyncReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        dst: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        while self.pos >= self.buf.len() {
            match self.rx.poll_recv(cx) {
                std::task::Poll::Ready(Some(Ok(chunk))) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                std::task::Poll::Ready(Some(Err(e))) => {
                    return std::task::Poll::Ready(Err(e));
                }
                std::task::Poll::Ready(None) => {
                    return std::task::Poll::Ready(Ok(()));
                }
                std::task::Poll::Pending => {
                    return std::task::Poll::Pending;
                }
            }
        }
        let avail = self.buf.len() - self.pos;
        let n = avail.min(dst.remaining());
        dst.put_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        std::task::Poll::Ready(Ok(()))
    }
}

/// Fetches the `TransferManifest` from the sender's HTTP `/api/info` endpoint.
pub async fn fetch_manifest_http(host: &str, port: u16) -> anyhow::Result<TransferManifest> {
    let addr = format!("{host}:{port}");
    let mut stream = tokio::net::TcpStream::connect(&addr).await?;
    let req = format!("GET /api/info HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    tokio::io::AsyncWriteExt::write_all(&mut stream, req.as_bytes()).await?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw);
    let body = text
        .split("\r\n\r\n")
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("malformed HTTP response from {addr}"))?;
    let manifest: TransferManifest = serde_json::from_str(body)?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    async fn send_raw_http(port: u16, req: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        String::from_utf8_lossy(&raw).to_string()
    }

    #[test]
    fn test_sanitize_upload_name_blocks_traversal_and_control_chars() {
        assert_eq!(sanitize_upload_name(Some("../../etc/passwd")), "passwd");
        assert_eq!(
            sanitize_upload_name(Some(r"..\..\Windows\System32\cmd.exe")),
            "cmd.exe"
        );
        assert_eq!(sanitize_upload_name(Some("..")), "upload.bin");
        assert_eq!(sanitize_upload_name(Some(".")), "upload.bin");
        assert_eq!(sanitize_upload_name(Some("\0\r\n")), "upload.bin");
        assert_eq!(
            sanitize_header_filename("evil\"\r\nX-Injected: 1.txt"),
            "evilX-Injected: 1.txt"
        );
    }

    #[tokio::test]
    async fn test_pin_auth_and_lockout() {
        let tmp = std::env::temp_dir().join(format!("ghostshare_pin_{}", rand::random::<u32>()));
        std::fs::write(&tmp, b"secret payload").unwrap();

        let state = ServerState {
            manifest: TransferManifest {
                transfer_id: "test-1234".to_string(),
                name: "secret.txt".to_string(),
                is_dir: false,
                total_size: 14,
                chunk_size: 1024,
                total_chunks: 1,
                blake3_hex: String::new(),
                compressed: false,
                sender_pubkey_hex: "00".repeat(32),
                tcp_port: 0,
                streams: 1,
            },
            source: tmp.clone(),
            share_url: "http://127.0.0.1:0/test-1234".to_string(),
            progress: Arc::new(TransferProgress::new(14)),
            pin: Some("9482".to_string()),
            failed_pins: Arc::new(AtomicU32::new(0)),
            text_preview: None,
            shutdown: None,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });

        // Wrong PIN 5 times -> 401, 6th attempt -> 429 lockout even with correct PIN
        for _ in 0..5 {
            let resp = send_raw_http(
                port,
                &format!("GET /api/download?pin=0000 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
            )
            .await;
            assert!(resp.starts_with("HTTP/1.1 401"));
        }

        let locked = send_raw_http(
            port,
            &format!("GET /api/download?pin=9482 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(locked.starts_with("HTTP/1.1 429"));

        server_task.abort();
        let _ = std::fs::remove_file(&tmp);
    }

    #[tokio::test]
    async fn test_upload_requires_valid_session_code() {
        let tmp = std::env::temp_dir().join(format!("ghostshare_up_{}", rand::random::<u32>()));
        let state = UploadServerState {
            transfer_id: "good-code".to_string(),
            output_dir: tmp.clone(),
            share_url: "http://127.0.0.1:0/good-code".to_string(),
            progress: Arc::new(TransferProgress::new(0)),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, build_upload_router(state)).await;
        });

        let unauth = send_raw_http(
            port,
            &format!("POST /api/upload?name=evil.txt&code=wrong-code HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad"),
        )
        .await;
        assert!(unauth.starts_with("HTTP/1.1 401"));

        let ok = send_raw_http(
            port,
            &format!("POST /api/upload?name=photo.jpg&code=good-code HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"),
        )
        .await;
        assert!(ok.starts_with("HTTP/1.1 200"));
        assert_eq!(std::fs::read(tmp.join("photo.jpg")).unwrap(), b"hello");

        server_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
