use crate::transfer::TransferProgress;
use std::env;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub const RESET: &str = "\x1b[0m";

// Spooky / ghostly 256-color ANSI palette
pub const CYAN: &str = "\x1b[38;5;87m";
pub const VIOLET: &str = "\x1b[38;5;141m";
pub const ECTO: &str = "\x1b[38;5;121m";
pub const MIST: &str = "\x1b[38;5;245m";
pub const BONE: &str = "\x1b[38;5;255m";

static VT_ENABLED: AtomicBool = AtomicBool::new(false);

/// Enables ANSI/VT escape sequences on Windows consoles so colors and in-place
/// cursor-up sprite animation render cleanly in PowerShell 5.1 / conhost.
pub fn init() {
    #[cfg(windows)]
    {
        const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
        const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

        #[link(name = "kernel32")]
        extern "system" {
            fn GetStdHandle(n_std_handle: u32) -> isize;
            fn GetConsoleMode(h_console_handle: isize, lp_mode: *mut u32) -> i32;
            fn SetConsoleMode(h_console_handle: isize, dw_mode: u32) -> i32;
        }

        unsafe {
            let handle = GetStdHandle(STD_OUTPUT_HANDLE);
            if handle != 0 && handle != -1 {
                let mut mode: u32 = 0;
                if GetConsoleMode(handle, &mut mode) != 0
                    && ((mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
                        || SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0)
                {
                    VT_ENABLED.store(true, Ordering::Relaxed);
                    return;
                }
            }
        }
        VT_ENABLED.store(false, Ordering::Relaxed);
    }
    #[cfg(not(windows))]
    {
        VT_ENABLED.store(true, Ordering::Relaxed);
    }
}

pub const GHOST_FRAMES: [&[&str]; 5] = [
    &[
        r"        ___",
        r"      _/ ..\",
        r"     ( \  0/__",
        r"      \    \__)",
        r"      /     \",
        r"     /      _\",
        r#"    `"""""``"#,
    ],
    &[
        r"        ___",
        r"      _/ oo\",
        r"     ( \  -/__",
        r"      \    \__)",
        r"      /     \",
        r"     /      _\",
        r#"    `"""""``"#,
    ],
    &[
        r"        ___",
        r"      _/ @@\",
        r"     ( \  O/__",
        r"      \    \__)",
        r"      /     \",
        r"     /      _\",
        r#"    `"""""``"#,
    ],
    &[
        r"        ___",
        r"      _/ 66\",
        r"     ( \  ^/__",
        r"      \    \__)",
        r"      /     \",
        r"     /      _\",
        r#"    `"""""``"#,
    ],
    &[
        r"        ___",
        r#"      _/  "\"#,
        r"     ( \  ~/__",
        r"      \    \__)",
        r"      /     \",
        r"     /      _\",
        r#"    `"""""``"#,
    ],
];

const LOGO_LINES: [&str; 5] = [
    r"     _           _           _               ",
    r" ___| |_ ___ ___| |_ _ _ ___| |_ ___ ___ ___ ",
    r"| . |   | . |_ -|  _| | |_ -|   | .'|  _| -_|",
    r"|_  |_|_|___|___|_| |_  |___|_|_|__,|_| |___|",
    r"|___|               |___|                    ",
];

pub fn use_color() -> bool {
    VT_ENABLED.load(Ordering::Relaxed) && env::var_os("NO_COLOR").is_none()
}

/// Prints the ASCII logo and version tagline.
pub fn print_logo() {
    let ver = env!("CARGO_PKG_VERSION");
    println!();
    if use_color() {
        for (i, line) in LOGO_LINES.iter().enumerate() {
            let color = if i < 2 {
                CYAN
            } else if i < 4 {
                VIOLET
            } else {
                MIST
            };
            println!("  {color}{line}{RESET}");
        }
        println!("  {MIST}v{ver} · zero-cloud · {ECTO}X25519 + ChaCha20-Poly1305{RESET}");
    } else {
        for line in LOGO_LINES {
            println!("  {line}");
        }
        println!("  v{ver} · zero-cloud · X25519 + ChaCha20-Poly1305");
    }
    println!();
}

/// Prints a single ghost frame (used on non-animated commands).
pub fn print_ghost_frame(frame_idx: usize) {
    let frame = GHOST_FRAMES[frame_idx % GHOST_FRAMES.len()];
    for line in frame {
        if use_color() {
            println!("  {BONE}{line}{RESET}");
        } else {
            println!("  {line}");
        }
    }
}

fn fmt_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes == 0 {
        return "0 B".to_string();
    }
    let exp = (bytes as f64).log(1024.0).floor() as usize;
    let idx = exp.min(UNITS.len() - 1);
    let val = bytes as f64 / 1024f64.powi(idx as i32);
    format!("{val:.2} {}", UNITS[idx])
}

