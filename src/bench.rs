use crate::crypto::{self, EphemeralKeypair};
use crate::theme;
use crate::transfer::{prepare_manifest, receive_from_sender, run_sender_tcp, TransferProgress};
use anyhow::Result;
use std::fs::{self, File};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;
use sysinfo::{Pid, ProcessRefreshKind, RefreshKind, System};
use tokio::net::TcpListener;

/// Runs a loopback end-to-end encrypted transfer benchmark and prints throughput + footprint.
pub async fn run_benchmark(size_mb: usize, streams: usize, compress: bool) -> Result<()> {
    let total_bytes = size_mb * 1024 * 1024;
    let tmp = std::env::temp_dir().join(format!("ghostshare_bench_{}", rand::random::<u32>()));
    let src_dir = tmp.join("src");
    let dst_dir = tmp.join("dst");
    fs::create_dir_all(&src_dir)?;
    fs::create_dir_all(&dst_dir)?;

    let src_file = src_dir.join("bench_payload.bin");
    theme::print_logo();
    theme::print_ghost_frame(0);
    println!();
    theme::print_status(
        "~",
        &format!(
            "generating {size_mb} MiB test payload (streams={streams}, compress={compress})..."
        ),
        theme::CYAN,
    );

    // Generate pseudo-random pattern fast
    {
        let mut f = File::create(&src_file)?;
        let mut block = vec![0u8; 1024 * 1024];
        for (i, b) in block.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(31) ^ (i >> 3)) & 0xff) as u8;
        }
        for _ in 0..size_mb {
            f.write_all(&block)?;
        }
        f.flush()?;
    }

    let mut sys = System::new_with_specifics(
        RefreshKind::new().with_processes(ProcessRefreshKind::everything()),
    );
    let pid = Pid::from_u32(std::process::id());

    let keypair = Arc::new(EphemeralKeypair::generate());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let tcp_port = listener.local_addr()?.port();

    let manifest = prepare_manifest(
        &src_file,
        "bench-session".to_string(),
        compress,
        streams,
        keypair.public_hex(),
        tcp_port,
    )?;

    let progress = Arc::new(TransferProgress::new(manifest.total_size));
    let server_task = tokio::spawn(run_sender_tcp(
        listener,
        src_file.clone(),
        manifest.clone(),
        Arc::clone(&keypair),
        Arc::clone(&progress),
    ));

    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), tcp_port);
    let start = Instant::now();
    let received = receive_from_sender(addr, &manifest, &dst_dir, streams, true).await?;
    let elapsed = start.elapsed();

    sys.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[pid]),
        ProcessRefreshKind::everything(),
    );

    let actual_hash = crypto::hash_file(&received)?;
    let expected_hash = crypto::decode_hex_32(&manifest.blake3_hex)?;
    assert_eq!(actual_hash, expected_hash, "benchmark BLAKE3 mismatch");

    let mb_per_sec = (total_bytes as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64();
    let gbps = (total_bytes as f64 * 8.0 / 1_000_000_000.0) / elapsed.as_secs_f64();

    let (rss_mb, cpu_pct) = sys
        .process(pid)
        .map(|p| (p.memory() as f64 / (1024.0 * 1024.0), p.cpu_usage()))
        .unwrap_or((0.0, 0.0));

    println!();
    theme::print_status("✓", "ghostshare benchmark complete", theme::ECTO);
    theme::print_kv("payload", &format!("{size_mb} MiB"), theme::BONE);
    theme::print_kv("streams", &streams.to_string(), theme::VIOLET);
    theme::print_kv(
        "compression",
        if compress { "zstd" } else { "none" },
        theme::MIST,
    );
    theme::print_kv(
        "encryption",
        "X25519 + ChaCha20-Poly1305 + BLAKE3",
        theme::ECTO,
    );
    theme::print_kv(
        "elapsed",
        &format!("{:.3} s", elapsed.as_secs_f64()),
        theme::BONE,
    );
    theme::print_kv(
        "throughput",
        &format!("{mb_per_sec:.2} MB/s ({gbps:.2} Gbps)"),
        theme::CYAN,
    );
    theme::print_kv("peak rss", &format!("{rss_mb:.2} MiB"), theme::MIST);
    theme::print_kv("cpu usage", &format!("{cpu_pct:.1}%"), theme::MIST);
    theme::print_kv(
        "blake3",
        &format!("{} (verified)", manifest.blake3_hex),
        theme::ECTO,
    );

    server_task.abort();
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}
