use anyhow::{anyhow, Result};
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    ChaCha20Poly1305, Nonce,
};
use rand::rngs::OsRng;
use rand::Rng;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use x25519_dalek::{PublicKey, StaticSecret};

const KDF_CONTEXT: &str = "ghostshare-v2-chacha20poly1305-session-v1";
const HASH_BUF_SIZE: usize = 1024 * 1024;

/// Ephemeral X25519 keypair generated per transfer session.
pub struct EphemeralKeypair {
    secret: StaticSecret,
    public: PublicKey,
}

impl EphemeralKeypair {
    /// Generates a fresh ephemeral X25519 keypair using the OS CSPRNG.
    pub fn generate() -> Self {
        let secret = StaticSecret::random_from_rng(OsRng);
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    /// Returns the 32-byte public key.
    pub fn public_bytes(&self) -> [u8; 32] {
        self.public.to_bytes()
    }

    /// Returns the hex-encoded public key.
    pub fn public_hex(&self) -> String {
        hex::encode(self.public_bytes())
    }

    /// Performs X25519 Diffie-Hellman with a peer's 32-byte public key
    /// and derives a 256-bit ChaCha20-Poly1305 session key via BLAKE3 KDF.
    pub fn derive_session_key(&self, peer_public: &[u8; 32], transfer_id: &str) -> [u8; 32] {
        let peer_pk = PublicKey::from(*peer_public);
        let shared = self.secret.diffie_hellman(&peer_pk);

        let mut ikm = Vec::with_capacity(32 + transfer_id.len());
        ikm.extend_from_slice(shared.as_bytes());
        ikm.extend_from_slice(transfer_id.as_bytes());

        blake3::derive_key(KDF_CONTEXT, &ikm)
    }
}

/// Computes a short 64-bit (16-hex-char) BLAKE3 fingerprint of a hex-encoded public key
/// for out-of-band MITM verification in share URLs and QR codes.
pub fn pubkey_fingerprint(pubkey_hex: &str) -> String {
    let hash = blake3::hash(pubkey_hex.as_bytes());
    hash.to_hex()[..16].to_string()
}

/// Authenticated stream/chunk cipher using ChaCha20-Poly1305.
#[derive(Clone)]
pub struct SessionCipher {
    cipher: ChaCha20Poly1305,
}

impl SessionCipher {
    /// Initializes a cipher from a 32-byte derived session key.
    pub fn new(key: &[u8; 32]) -> Self {
        Self {
            cipher: ChaCha20Poly1305::new(key.into()),
        }
    }

    /// Constructs a deterministic, unique 96-bit nonce from `chunk_index` and `stream_id`.
    fn build_nonce(chunk_index: u64, stream_id: u32) -> [u8; 12] {
        let mut nonce = [0u8; 12];
        nonce[..8].copy_from_slice(&chunk_index.to_le_bytes());
        nonce[8..12].copy_from_slice(&stream_id.to_le_bytes());
        nonce
    }

    /// Encrypts a chunk with ChaCha20-Poly1305, binding `chunk_index` as AAD.
    pub fn encrypt_chunk(
        &self,
        chunk_index: u64,
        stream_id: u32,
        plaintext: &[u8],
    ) -> Result<Vec<u8>> {
        let nonce_bytes = Self::build_nonce(chunk_index, stream_id);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let aad = chunk_index.to_le_bytes();

        self.cipher
            .encrypt(
                nonce,
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|e| anyhow!("ChaCha20-Poly1305 encryption failed: {e}"))
    }

