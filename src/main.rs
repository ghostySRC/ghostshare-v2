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
            paths,
            text,
            streams,
            port,
            compress,
            no_qr,
            once,
            pin,
        } => cmd_send(paths, text, streams, port, compress, no_qr, once, pin).await,
        Commands::Receive {
            target,
            web,
            port,
            output,
            streams,
        } => {
            if web {
                let out = output.unwrap_or_else(default_web_output_dir);
                cmd_receive_web(out, port).await
            } else if let Some(target) = target {
                let out = output.unwrap_or_else(|| PathBuf::from("."));
                cmd_receive(target, out, streams).await
            } else {
                bail!("provide a <TARGET> URL or pass --web to receive files from a phone/browser");
            }
        }
        Commands::Bench {
            size_mb,
            streams,
            compress,
        } => bench::run_benchmark(size_mb, streams, compress).await,
        Commands::Setup => cmd_setup(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn cmd_send(
    paths: Vec<PathBuf>,
    text: Option<String>,
    streams: usize,
    http_port: u16,
    compress: bool,
    no_qr: bool,
    once: bool,
    pin: Option<String>,
) -> Result<()> {
    let keypair = Arc::new(EphemeralKeypair::generate());
    let transfer_id = crypto::generate_transfer_code();

    let mut temp_dir_to_cleanup: Option<PathBuf> = None;
    let text_preview = text.clone();

    let path = if let Some(ref snippet) = text {
        let dir = std::env::temp_dir().join(format!("ghostshare_text_{transfer_id}"));
        std::fs::create_dir_all(&dir)?;
        let note_path = dir.join("note.txt");
        std::fs::write(&note_path, snippet.as_bytes())?;
        temp_dir_to_cleanup = Some(dir);
        note_path
    } else if paths.len() == 1 {
        paths[0].clone()
    } else {
        let dir = std::env::temp_dir().join(format!("ghostshare_bundle_{transfer_id}"));
        std::fs::create_dir_all(&dir)?;
        for src in &paths {
            let name = src
                .file_name()
                .ok_or_else(|| anyhow::anyhow!("invalid path: {}", src.display()))?;
            let dst = dir.join(name);
            if src.is_dir() {
                copy_dir_recursive(src, &dst)?;
            } else if std::fs::hard_link(src, &dst).is_err() {
                std::fs::copy(src, &dst)?;
            }
        }
        temp_dir_to_cleanup = Some(dir.clone());
        dir
    };

    let tcp_listener = TcpListener::bind("0.0.0.0:0").await?;
    let tcp_port = tcp_listener.local_addr()?.port();

    let http_listener = TcpListener::bind(("0.0.0.0", http_port)).await?;
    let actual_http_port = http_listener.local_addr()?.port();

    let lan_ip = local_ip_address::local_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string());
    let fp = crypto::pubkey_fingerprint(&keypair.public_hex());
    let share_url = format!("http://{lan_ip}:{actual_http_port}/{transfer_id}?fp={fp}");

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
    if pin.is_some() {
        theme::print_kv("pin", "enabled (required on web dropzone)", theme::VIOLET);
    }
    if once {
        theme::print_kv("mode", "one-shot (--once)", theme::MIST);
    }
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

    let shutdown = if once {
        Some(Arc::new(tokio::sync::Notify::new()))
    } else {
        None
    };

    let state = server::ServerState {
        manifest,
        source: path,
        share_url,
        progress,
        pin,
        failed_pins: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        text_preview,
        shutdown: shutdown.clone(),
    };
    let router = server::build_router(state);

    if let Some(notify) = shutdown {
        axum::serve(http_listener, router)
            .with_graceful_shutdown(async move {
                notify.notified().await;
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            })
            .await?;
    } else {
        axum::serve(http_listener, router).await?;
    }

    if let Some(h) = anim_handle {
        h.abort();
    }
    tcp_handle.abort();
    if let Some(dir) = temp_dir_to_cleanup {
        let _ = std::fs::remove_dir_all(dir);
    }
    Ok(())
}

fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else if std::fs::hard_link(entry.path(), &target).is_err() {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

#[cfg(windows)]
fn windows_downloads_dir() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // FOLDERID_Downloads: {374DE290-123F-4565-9164-39C4925E467B}
    const FOLDERID_DOWNLOADS: Guid = Guid {
        data1: 0x374DE290,
        data2: 0x123F,
        data3: 0x4565,
        data4: [0x91, 0x64, 0x39, 0xC4, 0x92, 0x5E, 0x46, 0x7B],
    };

    #[link(name = "shell32")]
    extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            dw_flags: u32,
            h_token: *mut core::ffi::c_void,
            ppsz_path: *mut *mut u16,
        ) -> i32;
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(pv: *mut core::ffi::c_void);
    }

    let mut ptr: *mut u16 = std::ptr::null_mut();
    let hr = unsafe {
        SHGetKnownFolderPath(&FOLDERID_DOWNLOADS, 0, std::ptr::null_mut(), &mut ptr)
    };
    if hr != 0 || ptr.is_null() {
        if !ptr.is_null() {
            unsafe { CoTaskMemFree(ptr.cast()) };
        }
        return None;
    }
    let len = unsafe {
        let mut n = 0;
        while *ptr.add(n) != 0 {
            n += 1;
        }
        n
    };
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    let path = PathBuf::from(OsString::from_wide(slice));
    unsafe { CoTaskMemFree(ptr.cast()) };
    path.is_dir().then_some(path)
}

