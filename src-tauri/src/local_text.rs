//! Bounded decoding / type gates for user-selected local text files.
//!
//! `read_text_file` stays limited to key/certificate material; broader import
//! formats (connect exports, Xresources) go through `read_import_text_file`,
//! which only accepts the import extensions and rejects secret locations.

/// Key / certificate material accepted by the PEM/cert/PPK picker.
pub fn looks_like_key_material(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("-----BEGIN")
        || t.starts_with("PuTTY-User-Key-File-")
        || t.starts_with("ssh-")
}

/// Import / Xresources path extension gate. Extension-less files are allowed
/// because Xresources files are commonly named `.Xresources`.
pub fn is_import_path(path: &str) -> bool {
    const EXTS: &[&str] = &[
        "config",
        "conf",
        "reg",
        "mobaconf",
        "mxtsessions",
        "ini",
        "dat",
        "xsh",
        "json",
        "csv",
        "txt",
        "xresources",
    ];
    match std::path::Path::new(path).extension() {
        None => true,
        Some(ext) if ext.is_empty() => true,
        Some(ext) => EXTS.contains(&ext.to_string_lossy().to_ascii_lowercase().as_str()),
    }
}

fn decode_utf16(bytes: &[u8], big_endian: bool) -> Result<String, String> {
    if bytes.len() % 2 != 0 {
        return Err("文件编码无效".to_string());
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| {
            if big_endian {
                u16::from_be_bytes([c[0], c[1]])
            } else {
                u16::from_le_bytes([c[0], c[1]])
            }
        })
        .collect();
    String::from_utf16(&units).map_err(|_| "文件编码无效".to_string())
}

/// Decode UTF-8, or UTF-16 (BOM, or ASCII-heavy files with interleaved NULs —
/// Xshell `.xsh` files are commonly UTF-16LE).
pub fn decode_text(bytes: &[u8]) -> Result<String, String> {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, false);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, true);
    }
    if bytes.len() >= 4 && bytes.len() % 2 == 0 {
        let mut even_nul = 0usize;
        let mut odd_nul = 0usize;
        for (i, b) in bytes.iter().enumerate() {
            if *b == 0 {
                if i % 2 == 0 {
                    even_nul += 1;
                } else {
                    odd_nul += 1;
                }
            }
        }
        let threshold = (bytes.len() / 4).max(1);
        if odd_nul >= threshold && even_nul == 0 {
            return decode_utf16(bytes, false);
        }
        if even_nul >= threshold && odd_nul == 0 {
            return decode_utf16(bytes, true);
        }
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| "文件编码无效".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_utf8_and_utf16_variants() {
        assert_eq!(decode_text("主机=host".as_bytes()).unwrap(), "主机=host");
        let mut le = vec![0xFF, 0xFE];
        for u in "Host=10.0.0.1\n".encode_utf16() {
            le.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode_text(&le).unwrap(), "Host=10.0.0.1\n");
        let mut be = vec![0xFE, 0xFF];
        for u in "Host=10.0.0.1\n".encode_utf16() {
            be.extend_from_slice(&u.to_be_bytes());
        }
        assert_eq!(decode_text(&be).unwrap(), "Host=10.0.0.1\n");
        let interleaved: Vec<u8> = "Host=10.0.0.1\n".bytes().flat_map(|b| [b, 0]).collect();
        assert_eq!(decode_text(&interleaved).unwrap(), "Host=10.0.0.1\n");
        assert!(decode_text(&[0xFF, 0xFE, 0x41]).is_err());
    }

    #[test]
    fn key_and_import_path_gates() {
        assert!(looks_like_key_material("-----BEGIN OPENSSH PRIVATE KEY-----\n"));
        assert!(looks_like_key_material("PuTTY-User-Key-File-3: ssh-ed25519\n"));
        assert!(looks_like_key_material("ssh-ed25519-cert-v01@openssh.com AAAA"));
        assert!(!looks_like_key_material("Host=10.0.0.1"));
        for p in ["a.xsh", "C:/tmp/x.json", "ssh_config", ".Xresources", "dump.INI"] {
            assert!(is_import_path(p), "{p}");
        }
        for p in ["evil.exe", "main.rs", "secret.pem", "a.sh"] {
            assert!(!is_import_path(p), "{p}");
        }
    }
}
