use crate::crypto::{self, EphemeralKeypair, SessionCipher};
use anyhow::{anyhow, bail, Context, Result};
use indicatif::{ProgressBar, ProgressStyle};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

pub const DEFAULT_CHUNK_SIZE: usize = 1024 * 1024; // 1 MiB
const WIRE_MAGIC: &[u8; 4] = b"GSHR";
const WIRE_VERSION: u8 = 1;

/// Metadata describing an active transfer session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferManifest {
    pub transfer_id: String,
    pub name: String,
    pub is_dir: bool,
    pub total_size: u64,
    pub chunk_size: usize,
    pub total_chunks: u64,
    pub blake3_hex: String,
    pub compressed: bool,
    pub sender_pubkey_hex: String,
    pub tcp_port: u16,
    pub streams: usize,
}

/// Persistent resume state stored alongside a `.part` file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeMeta {
    pub file_size: u64,
    pub chunk_size: usize,
    pub blake3_hex: String,
    pub completed_chunks: Vec<u64>,
}

/// Shared progress metrics for live CLI and WebSocket reporting.
#[derive(Debug, Default)]
pub struct TransferProgress {
    pub bytes_transferred: AtomicU64,
    pub total_bytes: AtomicU64,
    pub completed: AtomicBool,
}

impl TransferProgress {
    pub fn new(total_bytes: u64) -> Self {
        Self {
            bytes_transferred: AtomicU64::new(0),
            total_bytes: AtomicU64::new(total_bytes),
            completed: AtomicBool::new(false),
        }
    }

    pub fn add_bytes(&self, n: u64) {
        self.bytes_transferred.fetch_add(n, Ordering::Relaxed);
    }

    pub fn bytes(&self) -> u64 {
        self.bytes_transferred.load(Ordering::Relaxed)
    }

    pub fn mark_done(&self) {
        self.completed.store(true, Ordering::Release);
    }
}

/// Builds a `TransferManifest` by inspecting the source file or directory.
pub fn prepare_manifest(
    source: &Path,
    transfer_id: String,
    compress: bool,
    streams: usize,
    sender_pubkey_hex: String,
    tcp_port: u16,
) -> Result<TransferManifest> {
    if !source.exists() {
        bail!("source path does not exist: {}", source.display());
    }
    let name = source
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "archive".to_string());

    if source.is_dir() {
        let total_size = dir_size(source)?;
        Ok(TransferManifest {
            transfer_id,
            name,
            is_dir: true,
            total_size,
            chunk_size: DEFAULT_CHUNK_SIZE,
            total_chunks: 0, // Streaming tar archive
            blake3_hex: String::new(),
            compressed: compress,
            sender_pubkey_hex,
            tcp_port,
            streams: 1,
        })
    } else {
        let meta = fs::metadata(source)?;
        let total_size = meta.len();
        let total_chunks = if total_size == 0 {
            0
        } else {
            total_size.div_ceil(DEFAULT_CHUNK_SIZE as u64)
        };
        let hash = crypto::hash_file(source)?;
        Ok(TransferManifest {
            transfer_id,
            name,
            is_dir: false,
            total_size,
            chunk_size: DEFAULT_CHUNK_SIZE,
            total_chunks,
            blake3_hex: hex::encode(hash),
            compressed: compress,
            sender_pubkey_hex,
            tcp_port,
            streams: streams.max(1),
        })
    }
}

fn dir_size(path: &Path) -> Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_dir() {
            total += dir_size(&entry.path())?;
        } else {
            total += meta.len();
        }
    }
    Ok(total)
}

/// Runs the parallel TCP data-plane server for `ghostshare send`.
pub async fn run_sender_tcp(
    listener: TcpListener,
    source: PathBuf,
    manifest: TransferManifest,
    keypair: Arc<EphemeralKeypair>,
    progress: Arc<TransferProgress>,
) -> Result<()> {
    loop {
        let (stream, _peer) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let source = source.clone();
        let manifest = manifest.clone();
        let keypair = Arc::clone(&keypair);
        let progress = Arc::clone(&progress);

        tokio::spawn(async move {
            if let Err(e) = handle_sender_stream(stream, source, manifest, keypair, progress).await
            {
                eprintln!("[ghostshare] stream error: {e}");
            }
        });
    }
}

