mod bench;
mod cli;
mod crypto;
mod server;
mod theme;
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
    theme::init();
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
        Commands::Setup => cmd_setup(),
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

    theme::print_logo();

    // Auto-install Windows Explorer "Send to -> Ghostshare" shortcut on first run
    if let Ok(Some(shortcut_path)) = ensure_windows_sendto(false) {
        theme::print_status(
            "+",
            &format!(
                "installed Windows 'Send to -> Ghostshare' ({})",
                shortcut_path.display()
            ),
            theme::ECTO,
        );
    }

    let size_pretty = format!(
        "{} ({})",
        format_bytes(manifest.total_size),
        manifest.total_size
    );
    theme::print_kv("payload", &manifest.name, theme::BONE);
    theme::print_kv("size", &size_pretty, theme::CYAN);
    if !manifest.blake3_hex.is_empty() {
        theme::print_kv("blake3", &manifest.blake3_hex, theme::MIST);
    }
    theme::print_kv("encryption", "X25519 + ChaCha20-Poly1305", theme::ECTO);
    theme::print_kv("dropzone", &share_url, theme::CYAN);
    theme::print_kv(
        "receive",
        &format!("ghostshare receive {share_url}"),
        theme::VIOLET,
    );

    if !no_qr {
        println!();
        for line in server::render_terminal_qr(&share_url).lines() {
            println!("  {line}");
        }
    }
    println!();
    let anim_handle = theme::spawn_ghost_animator(Arc::clone(&progress));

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
    if let Some(h) = anim_handle {
        h.abort();
    }
    tcp_handle.abort();
    Ok(())
}

async fn cmd_receive(target: String, output: PathBuf, streams: usize) -> Result<()> {
    let (host, http_port) = parse_target(&target)?;
    theme::print_logo();
    theme::print_ghost_frame(0);
    println!();
    theme::print_status(
        "~",
        &format!("connecting to {host}:{http_port}..."),
        theme::CYAN,
    );

    let manifest = server::fetch_manifest_http(&host, http_port).await?;
    theme::print_kv("payload", &manifest.name, theme::BONE);
    theme::print_kv(
        "size",
        &format!(
            "{} ({} bytes)",
            format_bytes(manifest.total_size),
            manifest.total_size
        ),
        theme::CYAN,
    );
    theme::print_kv("streams", &streams.to_string(), theme::VIOLET);
    println!();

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

    println!();
    theme::print_status(
        "✓",
        &format!(
            "verified & saved to {} ({:.2} MB/s)",
            saved_path.display(),
            mbps
        ),
        theme::ECTO,
    );
    Ok(())
}

fn cmd_setup() -> Result<()> {
    theme::print_logo();
    theme::print_ghost_frame(0);
    println!();
    match ensure_windows_sendto(true)? {
        Some(path) => {
            theme::print_status(
                "✓",
                &format!(
                    "Windows 'Send to -> Ghostshare' shortcut ready at {}",
                    path.display()
                ),
                theme::ECTO,
            );
        }
        None => {
            theme::print_status(
                "i",
                "no OS-specific shortcuts needed on this platform",
                theme::MIST,
            );
        }
    }
    Ok(())
}

fn ensure_windows_sendto(force: bool) -> Result<Option<PathBuf>> {
    #[cfg(windows)]
    {
        let Some(appdata) = std::env::var_os("APPDATA") else {
            return Ok(None);
        };
        let sendto_dir = PathBuf::from(&appdata)
            .join("Microsoft")
            .join("Windows")
            .join("SendTo");
        if !sendto_dir.exists() {
            return Ok(None);
        }
        let shortcut_path = sendto_dir.join("Ghostshare.lnk");
        if shortcut_path.exists() && !force {
            return Ok(None);
        }

        // Write embedded ghost.ico to %APPDATA%\ghostshare\ghost.ico for the shortcut icon
        let icon_dir = PathBuf::from(&appdata).join("ghostshare");
        let _ = std::fs::create_dir_all(&icon_dir);
        let icon_path = icon_dir.join("ghost.ico");
        const GHOST_ICO: &[u8] = include_bytes!("../assets/ghost.ico");
        let _ = std::fs::write(&icon_path, GHOST_ICO);

        let ps_script = format!(
            "$ws = New-Object -ComObject WScript.Shell; \
             $s = $ws.CreateShortcut('{}'); \
             $s.TargetPath = 'powershell.exe'; \
             $s.Arguments = '-NoExit -Command \"ghostshare send\"'; \
             $s.IconLocation = '{},0'; \
             $s.Description = 'Send file or folder with ghostshare'; \
             $s.Save()",
            shortcut_path.display().to_string().replace('\'', "''"),
            icon_path.display().to_string().replace('\'', "''"),
        );

        let status = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps_script])
            .status()?;

        if status.success() && shortcut_path.exists() {
            return Ok(Some(shortcut_path));
        }
        bail!("failed to create Windows SendTo shortcut");
    }
    #[cfg(not(windows))]
    {
        let _ = force;
        Ok(None)
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes == 0 {
        return "0 B".to_string();
    }
    let exp = (bytes as f64).log(1024.0).floor() as usize;
    let idx = exp.min(UNITS.len() - 1);
    let val = bytes as f64 / 1024f64.powi(idx as i32);
    format!("{val:.2} {}", UNITS[idx])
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
