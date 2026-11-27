# Security Policy

## Threat Model & Cryptographic Design

`ghostshare-v2` is built to ensure unencrypted payload bytes never touch a third-party cloud, relay, or intermediate storage:

1. **Ephemeral Key Exchange (X25519) + Out-of-Band Fingerprint Verification**:
   - Every `ghostshare send` session generates a fresh ephemeral X25519 keypair from the OS CSPRNG (`OsRng`).
   - The share URL and QR code embed a 64-bit BLAKE3 fingerprint (`?fp=...`) of the sender's ephemeral X25519 public key. `ghostshare receive` verifies the `/api/info` public key against this fingerprint before starting the transfer, preventing active MITM key substitution on untrusted networks.
   - Each `ghostshare receive` worker stream generates its own ephemeral X25519 keypair and performs Diffie-Hellman key agreement with the verified sender public key.
2. **Key Derivation (BLAKE3 KDF)**:
   - The 32-byte X25519 shared secret and `transfer_id` are bound together via `blake3::derive_key` to derive a 256-bit session key.
3. **Authenticated Stream Encryption (ChaCha20-Poly1305)**:
   - Every 1 MiB chunk is encrypted with ChaCha20-Poly1305 using a unique 96-bit nonce `[chunk_index (u64 LE) || stream_id (u32 LE)]` and `chunk_index` bound as Additional Authenticated Data (AAD).
   - Any tampering, reordering, or truncation fails Poly1305 tag verification immediately.
4. **End-to-End Integrity (BLAKE3)**:
   - Both individual chunks and the complete assembled file/stream are verified against their cryptographic BLAKE3 digests before finalization.

## Reporting a Vulnerability

If you discover a security vulnerability, please open a private security advisory on GitHub or contact the maintainer directly rather than filing a public issue.