async fn handle_sender_stream(
    mut stream: TcpStream,
    source: PathBuf,
    manifest: TransferManifest,
    keypair: Arc<EphemeralKeypair>,
    progress: Arc<TransferProgress>,
) -> Result<()> {
    let mut magic = [0u8; 4];
    stream.read_exact(&mut magic).await?;
    if &magic != WIRE_MAGIC {
        bail!("invalid wire magic");
    }
    let version = stream.read_u8().await?;
    if version != WIRE_VERSION {
        bail!("unsupported wire version: {version}");
    }
    let stream_id = stream.read_u32_le().await?;
    let mut peer_pk = [0u8; 32];
    stream.read_exact(&mut peer_pk).await?;

    let code_len = stream.read_u16_le().await? as usize;
    if code_len > 128 {
        bail!("transfer code too long");
    }
    let mut code_buf = vec![0u8; code_len];
    stream.read_exact(&mut code_buf).await?;
    let code = String::from_utf8(code_buf)?;

    if code != manifest.transfer_id {
        stream.write_u8(1).await?;
        bail!("transfer code mismatch");
    }
    stream.write_u8(0).await?;

    let session_key = keypair.derive_session_key(&peer_pk, &manifest.transfer_id);
    let cipher = SessionCipher::new(&session_key);

    if manifest.is_dir {
        stream_directory_encrypted(
            stream,
            source,
            manifest.compressed,
            stream_id,
            cipher,
            progress,
        )
        .await
    } else {
        serve_file_chunks(stream, source, &manifest, stream_id, cipher, progress).await
    }
}

async fn serve_file_chunks(
    mut stream: TcpStream,
    source: PathBuf,
    manifest: &TransferManifest,
    stream_id: u32,
    cipher: SessionCipher,
    progress: Arc<TransferProgress>,
) -> Result<()> {
    let chunk_size = manifest.chunk_size;
    let total_size = manifest.total_size;
    let compress = manifest.compressed;

    // Open a dedicated file handle for this worker stream.
    let mut file = File::open(&source)?;
    let mut read_buf = vec![0u8; chunk_size];

    loop {
        let chunk_idx = match stream.read_u64_le().await {
            Ok(idx) => idx,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        };

        if chunk_idx == u64::MAX {
            break;
        }
        if chunk_idx >= manifest.total_chunks {
            bail!("requested chunk {chunk_idx} out of bounds");
        }

        let offset = chunk_idx * chunk_size as u64;
        let to_read = ((total_size - offset).min(chunk_size as u64)) as usize;

        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut read_buf[..to_read])?;

        let raw_slice = &read_buf[..to_read];
        let chunk_hash = crypto::hash_bytes(raw_slice);

        let (flag, payload): (u8, Vec<u8>) = if compress {
            let compressed = zstd::bulk::compress(raw_slice, 3)?;
            if compressed.len() < raw_slice.len() {
                (1u8, compressed)
            } else {
                (0u8, raw_slice.to_vec())
            }
        } else {
            (0u8, raw_slice.to_vec())
        };

        let mut frame = Vec::with_capacity(1 + 32 + payload.len());
        frame.push(flag);
        frame.extend_from_slice(&chunk_hash);
        frame.extend_from_slice(&payload);

        let encrypted = cipher.encrypt_chunk(chunk_idx, stream_id, &frame)?;
        stream.write_u32_le(encrypted.len() as u32).await?;
        stream.write_all(&encrypted).await?;

        progress.add_bytes(to_read as u64);
    }

    Ok(())
}

