//! OS keyring wrapper for storing connection passwords out of the SQLite DB.
//!
//! Service name is fixed to `myshell`; the connection's UUID (`id`) is the
//! account key. The value stored is **not** the plaintext password — it's
//! `crypto::encrypt_with_key(master_key, password)`. So a compromise of the
//! OS keyring alone (e.g. another process running as the same user reads
//! Credential Manager) yields only AES-256-GCM ciphertext, useless without
//! the master password.

use crate::crypto;
use keyring::Entry;
use zeroize::Zeroizing;

const SERVICE: &str = "myshell";

fn passphrase_account(id: &str) -> String {
    format!("{}.myshell.key-passphrase", id)
}

/// Persist an encrypted password for the given connection id. Overwrites
/// any existing value. Empty passwords are treated as "delete if present".
pub fn set_password(id: &str, password: &str, key: &[u8; 32]) -> Result<(), String> {
    if password.is_empty() {
        return delete_password(id);
    }
    let blob = crypto::encrypt_with_key(key, password.as_bytes())?;
    Entry::new(SERVICE, id)
        .map_err(|e| format!("keyring entry: {}", e))?
        .set_password(&blob)
        .map_err(|e| format!("keyring set: {}", e))
}

/// Read and decrypt the password for the given id. Returns `Ok(None)` when
/// no entry exists (first run, never set, or post-migration). A corrupt or
/// wrong-key blob surfaces as an error — caller can decide whether to treat
/// it as "missing" or propagate.
///
/// The password comes back as `Zeroizing<String>`: this is the app's
/// highest-value secret, and the `String` built here is the one copy that
/// never has to cross a boundary (unlike the ones destined for russh or the
/// frontend). Wiping it on the way out costs nothing and keeps a plaintext
/// credential out of every heap snapshot the process leaves behind.
pub fn get_password(id: &str, key: &[u8; 32]) -> Result<Option<Zeroizing<String>>, String> {
    let entry = Entry::new(SERVICE, id).map_err(|e| format!("keyring entry: {}", e))?;
    match entry.get_password() {
        Ok(blob) => {
            let pt = crypto::decrypt_with_key(key, &blob)?;
            let text = std::str::from_utf8(&pt).map_err(|e| format!("password utf8: {}", e))?;
            Ok(Some(Zeroizing::new(text.to_string())))
        }
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(format!("keyring get: {}", e)),
    }
}

/// Remove the entry. Idempotent — a missing entry is reported as success.
/// No key required: deleting doesn't expose plaintext.
pub fn delete_password(id: &str) -> Result<(), String> {
    let entry = Entry::new(SERVICE, id).map_err(|e| format!("keyring entry: {}", e))?;
    match entry.delete_credential() {
        Ok(()) => Ok(()),
        Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("keyring delete: {}", e)),
    }
}

// ============ Proxy credentials ============
//
// Same scheme as the SSH/FTP password above, but keyed under a separate
// account name so a connection can have both at once. Stored as ciphertext
// with the same master_key, so a keyring compromise alone yields nothing.

/// Account suffix appended to the connection id to namespace proxy
/// credentials. Resulting keyring account: `{conn_id}.myshell.proxy`.
fn proxy_account(id: &str) -> String {
    format!("{}.myshell.proxy", id)
}

pub fn set_proxy_password(id: &str, password: &str, key: &[u8; 32]) -> Result<(), String> {
    if password.is_empty() {
        return delete_proxy_password(id);
    }
    let blob = crypto::encrypt_with_key(key, password.as_bytes())?;
    let account = proxy_account(id);
    Entry::new(SERVICE, &account)
        .map_err(|e| format!("keyring entry: {}", e))?
        .set_password(&blob)
        .map_err(|e| format!("keyring set proxy: {}", e))
}

pub fn get_proxy_password(id: &str, key: &[u8; 32]) -> Result<Option<Zeroizing<String>>, String> {
    let account = proxy_account(id);
    let entry = Entry::new(SERVICE, &account).map_err(|e| format!("keyring entry: {}", e))?;
    match entry.get_password() {
        Ok(blob) => {
            let pt = crypto::decrypt_with_key(key, &blob)?;
            let text =
                std::str::from_utf8(&pt).map_err(|e| format!("proxy password utf8: {}", e))?;
            Ok(Some(Zeroizing::new(text.to_string())))
        }
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(format!("keyring get proxy: {}", e)),
    }
}

pub fn delete_proxy_password(id: &str) -> Result<(), String> {
    let account = proxy_account(id);
    let entry = Entry::new(SERVICE, &account).map_err(|e| format!("keyring entry: {}", e))?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("keyring delete proxy: {}", e)),
    }
}

// ============ Private-key passphrase ============

pub fn set_key_passphrase(id: &str, passphrase: &str, key: &[u8; 32]) -> Result<(), String> {
    if passphrase.is_empty() {
        return delete_key_passphrase(id);
    }
    let blob = crypto::encrypt_with_key(key, passphrase.as_bytes())?;
    Entry::new(SERVICE, &passphrase_account(id))
        .map_err(|e| format!("keyring entry: {}", e))?
        .set_password(&blob)
        .map_err(|e| format!("keyring set key passphrase: {}", e))
}

pub fn get_key_passphrase(id: &str, key: &[u8; 32]) -> Result<Option<Zeroizing<String>>, String> {
    let entry = Entry::new(SERVICE, &passphrase_account(id)).map_err(|e| format!("keyring entry: {}", e))?;
    match entry.get_password() {
        Ok(blob) => {
            let pt = crypto::decrypt_with_key(key, &blob)?;
            let text = std::str::from_utf8(&pt).map_err(|e| format!("key passphrase utf8: {}", e))?;
            Ok(Some(Zeroizing::new(text.to_string())))
        }
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(format!("keyring get key passphrase: {}", e)),
    }
}

pub fn delete_key_passphrase(id: &str) -> Result<(), String> {
    let entry = Entry::new(SERVICE, &passphrase_account(id)).map_err(|e| format!("keyring entry: {}", e))?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("keyring delete key passphrase: {}", e)),
    }
}