fn fmt_eta(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "--".to_string();
    }
    if secs < 60.0 {
        return format!("{}s", secs.ceil() as u64);
    }
    let m = (secs / 60.0).floor() as u64;
    let s = (secs % 60.0).ceil() as u64;
    format!("{m}m {s}s")
}

fn format_transfer_line(progress: &TransferProgress, transfer_start: Option<Instant>) -> String {
    let transferred = progress.bytes();
    let total = progress.total_bytes.load(Ordering::Relaxed);
    let completed =
        progress.completed.load(Ordering::Acquire) || (total > 0 && transferred >= total);

    if transferred == 0 && !completed {
        return if use_color() {
            format!("  {MIST}[~] waiting for receiver... (Ctrl+C to stop){RESET}")
        } else {
            "  [~] waiting for receiver... (Ctrl+C to stop)".to_string()
        };
    }

    let mbps = match transfer_start {
        Some(start) if transferred > 0 => {
            let elapsed = start.elapsed().as_secs_f64().max(0.001);
            (transferred as f64 / (1024.0 * 1024.0)) / elapsed
        }
        _ => 0.0,
    };

    if completed {
        return if use_color() {
            format!(
                "  {ECTO}[✓] complete{RESET} {BONE}{}{RESET} {MIST}·{RESET} {CYAN}{:.2} MB/s{RESET}",
                fmt_bytes(transferred),
                mbps
            )
        } else {
            format!(
                "  [✓] complete {} · {:.2} MB/s",
                fmt_bytes(transferred),
                mbps
            )
        };
    }

    let pct = if total > 0 {
        ((transferred as f64 / total as f64) * 100.0).min(100.0)
    } else {
        0.0
    };
    let left_bytes = total.saturating_sub(transferred);
    let left_mb = left_bytes as f64 / (1024.0 * 1024.0);
    let eta = if mbps > 0.01 && total > transferred {
        fmt_eta(left_mb / mbps)
    } else {
        "--".to_string()
    };

    if use_color() {
        format!(
            "  {CYAN}{pct:.1}%{RESET} {BONE}{}{RESET} / {MIST}{} ({} left){RESET} · {VIOLET}{mbps:.2} MB/s{RESET} · {MIST}ETA {eta}{RESET}",
            fmt_bytes(transferred),
            fmt_bytes(total),
            fmt_bytes(left_bytes),
        )
    } else {
        format!(
            "  {pct:.1}% {} / {} ({} left) · {mbps:.2} MB/s · ETA {eta}",
            fmt_bytes(transferred),
            fmt_bytes(total),
            fmt_bytes(left_bytes),
        )
    }
}

/// Spawns a background task that animates the ghost ASCII art and live transfer stats in place.
pub fn spawn_ghost_animator(
    progress: Arc<TransferProgress>,
) -> Option<tokio::task::JoinHandle<()>> {
    if !io::stdout().is_terminal() || !VT_ENABLED.load(Ordering::Relaxed) {
        print_ghost_frame(0);
        println!();
        println!("{}", format_transfer_line(&progress, None));
        return None;
    }

    // Print initial 9 lines (7 ghost + 1 blank + 1 live stats)
    print_ghost_frame(0);
    println!();
    println!("{}", format_transfer_line(&progress, None));

    Some(tokio::spawn(async move {
        let mut idx = 1usize;
        let mut transfer_start: Option<Instant> = None;
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(300));
        interval.tick().await; // skip immediate first tick
        loop {
            interval.tick().await;
            let transferred = progress.bytes();
            if transferred == 0 {
                transfer_start = None;
            } else if transfer_start.is_none() {
                transfer_start = Some(Instant::now());
            }

            let frame = GHOST_FRAMES[idx % GHOST_FRAMES.len()];
            let stats_line = format_transfer_line(&progress, transfer_start);

            let mut out = io::stdout().lock();
            // Move cursor up 9 lines and redraw ghost + stats cleanly
            let _ = write!(out, "\x1b[9A\r");
            for line in frame {
                if use_color() {
                    let _ = writeln!(out, "  {BONE}{line}{RESET}\x1b[K");
                } else {
                    let _ = writeln!(out, "  {line}\x1b[K");
                }
            }
            let _ = writeln!(out, "\x1b[K");
            let _ = writeln!(out, "{stats_line}\x1b[K");
            let _ = out.flush();
            idx = idx.wrapping_add(1);
        }
    }))
}

/// Formats a key-value metadata line with ghostly alignment and colors.
pub fn print_kv(label: &str, value: &str, value_color: &str) {
    if use_color() {
        println!("  {MIST}{label:<11}{RESET} {MIST}:{RESET} {value_color}{value}{RESET}");
    } else {
        println!("  {label:<11} : {value}");
    }
}

/// Prints a themed status line.
pub fn print_status(tag: &str, message: &str, tag_color: &str) {
    if use_color() {
        println!("  {tag_color}[{tag}]{RESET} {BONE}{message}{RESET}");
    } else {
        println!("  [{tag}] {message}");
    }
}