/// Streams a directory as an on-the-fly tar (optionally zstd) without temporary files.
async fn stream_directory_encrypted(
    mut stream: TcpStream,
    source: PathBuf,
    compress: bool,
    stream_id: u32,
    cipher: SessionCipher,
    progress: Arc<TransferProgress>,
) -> Result<()> {
    let (tx, mut rx) = mpsc::channel::<Result<Vec<u8>>>(16);

    std::thread::spawn(move || {
        let res = (|| -> Result<()> {
            let writer = ChannelWriter::new(tx.clone(), DEFAULT_CHUNK_SIZE);
            if compress {
                let mut encoder = zstd::Encoder::new(writer, 3)?;
                {
                    let mut tar_builder = tar::Builder::new(&mut encoder);
                    tar_builder.append_dir_all(".", &source)?;
                    tar_builder.finish()?;
                }
                let mut writer = encoder.finish()?;
                writer.flush_final()?;
            } else {
                let mut writer = writer;
                {
                    let mut tar_builder = tar::Builder::new(&mut writer);
                    tar_builder.append_dir_all(".", &source)?;
                    tar_builder.finish()?;
                }
                writer.flush_final()?;
            }
            Ok(())
        })();
        if let Err(e) = res {
            let _ = tx.blocking_send(Err(e));
        }
    });

    let mut chunk_idx = 0u64;
    let mut root_hasher = blake3::Hasher::new();

    while let Some(chunk_res) = rx.recv().await {
        let chunk = chunk_res?;
        if chunk.is_empty() {
            continue;
        }
        root_hasher.update(&chunk);
        let chunk_hash = crypto::hash_bytes(&chunk);

        let mut frame = Vec::with_capacity(32 + chunk.len());
        frame.extend_from_slice(&chunk_hash);
        frame.extend_from_slice(&chunk);

        let encrypted = cipher.encrypt_chunk(chunk_idx, stream_id, &frame)?;
        stream.write_u64_le(chunk_idx).await?;
        stream.write_u32_le(encrypted.len() as u32).await?;
        stream.write_all(&encrypted).await?;

        progress.add_bytes(chunk.len() as u64);
        chunk_idx += 1;
    }

    // End-of-stream marker + root BLAKE3 hash
    stream.write_u64_le(u64::MAX).await?;
    stream.write_u32_le(0).await?;
    let root_hash = root_hasher.finalize();
    stream.write_all(root_hash.as_bytes()).await?;
    stream.flush().await?;
    progress.mark_done();

    Ok(())
}

struct ChannelWriter {
    tx: mpsc::Sender<Result<Vec<u8>>>,
    buf: Vec<u8>,
    chunk_size: usize,
}

