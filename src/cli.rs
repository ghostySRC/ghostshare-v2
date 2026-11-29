use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "ghostshare",
    version,
    about = "Ultra-fast, zero-cloud, end-to-end encrypted P2P file transfer CLI & web dropzone"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Send files, directories, or text over E2E encrypted parallel streams + web dropzone
    Send {
        /// Paths to files or directories to send
        #[arg(required_unless_present = "text")]
        paths: Vec<PathBuf>,

        /// Send a text snippet or URL instead of a file
        #[arg(short = 't', long)]
        text: Option<String>,

        /// Number of parallel transfer streams
        #[arg(short, long, default_value_t = 4)]
        streams: usize,

        /// HTTP dropzone port (0 = auto-assign)
        #[arg(short, long, default_value_t = 0)]
        port: u16,

        /// Enable fast zstd compression
        #[arg(short = 'z', long, default_value_t = false)]
        compress: bool,

        /// Disable terminal QR code rendering
        #[arg(long, default_value_t = false)]
        no_qr: bool,

        /// Automatically exit after one completed transfer
        #[arg(long, default_value_t = false)]
        once: bool,

        /// Require a PIN to download from the web dropzone
        #[arg(long)]
        pin: Option<String>,
    },

    /// Receive a file or directory using a share URL or start a web upload dropzone (--web)
    Receive {
        /// Share URL (e.g. http://192.168.1.10:8080/k7m2-p9x4) or host:port
        target: Option<String>,

        /// Start a local web upload dropzone to receive files from a phone or browser
        #[arg(long, default_value_t = false)]
        web: bool,

        /// HTTP dropzone port when using --web (0 = auto-assign)
        #[arg(short, long, default_value_t = 0)]
        port: u16,

        /// Output directory (defaults to Downloads for --web, '.' otherwise)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Number of parallel receive streams
        #[arg(short, long, default_value_t = 4)]
        streams: usize,
    },

    /// Run a local loopback throughput and resource footprint benchmark
    Bench {
        /// Payload size in MiB
        #[arg(short = 's', long, default_value_t = 256)]
        size_mb: usize,

        /// Number of parallel streams
        #[arg(short = 'n', long, default_value_t = 4)]
        streams: usize,

        /// Enable zstd compression during benchmark
        #[arg(short = 'z', long, default_value_t = false)]
        compress: bool,
    },

    /// Install OS integrations (e.g. Windows Explorer 'Send to -> Ghostshare' shortcut)
    Setup,
}
