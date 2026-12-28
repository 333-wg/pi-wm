use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use rand::RngCore;
use std::fs;
use std::path::Path;

use crate::StoreError;

const NONCE_LEN: usize = 12;

pub fn load_or_create_master_key(data_dir: &Path) -> Result<[u8; 32], StoreError> {
    if let Ok(env_key) = std::env::var("WUMING_RUST_MASTER_KEY") {
        let trimmed = env_key.trim();
        if let Ok(bytes) = hex::decode(trimmed) {
            if bytes.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(&bytes);
                return Ok(key);
            }
        }
        if let Ok(bytes) = B64.decode(trimmed) {
            if bytes.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(&bytes);
                return Ok(key);
            }
        }
        return Err(StoreError::Crypto(
            "WUMING_RUST_MASTER_KEY must be 32 bytes in hex or base64".into(),
        ));
    }

    let key_path = data_dir.join("master.key");
    if key_path.exists() {
        let content = fs::read_to_string(&key_path)?;
        let bytes = hex::decode(content.trim())
            .map_err(|_| StoreError::Crypto("corrupted master.key file".into()))?;
        if bytes.len() != 32 {
            return Err(StoreError::Crypto("invalid master.key length".into()));
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&bytes);
        return Ok(key);
    }

    let mut key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
    fs::write(&key_path, hex::encode(key))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
    }
    Ok(key)
}

pub fn encrypt_secret(master_key: &[u8; 32], plaintext: &str) -> Result<String, StoreError> {
    let cipher = Aes256Gcm::new_from_slice(master_key)
        .map_err(|e| StoreError::Crypto(format!("cipher init failed: {e}")))?;
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, plaintext.as_bytes())
        .map_err(|e| StoreError::Crypto(format!("encryption failed: {e}")))?;
    let mut combined = Vec::with_capacity(NONCE_LEN + ciphertext.len());
    combined.extend_from_slice(&nonce_bytes);
    combined.extend_from_slice(&ciphertext);
    Ok(B64.encode(combined))
}

pub fn decrypt_secret(master_key: &[u8; 32], encoded: &str) -> Result<String, StoreError> {
    let combined = B64
        .decode(encoded.trim())
        .map_err(|_| StoreError::Crypto("invalid base64 secret payload".into()))?;
    if combined.len() <= NONCE_LEN {
        return Err(StoreError::Crypto("truncated secret payload".into()));
    }
    let (nonce_bytes, ciphertext) = combined.split_at(NONCE_LEN);
    let cipher = Aes256Gcm::new_from_slice(master_key)
        .map_err(|e| StoreError::Crypto(format!("cipher init failed: {e}")))?;
    let nonce = Nonce::from_slice(nonce_bytes);
    let plaintext = cipher
        .decrypt(nonce, ciphertext)
        .map_err(|_| StoreError::Crypto("secret authentication/decryption failed".into()))?;
    String::from_utf8(plaintext)
        .map_err(|_| StoreError::Crypto("decrypted secret is not valid UTF-8".into()))
}