impl ChannelWriter {
    fn new(tx: mpsc::Sender<Result<Vec<u8>>>, chunk_size: usize) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(chunk_size),
            chunk_size,
        }
    }

    fn flush_final(&mut self) -> std::io::Result<()> {
        if !self.buf.is_empty() {
            let data = std::mem::take(&mut self.buf);
            self.tx.blocking_send(Ok(data)).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "channel closed")
            })?;
        }
        Ok(())
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, mut src: &[u8]) -> std::io::Result<usize> {
        let total = src.len();
        while !src.is_empty() {
            let space = self.chunk_size - self.buf.len();
            let n = space.min(src.len());
            self.buf.extend_from_slice(&src[..n]);
            src = &src[n..];
            if self.buf.len() == self.chunk_size {
                let data = std::mem::replace(&mut self.buf, Vec::with_capacity(self.chunk_size));
                self.tx.blocking_send(Ok(data)).map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "channel closed")
                })?;
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Connects to the sender's TCP data plane and receives a file or directory.
pub async fn receive_from_sender(
    addr: SocketAddr,
    manifest: &TransferManifest,
    output_dir: &Path,
    streams: usize,
    show_progress: bool,
) -> Result<PathBuf> {
    fs::create_dir_all(output_dir)?;
    let target_path = output_dir.join(&manifest.name);

    if manifest.is_dir {
        receive_directory(addr, manifest, &target_path, show_progress).await?;
        return Ok(target_path);
    }

    let part_path = output_dir.join(format!("{}.part", manifest.name));
    let meta_path = output_dir.join(format!("{}.part.meta", manifest.name));

    // Handle zero-byte files cleanly
    if manifest.total_size == 0 {
        File::create(&target_path)?;
        return Ok(target_path);
    }

    // Load or initialize resume state
    let mut completed_set = HashSet::new();
    if part_path.exists() && meta_path.exists() {
        if let Ok(raw_meta) = fs::read_to_string(&meta_path) {
            if let Ok(meta) = serde_json::from_str::<ResumeMeta>(&raw_meta) {
                if meta.file_size == manifest.total_size
                    && meta.chunk_size == manifest.chunk_size
                    && meta.blake3_hex == manifest.blake3_hex
                {
                    for idx in meta.completed_chunks {
                        completed_set.insert(idx);
                    }
                }
            }
        }
    }

    // Pre-allocate .part file if needed
    {
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(&part_path)?;
        if f.metadata()?.len() != manifest.total_size {
            f.set_len(manifest.total_size)?;
        }
    }

    let missing_chunks: Vec<u64> = (0..manifest.total_chunks)
        .filter(|idx| !completed_set.contains(idx))
        .collect();

    let already_done_bytes = completed_set.len() as u64 * manifest.chunk_size as u64;
    let pb = if show_progress {
        let bar = ProgressBar::new(manifest.total_size);
        bar.set_style(
            ProgressStyle::with_template(
                "  {spinner:.cyan} [{bar:38.cyan/magenta}] {bytes}/{total_bytes} · {bytes_per_sec} · ETA {eta}",
            )?
            .progress_chars("█▓▒░ "),
        );
        bar.set_position(already_done_bytes.min(manifest.total_size));
        Some(bar)
    } else {
        None
    };

    let sender_pk = crypto::decode_hex_32(&manifest.sender_pubkey_hex)?;
    let queue = Arc::new(Mutex::new(missing_chunks));
    let completed = Arc::new(Mutex::new(completed_set));
    let worker_count = streams.max(1).min(manifest.total_chunks as usize).max(1);

    let mut handles = Vec::with_capacity(worker_count);
    for stream_id in 0..worker_count as u32 {
        let queue = Arc::clone(&queue);
        let completed = Arc::clone(&completed);
        let part_path = part_path.clone();
        let meta_path = meta_path.clone();
        let manifest = manifest.clone();
        let pb = pb.clone();

        handles.push(tokio::spawn(async move {
            receive_worker_stream(
                addr, stream_id, sender_pk, &manifest, &part_path, &meta_path, queue, completed, pb,
            )
            .await
        }));
    }

    for h in handles {
        h.await??;
    }

    if let Some(bar) = pb {
        bar.finish_with_message("verifying blake3");
    }

    // Verify full file BLAKE3 hash
    let actual_hash = crypto::hash_file(&part_path)?;
    let actual_hex = hex::encode(actual_hash);
    if actual_hex != manifest.blake3_hex {
        bail!(
            "BLAKE3 verification failed: expected {}, got {actual_hex}",
            manifest.blake3_hex
        );
    }

    if meta_path.exists() {
        let _ = fs::remove_file(&meta_path);
    }
    if target_path.exists() {
        let _ = fs::remove_file(&target_path);
    }
    fs::rename(&part_path, &target_path)?;

    Ok(target_path)
}

