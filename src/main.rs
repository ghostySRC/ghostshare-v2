mod bench;
mod cli;
mod crypto;
mod server;
mod transfer;

use anyhow::{bail, Result};
use clap::Parser;
use cli::{Cli, Commands};
use crypto::EphemeralKeypair;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::net::TcpListener;
use transfer::{prepare_manifest, receive_from_sender, run_sender_tcp, TransferProgress};

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Send {
            path,
            streams,
            port,
            compress,
            no_qr,
        } => cmd_send(path, streams, port, compress, no_qr).await,
        Commands::Receive {
            target,
            output,
            streams,
        } => cmd_receive(target, output, streams).await,
        Commands::Bench {
            size_mb,
            streams,
            compress,
        } => bench::run_benchmark(size_mb, streams, compress).await,
    }
}

async fn cmd_send(
    path: PathBuf,
    streams: usize,
    http_port: u16,
    compress: bool,
    no_qr: bool,
) -> Result<()> {
    let keypair = Arc::new(EphemeralKeypair::generate());
    let transfer_id = crypto::generate_transfer_code();

    let tcp_listener = TcpListener::bind("0.0.0.0:0").await?;
    let tcp_port = tcp_listener.local_addr()?.port();

    let http_listener = TcpListener::bind(("0.0.0.0", http_port)).await?;
    let actual_http_port = http_listener.local_addr()?.port();

    let lan_ip = local_ip_address::local_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string());
    let share_url = format!("http://{lan_ip}:{actual_http_port}/{transfer_id}");

    let manifest = prepare_manifest(
        &path,
        transfer_id.clone(),
        compress,
        streams,
        keypair.public_hex(),
        tcp_port,
    )?;

    let progress = Arc::new(TransferProgress::new(manifest.total_size));

    println!("ghostshare v{}", env!("CARGO_PKG_VERSION"));
    println!("payload    : {}", manifest.name);
    println!("size       : {} bytes", manifest.total_size);
    if !manifest.blake3_hex.is_empty() {
        println!("blake3     : {}", manifest.blake3_hex);
    }
    println!("encryption : X25519 + ChaCha20-Poly1305");
    println!("dropzone   : {share_url}");
    println!("receive    : ghostshare receive {share_url}");

    if !no_qr {
        println!();
        print!("{}", server::render_terminal_qr(&share_url));
    }
    println!("waiting for receiver (Ctrl+C to stop)...");

    let tcp_handle = tokio::spawn(run_sender_tcp(
        tcp_listener,
        path.clone(),
        manifest.clone(),
        Arc::clone(&keypair),
        Arc::clone(&progress),
    ));

    let state = server::ServerState {
        manifest,
        source: path,
        share_url,
        progress,
    };
    let router = server::build_router(state);

    axum::serve(http_listener, router).await?;
    tcp_handle.abort();
    Ok(())
}

async fn cmd_receive(target: String, output: PathBuf, streams: usize) -> Result<()> {
    let (host, http_port) = parse_target(&target)?;
    println!("connecting to {host}:{http_port}...");

    let manifest = server::fetch_manifest_http(&host, http_port).await?;
    println!("payload    : {}", manifest.name);
    println!("size       : {} bytes", manifest.total_size);
    println!("streams    : {streams}");

    let ip: IpAddr = tokio::net::lookup_host(format!("{host}:{http_port}"))
        .await?
        .next()
        .ok_or_else(|| anyhow::anyhow!("failed to resolve host {host}"))?
        .ip();
    let tcp_addr = SocketAddr::new(ip, manifest.tcp_port);

    let start = Instant::now();
    let saved_path = receive_from_sender(tcp_addr, &manifest, &output, streams, true).await?;
    let elapsed = start.elapsed().as_secs_f64().max(0.001);
    let mbps = (manifest.total_size as f64 / (1024.0 * 1024.0)) / elapsed;

    println!(
        "verified & saved to {} ({:.2} MB/s)",
        saved_path.display(),
        mbps
    );
    Ok(())
}

fn parse_target(target: &str) -> Result<(String, u16)> {
    let trimmed = target
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    let host_port = trimmed.split('/').next().unwrap_or(trimmed);
    let mut parts = host_port.split(':');
    let host = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("invalid target URL: {target}"))?;
    let port_str = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing port in target URL: {target}"))?;
    let port: u16 = port_str.parse()?;
    if parts.next().is_some() {
        bail!("invalid target format: {target}");
    }
    Ok((host.to_string(), port))
}
