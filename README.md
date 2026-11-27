# ghostshare-v2

[![CI](https://github.com/ghostysrc/ghostshare-v2/actions/workflows/ci.yml/badge.svg)](https://github.com/ghostysrc/ghostshare-v2/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/ghostysrc/ghostshare-v2?color=0a0a0a)](https://github.com/ghostysrc/ghostshare-v2/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-0a0a0a.svg)](LICENSE)

Ultra-fast, zero-cloud, end-to-end encrypted P2P file transfer CLI and embedded web dropzone written in Rust.

![Terminal Demo](assets/terminal-demo.gif)

![Web Dropzone Demo](assets/web-demo.gif)

## Benchmarks

Measured on Windows 11 (`x86_64`) loopback with `ghostshare bench --size-mb 250 --streams 4` and end-to-end `ghostshare send` / `ghostshare receive`:

| Mode | Payload | Streams | Compression | Throughput | Peak RSS | Integrity |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `ghostshare bench` | 250 MiB | 4 | none | **368.06 MB/s** (3.09 Gbps) | 16.32 MiB | BLAKE3 verified |
| `send` + `receive` (E2E) | 250 MiB | 4 | none | **348.57 MB/s** | — | BLAKE3 + SHA-256 verified |

## Architecture Overview

- **Zero-Cloud Data Plane**: Transfers run directly peer-to-peer over parallel TCP streams (`--streams 4` default) with `1 MiB` chunk framing.
- **End-to-End Encryption**: Each session generates an ephemeral X25519 keypair, derives a 256-bit session key via `blake3::derive_key`, and encrypts every chunk with ChaCha20-Poly1305 using deterministic `(chunk_index, stream_id)` 96-bit nonces and `chunk_index` AAD.
- **On-the-Fly Directory Streaming**: Directories are streamed directly from disk via `tar` (with optional `zstd` compression) without creating temporary archive files.
- **Automatic Chunk Resume**: Interrupted single-file transfers persist `.part` and `.part.meta` state so subsequent `ghostshare receive` runs resume only missing, unverified chunks.
- **Embedded Web Dropzone**: Single-file `#0a0a0a` monospace web interface embedded via `rust-embed`, featuring live WebSocket MB/s throughput, ETA, progress bar, and SVG/terminal QR codes (`qrcode`).

See [ARCHITECTURE.md](ARCHITECTURE.md) and [SECURITY.md](SECURITY.md) for protocol and threat-model details.

## Quickstart

### Install on Windows (with Right-Click "Send to")

```powershell
git clone https://github.com/ghostysrc/ghostshare-v2.git
cd ghostshare-v2
.\install.ps1
```

`install.ps1` installs `ghostshare` globally via Cargo and registers a **Send to → Ghostshare** shortcut in Windows File Explorer (`shell:sendto`). You can also run `ghostshare setup` at any time (and `ghostshare send` auto-creates the shortcut on first run on Windows).

### Build from Source

```sh
git clone https://github.com/ghostysrc/ghostshare-v2.git
cd ghostshare-v2
cargo build --release
```

The stripped binary is written to `target/release/ghostshare` (or `target\release\ghostshare.exe` on Windows).

### Send to Your Phone or Another PC

1. Make sure both devices are on the **same Wi-Fi / local network**.
2. Right-click any file or folder in Windows Explorer → **Send to → Ghostshare**, or run:
   ```sh
   ghostshare send ./archive.iso
   ghostshare send ./project-folder --compress --streams 8
   ```
3. Scan the terminal QR code with your phone camera (or open the `dropzone` URL in your browser) and click **Download**.
   - Click **Customize** in the web dropzone to switch themes (`Graphite`, `Light`, `OLED`, `Paper`), pick a custom accent color, or toggle compact mode.

### Receive a Transfer

```sh
ghostshare receive http://192.168.1.42:54120/k7m2-p9x4 --output ./downloads
```

### Run Throughput Benchmark

```sh
ghostshare bench --size-mb 250 --streams 4
```

## CLI Reference

### `ghostshare send <PATH>`
- `-s, --streams <N>`: Number of parallel transfer streams (default: `4`)
- `-p, --port <PORT>`: HTTP dropzone port (default: `0` auto-assign)
- `-z, --compress`: Enable fast `zstd` compression
- `--no-qr`: Disable terminal QR code rendering

### `ghostshare receive <TARGET>`
- `-o, --output <DIR>`: Output directory (default: `.`)
- `-s, --streams <N>`: Number of parallel receive streams (default: `4`)

### `ghostshare bench`
- `-s, --size-mb <MB>`: Payload size in MiB (default: `256`)
- `-n, --streams <N>`: Number of parallel streams (default: `4`)
- `-z, --compress`: Enable `zstd` compression during benchmark

## License

MIT — [ghostysrc](LICENSE)