#[allow(clippy::too_many_arguments)]
async fn receive_worker_stream(
    addr: SocketAddr,
    stream_id: u32,
    sender_pk: [u8; 32],
    manifest: &TransferManifest,
    part_path: &Path,
    meta_path: &Path,
    queue: Arc<Mutex<Vec<u64>>>,
    completed: Arc<Mutex<HashSet<u64>>>,
    pb: Option<ProgressBar>,
) -> Result<()> {
    let mut stream = TcpStream::connect(addr).await?;
    let _ = stream.set_nodelay(true);

    let keypair = EphemeralKeypair::generate();
    let session_key = keypair.derive_session_key(&sender_pk, &manifest.transfer_id);
    let cipher = SessionCipher::new(&session_key);

    // Send handshake
    stream.write_all(WIRE_MAGIC).await?;
    stream.write_u8(WIRE_VERSION).await?;
    stream.write_u32_le(stream_id).await?;
    stream.write_all(&keypair.public_bytes()).await?;
    let code_bytes = manifest.transfer_id.as_bytes();
    stream.write_u16_le(code_bytes.len() as u16).await?;
    stream.write_all(code_bytes).await?;
    stream.flush().await?;

    let status = stream.read_u8().await?;
    if status != 0 {
        bail!("sender rejected handshake with status {status}");
    }

    let mut file = OpenOptions::new().write(true).open(part_path)?;

    loop {
        let next_chunk = {
            let mut q = queue.lock().map_err(|_| anyhow!("queue lock poisoned"))?;
            q.pop()
        };

        let Some(chunk_idx) = next_chunk else {
            stream.write_u64_le(u64::MAX).await?;
            stream.flush().await?;
            break;
        };

        stream.write_u64_le(chunk_idx).await?;
        stream.flush().await?;

        let enc_len = stream.read_u32_le().await? as usize;
        let max_frame = manifest.chunk_size.saturating_add(4096);
        if enc_len > max_frame {
            bail!("encrypted chunk frame too large: {enc_len} > {max_frame}");
        }
        let mut enc_buf = vec![0u8; enc_len];
        stream.read_exact(&mut enc_buf).await?;

        let frame = cipher.decrypt_chunk(chunk_idx, stream_id, &enc_buf)?;
        if frame.len() < 33 {
            bail!("corrupt chunk frame");
        }
        let flag = frame[0];
        let expected_hash: [u8; 32] = frame[1..33].try_into()?;
        let payload = &frame[33..];

        let plaintext = if flag == 1 {
            zstd::bulk::decompress(payload, manifest.chunk_size * 2)
                .context("zstd decompression failed")?
        } else {
            payload.to_vec()
        };

        let actual_hash = crypto::hash_bytes(&plaintext);
        if actual_hash != expected_hash {
            bail!("chunk {chunk_idx} BLAKE3 mismatch");
        }

        let offset = chunk_idx * manifest.chunk_size as u64;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&plaintext)?;

        if let Some(ref bar) = pb {
            bar.inc(plaintext.len() as u64);
        }

        // Persist resume checkpoint every 8 chunks to minimize overhead
        let should_flush_meta = {
            let mut set = completed
                .lock()
                .map_err(|_| anyhow!("completed lock poisoned"))?;
            set.insert(chunk_idx);
            set.len() % 8 == 0
        };

        if should_flush_meta {
            let snapshot = {
                let set = completed
                    .lock()
                    .map_err(|_| anyhow!("completed lock poisoned"))?;
                ResumeMeta {
                    file_size: manifest.total_size,
                    chunk_size: manifest.chunk_size,
                    blake3_hex: manifest.blake3_hex.clone(),
                    completed_chunks: set.iter().copied().collect(),
                }
            };
            let json = serde_json::to_string(&snapshot)?;
            let _ = fs::write(meta_path, json);
        }
    }

    file.flush()?;
    Ok(())
}

