# Architecture

`ghostshare-v2` is designed for zero-cloud, peer-to-peer file and directory transfers with minimal memory overhead and line-rate throughput.

## System Overview

```
+-----------------------+                        +-----------------------+
|   ghostshare send     |                        |  ghostshare receive   |
|                       |                        |                       |
|  1. Ephemeral X25519  | <--- /api/info ------- |  1. Ephemeral X25519  |
|  2. Axum HTTP + WS    | <--- /ws telemetry --- |  2. N Parallel TCP    |
|  3. Parallel TCP      | === N encrypted =====> |  3. .part + .meta     |
|     Data Plane        |     streams (1 MiB)    |  4. BLAKE3 verify     |
+-----------------------+                        +-----------------------+
```

## Module Breakdown

- **`src/crypto.rs`**: Ephemeral X25519 keypair generation per session, BLAKE3 key derivation (`blake3::derive_key`), ChaCha20-Poly1305 chunk encryption/decryption with deterministic `(chunk_index, stream_id)` 96-bit nonces and `chunk_index` AAD, and buffered BLAKE3 file hashing.
- **`src/transfer.rs`**:
  - **Single-file mode**: Splits files into 1 MiB chunks served over `N` parallel TCP worker streams (`--streams 4` default). Supports optional per-chunk `zstd` compression and automatic `.part` + `.part.meta` resume recovery.
  - **Directory streaming mode**: Pipes `tar::Builder` (optionally wrapped in `zstd::Encoder`) through an async bounded channel directly into encrypted TCP chunks without writing any temporary archive files to disk.
- **`src/server.rs` & `web/index.html`**: Embeds a single-file `#0a0a0a` monospace web dropzone via `rust-embed`, serving transfer metadata (`/api/info`), SVG QR codes (`/api/qr`), streaming downloads (`/api/download`), and real-time throughput/ETA telemetry over WebSockets (`/ws`).
- **`src/bench.rs`**: Runs an in-process loopback encrypted transfer benchmark reporting MB/s, Gbps, elapsed time, peak RSS memory, and CPU usage.
- **`src/cli.rs` & `src/main.rs`**: `clap` command definitions and session orchestration.
