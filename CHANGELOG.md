# Changelog

All notable changes to this project will be documented in this file.

## [v0.1.0] - 2026-11-26

### Added
- Parallel multi-stream chunked TCP transfer engine (`--streams 4` default) with `blake3` cryptographic hashing and optional `zstd` fast compression.
- Ephemeral X25519 key exchange + ChaCha20-Poly1305 authenticated chunk encryption per transfer session.
- On-the-fly `tar` / `zstd` directory streaming without temporary archive files on disk.
- Automatic `.part` + `.part.meta` chunk resume recovery with per-chunk `blake3` verification.
- Embedded single-file `#0a0a0a` monospace web dropzone (`rust-embed`) with live WebSocket MB/s throughput, ETA, progress bar, and SVG/terminal QR codes (`qrcode`).
- Built-in `ghostshare bench` loopback throughput and memory/CPU footprint benchmark.