async fn receive_directory(
    addr: SocketAddr,
    manifest: &TransferManifest,
    target_dir: &Path,
    show_progress: bool,
) -> Result<()> {
    fs::create_dir_all(target_dir)?;
    let mut stream = TcpStream::connect(addr).await?;
    let _ = stream.set_nodelay(true);

    let sender_pk = crypto::decode_hex_32(&manifest.sender_pubkey_hex)?;
    let keypair = EphemeralKeypair::generate();
    let session_key = keypair.derive_session_key(&sender_pk, &manifest.transfer_id);
    let cipher = SessionCipher::new(&session_key);

    let stream_id = 0u32;
    stream.write_all(WIRE_MAGIC).await?;
    stream.write_u8(WIRE_VERSION).await?;
    stream.write_u32_le(stream_id).await?;
    stream.write_all(&keypair.public_bytes()).await?;
    let code_bytes = manifest.transfer_id.as_bytes();
    stream.write_u16_le(code_bytes.len() as u16).await?;
    stream.write_all(code_bytes).await?;
    stream.flush().await?;

    let status = stream.read_u8().await?;
    if status != 0 {
        bail!("sender rejected handshake with status {status}");
    }

    let pb = if show_progress {
        let bar = ProgressBar::new_spinner();
        bar.set_style(ProgressStyle::with_template(
            "  {spinner:.cyan} streaming spectral archive ({bytes} · {bytes_per_sec})",
        )?);
        Some(bar)
    } else {
        None
    };

    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(16);
    let dest = target_dir.to_path_buf();
    let compressed = manifest.compressed;

    let unpack_handle = std::thread::spawn(move || -> Result<()> {
        let reader = ChannelReader::new(rx);
        if compressed {
            let decoder = zstd::Decoder::new(reader)?;
            let mut archive = tar::Archive::new(decoder);
            archive.unpack(&dest)?;
        } else {
            let mut archive = tar::Archive::new(reader);
            archive.unpack(&dest)?;
        }
        Ok(())
    });

    let mut root_hasher = blake3::Hasher::new();

    loop {
        let chunk_idx = stream.read_u64_le().await?;
        let enc_len = stream.read_u32_le().await? as usize;
        let max_frame = DEFAULT_CHUNK_SIZE.saturating_add(4096);
        if enc_len > max_frame {
            bail!("encrypted directory frame too large: {enc_len} > {max_frame}");
        }

        if chunk_idx == u64::MAX && enc_len == 0 {
            let mut expected_root = [0u8; 32];
            stream.read_exact(&mut expected_root).await?;
            let actual_root = root_hasher.finalize();
            if actual_root.as_bytes() != &expected_root {
                bail!("directory stream root BLAKE3 mismatch");
            }
            break;
        }

        let mut enc_buf = vec![0u8; enc_len];
        stream.read_exact(&mut enc_buf).await?;

        let frame = cipher.decrypt_chunk(chunk_idx, stream_id, &enc_buf)?;
        if frame.len() < 32 {
            bail!("corrupt directory frame");
        }
        let expected_hash: [u8; 32] = frame[..32].try_into()?;
        let payload = frame[32..].to_vec();
        if crypto::hash_bytes(&payload) != expected_hash {
            bail!("directory chunk {chunk_idx} BLAKE3 mismatch");
        }
        root_hasher.update(&payload);
        if let Some(ref bar) = pb {
            bar.inc(payload.len() as u64);
        }
        tx.send(payload)
            .map_err(|_| anyhow!("unpack thread terminated prematurely"))?;
    }

    drop(tx);
    unpack_handle
        .join()
        .map_err(|_| anyhow!("unpack thread panicked"))??;

    if let Some(bar) = pb {
        bar.finish_with_message("directory unpacked & verified");
    }
    Ok(())
}

struct ChannelReader {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    current: Vec<u8>,
    pos: usize,
}

