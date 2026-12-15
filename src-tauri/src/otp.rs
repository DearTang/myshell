//! TOTP (RFC 6238) / HOTP (RFC 4226) code generation for keyboard-interactive
//! OTP prompts. Seeds are stored encrypted under the vault DEK by `db.rs`.

use hmac::{Hmac, Mac};
use sha1::Sha1;

type HmacSha1 = Hmac<Sha1>;

fn base32_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for ch in input.chars() {
        if ch.is_ascii_whitespace() || ch == '-' || ch == '=' {
            continue;
        }
        let val = match ch.to_ascii_uppercase() {
            'A'..='Z' => ch.to_ascii_uppercase() as u32 - 'A' as u32,
            '2'..='7' => ch.to_ascii_uppercase() as u32 - '2' as u32 + 26,
            _ => return Err(format!("OTP 密钥包含无效的 Base32 字符: {ch}")),
        };
        buffer = (buffer << 5) | val;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    if out.is_empty() {
        return Err("OTP 密钥为空".to_string());
    }
    Ok(out)
}

pub fn hotp(secret: &str, counter: u64, digits: u32) -> Result<String, String> {
    let key = base32_decode(secret)?;
    let mut mac = HmacSha1::new_from_slice(&key).map_err(|e| format!("HMAC 初始化失败: {e}"))?;
    mac.update(&counter.to_be_bytes());
    let sum = mac.finalize().into_bytes();
    let offset = (sum[19] & 0x0f) as usize;
    let bin = ((sum[offset] as u32 & 0x7f) << 24)
        | ((sum[offset + 1] as u32) << 16)
        | ((sum[offset + 2] as u32) << 8)
        | (sum[offset + 3] as u32);
    let digits = digits.clamp(6, 8);
    let modulus = 10u32.pow(digits);
    Ok(format!(
        "{:0width$}",
        bin % modulus,
        width = digits as usize
    ))
}

pub fn totp(secret: &str, unix_secs: u64, digits: u32) -> Result<String, String> {
    hotp(secret, unix_secs / 30, digits)
}

/// Generate a code for the configured kind ("totp" default; "hotp" uses the
/// provided counter, normally 0 or a user-supplied value).
pub fn code_for_kind(secret: &str, kind: &str, counter: Option<u64>) -> Result<String, String> {
    if kind.eq_ignore_ascii_case("hotp") {
        hotp(secret, counter.unwrap_or(0), 6)
    } else {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        totp(secret, now, 6)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_sha1_vector() {
        // RFC 6238 Appendix B, SHA1, secret "12345678901234567890" (Base32)
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        assert_eq!(totp(secret, 59, 8).unwrap(), "94287082");
        assert_eq!(totp(secret, 1111111109, 8).unwrap(), "07081804");
    }

    #[test]
    fn hotp_rfc4226_vector() {
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        assert_eq!(hotp(secret, 0, 6).unwrap(), "755224");
        assert_eq!(hotp(secret, 1, 6).unwrap(), "287082");
    }
}