fn default_web_output_dir() -> PathBuf {
    #[cfg(windows)]
    if let Some(dir) = windows_downloads_dir() {
        return dir;
    }

    if let Some(dir) = std::env::var_os("XDG_DOWNLOAD_DIR") {
        let p = PathBuf::from(dir);
        if p.is_dir() {
            return p;
        }
    }

    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    if let Some(home) = home {
        let downloads = PathBuf::from(home).join("Downloads");
        if downloads.is_dir() {
            return downloads;
        }
    }
    PathBuf::from(".")
}

fn display_clean_path(path: &std::path::Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = resolved.display().to_string();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

async fn cmd_receive_web(output: PathBuf, http_port: u16) -> Result<()> {
    std::fs::create_dir_all(&output)?;
    let transfer_id = crypto::generate_transfer_code();
    let http_listener = TcpListener::bind(("0.0.0.0", http_port)).await?;
    let actual_port = http_listener.local_addr()?.port();
    let lan_ip = local_ip_address::local_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string());
    let share_url = format!("http://{lan_ip}:{actual_port}/{transfer_id}");

    let progress = Arc::new(TransferProgress::new(0));

    theme::print_logo();
    theme::print_kv("mode", "receive (web upload dropzone)", theme::ECTO);
    theme::print_kv("save to", &display_clean_path(&output), theme::BONE);
    theme::print_kv("dropzone", &share_url, theme::CYAN);

    println!();
    for line in server::render_terminal_qr(&share_url).lines() {
        println!("  {line}");
    }
    println!();

    let anim_handle = theme::spawn_ghost_animator(Arc::clone(&progress));

    let state = server::UploadServerState {
        transfer_id,
        output_dir: output,
        share_url,
        progress,
    };
    let router = server::build_upload_router(state);
    axum::serve(http_listener, router).await?;

    if let Some(h) = anim_handle {
        h.abort();
    }
    Ok(())
}

async fn cmd_receive(target: String, output: PathBuf, streams: usize) -> Result<()> {
    let (host, http_port, expected_fp) = parse_target(&target)?;
    theme::print_logo();
    theme::print_ghost_frame(0);
    println!();
    theme::print_status(
        "~",
        &format!("connecting to {host}:{http_port}..."),
        theme::CYAN,
    );

    let manifest = server::fetch_manifest_http(&host, http_port).await?;
    if let Some(ref fp) = expected_fp {
        let actual_fp = crypto::pubkey_fingerprint(&manifest.sender_pubkey_hex);
        if &actual_fp != fp {
            bail!(
                "MITM / key mismatch: sender key fingerprint {actual_fp} does not match expected {fp}"
            );
        }
        theme::print_kv("key fp", &format!("{actual_fp} (verified)"), theme::ECTO);
    }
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

    #[cfg(windows)]
    {
        if ensure_windows_firewall() {
            theme::print_status(
                "✓",
                "Windows Firewall inbound rule ready for Private networks",
                theme::ECTO,
            );
        } else {
            theme::print_status(
                "i",
                "Windows Firewall rule skipped (run as Administrator if phones cannot connect)",
                theme::MIST,
            );
        }
    }
    Ok(())
}

#[cfg(windows)]
fn ensure_windows_firewall() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let show = std::process::Command::new("netsh")
        .args(["advfirewall", "firewall", "show", "rule", "name=ghostshare"])
        .output();
    if let Ok(out) = show {
        if out.status.success() {
            return true;
        }
    }
    let prog = format!("program={}", exe.display());
    std::process::Command::new("netsh")
        .args([
            "advfirewall",
            "firewall",
            "add",
            "rule",
            "name=ghostshare",
            "dir=in",
            "action=allow",
            &prog,
            "enable=yes",
            "profile=private",
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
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

fn parse_target(target: &str) -> Result<(String, u16, Option<String>)> {
    let trimmed = target
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    let expected_fp = trimmed
        .split(['?', '#'])
        .skip(1)
        .flat_map(|q| q.split('&'))
        .find_map(|kv| kv.strip_prefix("fp="))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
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
    Ok((host.to_string(), port, expected_fp))
}