impl ChannelReader {
    fn new(rx: std::sync::mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            rx,
            current: Vec::new(),
            pos: 0,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
        while self.pos >= self.current.len() {
            match self.rx.recv() {
                Ok(buf) => {
                    self.current = buf;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let avail = self.current.len() - self.pos;
        let n = avail.min(dst.len());
        dst[..n].copy_from_slice(&self.current[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[tokio::test]
    async fn test_parallel_file_transfer_and_resume() {
        let tmp = std::env::temp_dir().join(format!("ghostshare_test_{}", rand::random::<u32>()));
        let src_dir = tmp.join("src");
        let dst_dir = tmp.join("dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        // 3.5 MiB test file (4 chunks)
        let src_file = src_dir.join("payload.bin");
        let mut data = vec![0u8; 3 * 1024 * 1024 + 512 * 1024];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        fs::write(&src_file, &data).unwrap();

        let keypair = Arc::new(EphemeralKeypair::generate());
        let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp_port = tcp_listener.local_addr().unwrap().port();
        let manifest = prepare_manifest(
            &src_file,
            "test-code".to_string(),
            true,
            4,
            keypair.public_hex(),
            tcp_port,
        )
        .unwrap();

        let progress = Arc::new(TransferProgress::new(manifest.total_size));
        let server_task = tokio::spawn(run_sender_tcp(
            tcp_listener,
            src_file.clone(),
            manifest.clone(),
            Arc::clone(&keypair),
            Arc::clone(&progress),
        ));

        // Simulate partial .part + .part.meta with chunk 0 & 1 already completed
        let part_path = dst_dir.join("payload.bin.part");
        let meta_path = dst_dir.join("payload.bin.part.meta");
        {
            let mut f = File::create(&part_path).unwrap();
            f.set_len(manifest.total_size).unwrap();
            f.seek(SeekFrom::Start(0)).unwrap();
            f.write_all(&data[..2 * DEFAULT_CHUNK_SIZE]).unwrap();
        }
        let resume_meta = ResumeMeta {
            file_size: manifest.total_size,
            chunk_size: manifest.chunk_size,
            blake3_hex: manifest.blake3_hex.clone(),
            completed_chunks: vec![0, 1],
        };
        fs::write(&meta_path, serde_json::to_string(&resume_meta).unwrap()).unwrap();

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), tcp_port);
        let received = receive_from_sender(addr, &manifest, &dst_dir, 4, false)
            .await
            .unwrap();

        assert_eq!(
            crypto::hash_file(&received).unwrap(),
            crypto::hash_bytes(&data)
        );
        assert!(!meta_path.exists());

        server_task.abort();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_directory_streaming_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("ghostshare_dir_{}", rand::random::<u32>()));
        let src_dir = tmp.join("folder");
        let nested = src_dir.join("nested");
        let dst_dir = tmp.join("out");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        fs::write(src_dir.join("a.txt"), b"hello ghostshare").unwrap();
        fs::write(nested.join("b.bin"), vec![42u8; 256 * 1024]).unwrap();

        let keypair = Arc::new(EphemeralKeypair::generate());
        let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp_port = tcp_listener.local_addr().unwrap().port();
        let manifest = prepare_manifest(
            &src_dir,
            "dir-code".to_string(),
            true,
            1,
            keypair.public_hex(),
            tcp_port,
        )
        .unwrap();

        let progress = Arc::new(TransferProgress::new(manifest.total_size));
        let server_task = tokio::spawn(run_sender_tcp(
            tcp_listener,
            src_dir.clone(),
            manifest.clone(),
            Arc::clone(&keypair),
            Arc::clone(&progress),
        ));

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), tcp_port);
        let received_dir = receive_from_sender(addr, &manifest, &dst_dir, 1, false)
            .await
            .unwrap();

        assert_eq!(
            fs::read(received_dir.join("a.txt")).unwrap(),
            b"hello ghostshare"
        );
        assert_eq!(
            fs::read(received_dir.join("nested/b.bin")).unwrap(),
            vec![42u8; 256 * 1024]
        );

        server_task.abort();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_oversized_frame_rejected_without_oom() {
        let tmp = std::env::temp_dir().join(format!("ghostshare_oom_{}", rand::random::<u32>()));
        fs::create_dir_all(&tmp).unwrap();

        let keypair = EphemeralKeypair::generate();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // Malicious sender sends status=0 followed by chunk_idx=0 and enc_len=u32::MAX (4 GiB)
        let malicious_sender = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut hdr = [0u8; 4 + 1 + 4 + 32 + 2];
            stream.read_exact(&mut hdr).await.unwrap();
            let code_len = u16::from_le_bytes([hdr[41], hdr[42]]) as usize;
            let mut code = vec![0u8; code_len];
            stream.read_exact(&mut code).await.unwrap();
            stream.write_u8(0).await.unwrap();
            let _ = stream.read_u64_le().await;
            stream.write_u32_le(u32::MAX).await.unwrap();
            stream.flush().await.unwrap();
        });

        let manifest = TransferManifest {
            transfer_id: "oom-test".to_string(),
            name: "bad.bin".to_string(),
            is_dir: false,
            total_size: 1024,
            chunk_size: DEFAULT_CHUNK_SIZE,
            total_chunks: 1,
            blake3_hex: "00".repeat(32),
            compressed: false,
            sender_pubkey_hex: keypair.public_hex(),
            tcp_port: port,
            streams: 1,
        };

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        let res = receive_from_sender(addr, &manifest, &tmp, 1, false).await;
        assert!(res.is_err());

        malicious_sender.abort();
        let _ = fs::remove_dir_all(&tmp);
    }
}
