//! PuTTY `.ppk` private key support.
//!
//! Converts PPK v2/v3 keys (unencrypted, or v3 `aes256-cbc` + Argon2id) into
//! the OpenSSH private-key PEM accepted by russh. Supported key types:
//! `ssh-ed25519` and `ssh-rsa`. ECDSA PPKs are rejected with a clear message
//! (convert with puttygen first).

use base64::Engine;
use cbc::cipher::{
    block_padding::Pkcs7, BlockDecryptMut, KeyIvInit,
};
use hmac::{Hmac, Mac};
use sha1::Sha1;
use sha2::{Digest, Sha256};

type HmacSha1 = Hmac<Sha1>;
type HmacSha256 = Hmac<Sha256>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.pos + n > self.buf.len() {
            return Err("PPK 数据截断".to_string());
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn u32(&mut self) -> Result<u32, String> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn string(&mut self) -> Result<&'a [u8], String> {
        let len = self.u32()? as usize;
        self.take(len)
    }
}

fn put_string(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
}

fn decode_buffer(lines: &[String]) -> Result<Vec<u8>, String> {
    let joined: String = lines.iter().map(|l| l.trim()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(joined.as_bytes())
        .map_err(|e| format!("PPK base64 解码失败: {e}"))
}

fn read_header_map(lines: &[String]) -> (Vec<(String, String)>, usize) {
    let mut map = Vec::new();
    let mut idx = 0;
    while idx < lines.len() {
        let line = lines[idx].trim();
        if line.is_empty() {
            idx += 1;
            continue;
        }
        if line.starts_with("Public-Lines:") || line.starts_with("Private-Lines:") {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            map.push((k.trim().to_string(), v.trim().to_string()));
        } else {
            break;
        }
        idx += 1;
        if map.last().map(|(k, _)| k == "Private-MAC").unwrap_or(false) {
            break;
        }
    }
    (map, idx)
}

fn take_numbered_block(lines: &[String], start: usize, count: usize) -> (Vec<String>, usize) {
    let end = (start + count).min(lines.len());
    (lines[start..end].to_vec(), end)
}

fn get_header(map: &[(String, String)], key: &str) -> Option<String> {
    map.iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
}

fn build_openssh_pem(
    key_type: &str,
    public_blob: &[u8],
    private_blob: &[u8],
    comment: &str,
) -> Result<String, String> {
    // Parse the public + private parts according to the key type and lay them
    // out in OpenSSH's `openssh-key-v1` private section order.
    let priv_section_body: Vec<u8> = match key_type {
        "ssh-ed25519" => {
            let mut pr = Reader::new(public_blob);
            let alg = pr.string()?;
            if alg != b"ssh-ed25519" {
                return Err("PPK 公钥类型不匹配".to_string());
            }
            let pub32 = pr.string()?;
            if pub32.len() != 32 {
                return Err("PPK ed25519 公钥长度无效".to_string());
            }
            // PuTTY stores the 32-byte seed raw; tolerate an SSH string wrapper.
            let seed: &[u8] = if private_blob.len() == 32 {
                private_blob
            } else if private_blob.len() >= 36
                && u32::from_be_bytes([private_blob[0], private_blob[1], private_blob[2], private_blob[3]])
                    as usize
                    == private_blob.len() - 4
            {
                &private_blob[4..]
            } else {
                return Err("PPK ed25519 私钥长度无效".to_string());
            };
            if seed.len() != 32 {
                return Err("PPK ed25519 私钥种子长度无效".to_string());
            }
            let mut priv64 = Vec::with_capacity(64);
            priv64.extend_from_slice(seed);
            priv64.extend_from_slice(pub32);
            let mut body = Vec::new();
            put_string(&mut body, b"ssh-ed25519");
            put_string(&mut body, pub32);
            put_string(&mut body, &priv64);
            put_string(&mut body, comment.as_bytes());
            body
        }
        "ssh-rsa" => {
            let mut pubr = Reader::new(public_blob);
            let alg = pubr.string()?;
            if alg != b"ssh-rsa" {
                return Err("PPK 公钥类型不匹配".to_string());
            }
            let e = pubr.string()?;
            let n = pubr.string()?;
            let mut privr = Reader::new(private_blob);
            // PuTTY private blob order: d, iqmp, p, q.
            let d = privr.string()?;
            let iqmp = privr.string()?;
            let p = privr.string()?;
            let q = privr.string()?;
            let mut body = Vec::new();
            put_string(&mut body, b"ssh-rsa");
            put_string(&mut body, n);
            put_string(&mut body, e);
            put_string(&mut body, d);
            put_string(&mut body, iqmp);
            put_string(&mut body, p);
            put_string(&mut body, q);
            put_string(&mut body, comment.as_bytes());
            body
        }
        other => {
            return Err(format!(
                "暂不支持 PuTTY PPK 密钥类型 {other}；请先用 puttygen 转为 OpenSSH 私钥"
            ));
        }
    };

    let checkint = rand::random::<u32>();
    let mut section = Vec::new();
    section.extend_from_slice(&checkint.to_be_bytes());
    section.extend_from_slice(&checkint.to_be_bytes());
    section.extend_from_slice(&priv_section_body);
    let mut pad = 1u8;
    while section.len() % 8 != 0 {
        section.push(pad);
        pad = pad.wrapping_add(1);
    }

    let mut outer = Vec::new();
    outer.extend_from_slice(b"openssh-key-v1\0");
    put_string(&mut outer, b"none");
    put_string(&mut outer, b"none");
    outer.extend_from_slice(&0u32.to_be_bytes());
    outer.extend_from_slice(&1u32.to_be_bytes());
    put_string(&mut outer, public_blob);
    put_string(&mut outer, &section);

    let b64 = base64::engine::general_purpose::STANDARD.encode(outer);
    let mut pem = String::from("-----BEGIN OPENSSH PRIVATE KEY-----\n");
    for chunk in b64.as_bytes().chunks(70) {
        pem.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        pem.push('\n');
    }
    pem.push_str("-----END OPENSSH PRIVATE KEY-----\n");
    Ok(pem)
}

fn mac_over_ppk(
    key_type: &str,
    encryption: &str,
    comment: &str,
    public_blob: &[u8],
    private_blob: &[u8],
    mac_key: &[u8],
    v3: bool,
) -> Result<Vec<u8>, String> {
    let mut input = Vec::new();
    put_string(&mut input, key_type.as_bytes());
    put_string(&mut input, encryption.as_bytes());
    put_string(&mut input, comment.as_bytes());
    put_string(&mut input, public_blob);
    put_string(&mut input, private_blob);
    if v3 {
        let mut mac = HmacSha256::new_from_slice(mac_key).map_err(|e| e.to_string())?;
        mac.update(&input);
        Ok(mac.finalize().into_bytes().to_vec())
    } else {
        let mut mac = HmacSha1::new_from_slice(mac_key).map_err(|e| e.to_string())?;
        mac.update(&input);
        Ok(mac.finalize().into_bytes().to_vec())
    }
}

/// Convert a PuTTY `.ppk` file to an OpenSSH private key PEM.
pub fn convert_ppk_to_openssh(ppk: &str, passphrase: Option<&str>) -> Result<String, String> {
    let text = ppk.replace("\r\n", "\n").replace('\r', "\n");
    let all_lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    if all_lines.is_empty() {
        return Err("PPK 文件为空".to_string());
    }
    let first = all_lines[0].trim();
    let (first_key, first_value) = first.split_once(':').ok_or_else(|| {
        "不是有效的 PuTTY PPK 文件（缺少 PuTTY-User-Key-File-2/3 头）".to_string()
    })?;
    let v3 = match first_key.trim().strip_prefix("PuTTY-User-Key-File-") {
        Some("2") => false,
        Some("3") => true,
        _ => return Err("不是有效的 PuTTY PPK 文件（缺少 PuTTY-User-Key-File-2/3 头）".to_string()),
    };
    let key_type_full = first_value.trim().to_string();

    let (mut headers, header_end) = read_header_map(&all_lines[1..]);
    let mut idx = 1 + header_end;
    let encryption = get_header(&headers, "Encryption").unwrap_or_else(|| "none".to_string());
    let comment = get_header(&headers, "Comment").unwrap_or_default();

    while idx < all_lines.len() {
        let line = all_lines[idx].trim();
        if line.is_empty() {
            idx += 1;
            continue;
        }
        if line.starts_with("Public-Lines:") {
            let count: usize = line
                .split_once(':')
                .and_then(|(_, v)| v.trim().parse().ok())
                .ok_or("PPK Public-Lines 无效")?;
            idx += 1;
            let (pub_lines, next) = take_numbered_block(&all_lines, idx, count);
            let public_blob = decode_buffer(&pub_lines)?;
            idx = next;
            // v3 KDF headers may appear between Public-Lines and Private-Lines.
            while idx < all_lines.len() {
                let l = all_lines[idx].trim();
                if l.starts_with("Private-Lines:") {
                    break;
                }
                if l.is_empty() {
                    idx += 1;
                    continue;
                }
                if let Some((k, v)) = l.split_once(':') {
                    headers.push((k.trim().to_string(), v.trim().to_string()));
                }
                idx += 1;
            }
            if idx >= all_lines.len() {
                return Err("PPK 缺少 Private-Lines".to_string());
            }
            let priv_count: usize = all_lines[idx]
                .trim()
                .split_once(':')
                .and_then(|(_, v)| v.trim().parse().ok())
                .ok_or("PPK Private-Lines 无效")?;
            idx += 1;
            let (priv_lines, next) = take_numbered_block(&all_lines, idx, priv_count);
            let stored_private = decode_buffer(&priv_lines)?;
            idx = next;
            let expected_mac = all_lines[idx..]
                .iter()
                .find_map(|l| l.trim().strip_prefix("Private-MAC:").map(|v| v.trim().to_string()))
                .unwrap_or_default();

            let pass = passphrase.unwrap_or("");
            let private_blob: Vec<u8> = if encryption.eq_ignore_ascii_case("none") {
                stored_private
            } else if encryption.eq_ignore_ascii_case("aes256-cbc") {
                if !v3 {
                    return Err(
                        "PPK v2 加密密钥（AES-256-CBC + SHA1 KDF）暂不支持；请用 puttygen 转为 OpenSSH 私钥"
                            .to_string(),
                    );
                }
                if pass.is_empty() {
                    return Err("该 PPK 已加密，需要提供密钥口令".to_string());
                }
                let kdf = get_header(&headers, "Key-Derivation").unwrap_or_default();
                if !kdf.eq_ignore_ascii_case("Argon2id") {
                    return Err(format!("不支持的 PPK 密钥派生方式: {kdf}"));
                }
                let memory: u32 = get_header(&headers, "Argon2-Memory")
                    .and_then(|v| v.parse().ok())
                    .ok_or("PPK 缺少 Argon2-Memory")?;
                let passes: u32 = get_header(&headers, "Argon2-Passes")
                    .and_then(|v| v.parse().ok())
                    .ok_or("PPK 缺少 Argon2-Passes")?;
                let parallelism: u32 = get_header(&headers, "Argon2-Parallelism")
                    .and_then(|v| v.parse().ok())
                    .ok_or("PPK 缺少 Argon2-Parallelism")?;
                let salt_hex = get_header(&headers, "Argon2-Salt").ok_or("PPK 缺少 Argon2-Salt")?;
                let salt = decode_hex(&salt_hex)?;
                let params = argon2::Params::new(memory, passes, parallelism, Some(48))
                    .map_err(|e| format!("PPK Argon2 参数无效: {e}"))?;
                let argon = argon2::Argon2::new(
                    argon2::Algorithm::Argon2id,
                    argon2::Version::V0x13,
                    params,
                );
                let mut derived = [0u8; 48];
                argon
                    .hash_password_into(pass.as_bytes(), &salt, &mut derived)
                    .map_err(|e| format!("PPK 密钥派生失败: {e}"))?;
                Aes256CbcDec::new_from_slices(&derived[..32], &derived[32..48])
                    .map_err(|e| format!("PPK AES 参数无效: {e}"))?
                    .decrypt_padded_vec_mut::<Pkcs7>(&stored_private)
                    .map_err(|_| "PPK 解密失败（口令错误或文件损坏）".to_string())?
            } else {
                return Err(format!("不支持的 PPK 加密方式: {encryption}"));
            };

            // Verify the Private-MAC of the unencrypted private blob.
            if !expected_mac.is_empty() {
                let mac_key = if v3 {
                    let mut h = Sha256::new();
                    h.update(b"putty-private-key-file-mac-key");
                    h.update(pass.as_bytes());
                    h.finalize().to_vec()
                } else {
                    let mut h = Sha1::new();
                    h.update(b"putty-private-key-file-mac-key");
                    h.update(pass.as_bytes());
                    h.finalize().to_vec()
                };
                let computed = mac_over_ppk(
                    &key_type_full,
                    &encryption,
                    &comment,
                    &public_blob,
                    &private_blob,
                    &mac_key,
                    v3,
                )?;
                let expected = decode_hex(&expected_mac).unwrap_or_default();
                if computed != expected {
                    return Err("PPK 私有 MAC 校验失败（口令错误或文件被篡改）".to_string());
                }
            }

            return build_openssh_pem(&key_type_full, &public_blob, &private_blob, &comment);
        }
        idx += 1;
    }
    Err("PPK 文件缺少 Public-Lines 段".to_string())
}

fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    let clean = s.trim();
    if clean.len() % 2 != 0 {
        return Err("PPK 十六进制字段长度无效".to_string());
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    for i in (0..clean.len()).step_by(2) {
        let b = u8::from_str_radix(&clean[i..i + 2], 16)
            .map_err(|_| "PPK 十六进制字段无效".to_string())?;
        out.push(b);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 8032 §7.1 TEST 1 key pair (seed / public).
    const TEST_SEED: [u8; 32] = [
        0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c,
        0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae,
        0x7f, 0x60,
    ];
    const TEST_PUB: [u8; 32] = [
        0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64,
        0x07, 0x3a, 0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68,
        0xf7, 0x07, 0x51, 0x1a,
    ];

    fn build_ppk_ed25519(seed: &[u8; 32], pass: Option<&str>) -> String {
        let pub32 = &TEST_PUB[..];
        let mut pubblob = Vec::new();
        put_string(&mut pubblob, b"ssh-ed25519");
        put_string(&mut pubblob, pub32);
        let mut privblob = seed.to_vec();
        let pub_b64 = base64::engine::general_purpose::STANDARD.encode(&pubblob);
        let v3 = pass.is_some();
        let (enc, stored_priv, extra_headers, mac_key) = if let Some(p) = pass {
            let salt = [7u8; 16];
            let params = argon2::Params::new(1024, 1, 1, Some(48)).unwrap();
            let argon = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
            let mut derived = [0u8; 48];
            argon.hash_password_into(p.as_bytes(), &salt, &mut derived).unwrap();
            use cbc::cipher::BlockEncryptMut;
            let enc_blob = cbc::Encryptor::<aes::Aes256>::new_from_slices(
                &derived[..32],
                &derived[32..48],
            )
            .unwrap()
            .encrypt_padded_vec_mut::<Pkcs7>(&privblob);
            let mut h = Sha256::new();
            h.update(b"putty-private-key-file-mac-key");
            h.update(p.as_bytes());
            let mk = h.finalize().to_vec();
            let headers = format!(
                "Key-Derivation: Argon2id\nArgon2-Memory: 1024\nArgon2-Passes: 1\nArgon2-Parallelism: 1\nArgon2-Salt: {}\n",
                salt.iter().map(|b| format!("{b:02x}")).collect::<String>()
            );
            ("aes256-cbc", enc_blob, headers, mk)
        } else {
            let mut h = Sha1::new();
            h.update(b"putty-private-key-file-mac-key");
            ("none", privblob.clone(), String::new(), h.finalize().to_vec())
        };
        let priv_b64 = base64::engine::general_purpose::STANDARD.encode(&stored_priv);
        let v = if v3 { 3 } else { 2 };
        let header = format!(
            "PuTTY-User-Key-File-{v}: ssh-ed25519\nEncryption: {enc}\nComment: t\nPublic-Lines: 1\n{pub_b64}\n"
        );
        let mut full = header;
        full.push_str(&extra_headers);
        full.push_str(&format!("Private-Lines: 1\n{priv_b64}\n"));
        let mac = mac_over_ppk("ssh-ed25519", enc, "t", &pubblob, &privblob, &mac_key, v3).unwrap();
        full.push_str(&format!(
            "Private-MAC: {}\n",
            mac.iter().map(|b| format!("{b:02x}")).collect::<String>()
        ));
        full
    }

    #[test]
    fn converts_unencrypted_v2_ed25519() {
        let ppk = build_ppk_ed25519(&TEST_SEED, None);
        let pem = convert_ppk_to_openssh(&ppk, None).unwrap();
        assert!(pem.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"));
        assert!(russh::keys::decode_secret_key(&pem, None).is_ok());
    }

    #[test]
    fn converts_encrypted_v3_ed25519_and_rejects_bad_passphrase() {
        let ppk = build_ppk_ed25519(&TEST_SEED, Some("secret-pass"));
        let pem = convert_ppk_to_openssh(&ppk, Some("secret-pass")).unwrap();
        assert!(russh::keys::decode_secret_key(&pem, None).is_ok());
        assert!(convert_ppk_to_openssh(&ppk, None).is_err());
        assert!(convert_ppk_to_openssh(&ppk, Some("wrong")).is_err());
    }
}