    /// Decrypts and authenticates a chunk with ChaCha20-Poly1305.
    pub fn decrypt_chunk(
        &self,
        chunk_index: u64,
        stream_id: u32,
        ciphertext: &[u8],
    ) -> Result<Vec<u8>> {
        let nonce_bytes = Self::build_nonce(chunk_index, stream_id);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let aad = chunk_index.to_le_bytes();

        self.cipher
            .decrypt(
                nonce,
                Payload {
                    msg: ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow!("ChaCha20-Poly1305 authentication failed for chunk {chunk_index}"))
    }
}

/// Computes the BLAKE3 hash of an in-memory byte slice.
pub fn hash_bytes(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

/// Computes the BLAKE3 hash of a file on disk using buffered 1 MiB reads.
pub fn hash_file(path: &Path) -> Result<[u8; 32]> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(HASH_BUF_SIZE, file);
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; HASH_BUF_SIZE];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

/// Generates a short, human-readable transfer code (e.g. `k7m2-p9x4`).
pub fn generate_transfer_code() -> String {
    const CHARSET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut rng = OsRng;
    let mut code = String::with_capacity(9);
    for i in 0..8 {
        if i == 4 {
            code.push('-');
        }
        let idx = rng.gen_range(0..CHARSET.len());
        code.push(CHARSET[idx] as char);
    }
    code
}

/// Parses a 64-character hex string into a 32-byte key/hash array.
pub fn decode_hex_32(hex_str: &str) -> Result<[u8; 32]> {
    let bytes = hex::decode(hex_str.trim())?;
    if bytes.len() != 32 {
        return Err(anyhow!("expected 32 bytes, got {}", bytes.len()));
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    Ok(arr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_x25519_key_exchange_and_cipher_roundtrip() {
        let sender = EphemeralKeypair::generate();
        let receiver = EphemeralKeypair::generate();
        let transfer_id = "k7m2-p9x4";

        let sender_key = sender.derive_session_key(&receiver.public_bytes(), transfer_id);
        let receiver_key = receiver.derive_session_key(&sender.public_bytes(), transfer_id);
        assert_eq!(sender_key, receiver_key);

        let sender_cipher = SessionCipher::new(&sender_key);
        let receiver_cipher = SessionCipher::new(&receiver_key);

        let plaintext = b"ghostshare-v2 zero-cloud encrypted payload";
        let ciphertext = sender_cipher.encrypt_chunk(42, 3, plaintext).unwrap();
        assert_ne!(ciphertext.as_slice(), plaintext);

        let decrypted = receiver_cipher.decrypt_chunk(42, 3, &ciphertext).unwrap();
        assert_eq!(decrypted.as_slice(), plaintext);
    }

    #[test]
    fn test_tampered_chunk_or_wrong_aad_fails() {
        let sender = EphemeralKeypair::generate();
        let receiver = EphemeralKeypair::generate();
        let key = sender.derive_session_key(&receiver.public_bytes(), "test-id");
        let cipher = SessionCipher::new(&key);

        let mut ciphertext = cipher.encrypt_chunk(0, 1, b"secret data").unwrap();
        // Wrong chunk index
        assert!(cipher.decrypt_chunk(1, 1, &ciphertext).is_err());
        // Wrong stream id
        assert!(cipher.decrypt_chunk(0, 2, &ciphertext).is_err());
        // Tampered byte
        ciphertext[0] ^= 0xff;
        assert!(cipher.decrypt_chunk(0, 1, &ciphertext).is_err());
    }

    #[test]
    fn test_transfer_code_format() {
        let code = generate_transfer_code();
        assert_eq!(code.len(), 9);
        assert_eq!(code.as_bytes()[4], b'-');
    }

    #[test]
    fn test_pubkey_fingerprint_detects_mitm_key() {
        let legitimate = EphemeralKeypair::generate();
        let attacker = EphemeralKeypair::generate();
        let fp_legit = pubkey_fingerprint(&legitimate.public_hex());
        let fp_attacker = pubkey_fingerprint(&attacker.public_hex());
        assert_eq!(fp_legit.len(), 16);
        assert_ne!(fp_legit, fp_attacker);
    }

    #[test]
    fn test_kdf_binds_transfer_id() {
        let sender = EphemeralKeypair::generate();
        let receiver = EphemeralKeypair::generate();
        let key_a = sender.derive_session_key(&receiver.public_bytes(), "code-aaaa");
        let key_b = sender.derive_session_key(&receiver.public_bytes(), "code-bbbb");
        assert_ne!(key_a, key_b);
    }
}
