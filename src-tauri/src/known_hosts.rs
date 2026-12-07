//! OpenSSH known_hosts parsing, import planning and export.
//!
//! MyShell stores both a SHA256 fingerprint and the original public-key blob.
//! Import never overwrites trust: duplicates are skipped and conflicts require
//! the caller to reset the existing host explicitly first.

use base64::Engine;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MAX_INPUT_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownHostEntry {
    pub host: String,
    pub port: u16,
    pub key_type: String,
    pub public_key: String,
    pub fingerprint: String,
    pub line_number: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownHostParseError {
    pub line_number: usize,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownHostPreview {
    pub entries: Vec<KnownHostEntry>,
    pub errors: Vec<KnownHostParseError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KnownHostImportStatus {
    Imported,
    Duplicate,
    Conflict,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownHostImportResult {
    pub imported: usize,
    pub duplicates: usize,
    pub conflicts: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownHostExportRecord {
    pub host: String,
    pub port: u16,
    pub key_type: String,
    pub public_key: String,
    pub fingerprint: String,
    pub first_seen: String,
}

/// Validate a stored server-key record before it can become an OpenSSH line.
/// In particular, an opaque hashed host must never be exported as a literal
/// hostname: OpenSSH would trust the unreachable host `|1|salt|hash`.
pub fn validate_export_record(record: &KnownHostExportRecord) -> Result<(), String> {
    let port = if record.host.starts_with('|') {
        return Err("哈希主机无法匹配连接，不可导出为字面主机名".into());
    } else if matches!(record.host.parse::<std::net::IpAddr>(), Ok(ip) if ip.is_ipv6()) {
        record.port
    } else {
        parse_host(&record.host)
            .ok_or_else(|| format!("主机字段非法或为无法匹配的哈希主机: {}", record.host))?
            .1
    };
    if port != record.port {
        return Err("主机字段端口与记录端口不一致".into());
    }
    let (public_key, fingerprint) = parse_public_key(&record.key_type, &record.public_key)?;
    if public_key != record.public_key {
        return Err("公钥 base64 未规范化".into());
    }
    if record.fingerprint != fingerprint {
        return Err("公钥指纹与内容不一致".into());
    }
    if record.first_seen.chars().any(char::is_whitespace) {
        return Err("first_seen 不能包含空白或换行".into());
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedKnownHost {
    pub entry: KnownHostEntry,
    pub status: KnownHostImportStatus,
}

fn valid_key_type(key_type: &str) -> bool {
    !key_type.is_empty()
        && key_type.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Verify that the base64 SSH blob's internal algorithm matches the marker.
pub fn parse_public_key(key_type: &str, encoded: &str) -> Result<(String, String), String> {
    if !valid_key_type(key_type) {
        return Err("密钥类型非法".into());
    }
    let blob = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|e| format!("公钥 base64 非法: {e}"))?;
    if blob.len() < 4 {
        return Err("公钥内容过短".into());
    }
    let len = u32::from_be_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
    let end = len.checked_add(4).ok_or_else(|| "公钥算法字段非法".to_string())?;
    if len == 0 || end > blob.len() {
        return Err("公钥算法字段非法".into());
    }
    let algorithm = std::str::from_utf8(&blob[4..end])
        .map_err(|_| "公钥算法不是 UTF-8".to_string())?;
    if algorithm != key_type {
        return Err(format!("标记算法 {key_type} 与公钥实际算法 {algorithm} 不一致"));
    }
    let rest = &blob[end..];
    let mut fields = Vec::new();
    let mut cursor = rest;
    while !cursor.is_empty() {
        if cursor.len() < 4 {
            return Err("公钥数据字段不完整".into());
        }
        let size = u32::from_be_bytes([cursor[0], cursor[1], cursor[2], cursor[3]]) as usize;
        let next = size.checked_add(4).ok_or_else(|| "公钥数据字段非法".to_string())?;
        if next > cursor.len() {
            return Err("公钥数据字段不完整".into());
        }
        fields.push(size);
        cursor = &cursor[next..];
    }
    match key_type {
        "ssh-ed25519" if fields != [32] => return Err("ssh-ed25519 公钥长度非法".into()),
        "ssh-rsa" if fields.len() < 2 || fields.iter().any(|&n| n == 0) => {
            return Err("ssh-rsa 公钥字段非法".into());
        }
        "ssh-dss" if fields != [20, 20, 20, 20] => return Err("ssh-dss 公钥长度非法".into()),
        _ => {}
    }
    let canonical = base64::engine::general_purpose::STANDARD.encode(&blob);
    let fingerprint = format!(
        "SHA256:{}",
        base64::engine::general_purpose::STANDARD.encode(Sha256::digest(&blob))
    );
    Ok((canonical, fingerprint))
}

fn parse_host(token: &str) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = token.strip_prefix('[') {
        let (host, suffix) = rest.split_once(']')?;
        let port = suffix.strip_prefix(':').and_then(|p| p.parse::<u16>().ok())?;
        if port == 0 || host.contains(['[', ']', ',', '*', '?', '!', '\\']) || host.is_empty() {
            return None;
        }
        (host, port)
    } else {
        if token.contains(['[', ']', ':', '*', '?', '!', '\\'])
            || token.chars().any(char::is_whitespace)
            || token.is_empty()
            || token.starts_with('.')
            || token.split('.').any(str::is_empty)
        {
            return None;
        }
        (token, 22)
    };
    if host.contains(['*', '?', '!']) {
        return None;
    }
    Some((host.to_string(), port))
}

fn parse_hosts(
    host_field: &str,
    line_number: usize,
    entries: &mut Vec<KnownHostEntry>,
    errors: &mut Vec<KnownHostParseError>,
) {
    let mut valid = false;
    let mut invalid = false;
    for token in host_field.split(',') {
        let Some((host, port)) = parse_host(token) else {
            invalid = true;
            continue;
        };
        valid = true;
        entries.push(KnownHostEntry {
            host,
            port,
            key_type: String::new(),
            public_key: String::new(),
            fingerprint: String::new(),
            line_number,
        });
    }
    if !valid || invalid {
        errors.push(KnownHostParseError {
            line_number,
            reason: "主机字段非法或包含不支持的通配符/否定匹配".into(),
        });
    }
}

/// Parse real known_hosts syntax: plain/hashed hostnames, [host]:port,
/// comma-separated hosts and multiple key algorithms per host.
pub fn parse_known_hosts(text: &str) -> KnownHostPreview {
    let mut preview = KnownHostPreview::default();
    for (index, raw) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(hosts) = fields.next() else { continue };
        let Some(key_type) = fields.next() else {
            preview.errors.push(KnownHostParseError {
                line_number,
                reason: "缺少密钥类型或公钥".into(),
            });
            continue;
        };
        let Some(key) = fields.next() else {
            preview.errors.push(KnownHostParseError {
                line_number,
                reason: "缺少公钥".into(),
            });
            continue;
        };
        if hosts.starts_with('|') {
            preview.errors.push(KnownHostParseError {
                line_number,
                reason: "哈希主机无法匹配连接，不可按字面主机名导入".into(),
            });
            continue;
        }
        if hosts.starts_with('@') || !valid_key_type(key_type) {
            preview.errors.push(KnownHostParseError {
                line_number,
                reason: "不支持标记行或密钥类型非法".into(),
            });
            continue;
        }
        let Ok((public_key, fingerprint)) = parse_public_key(key_type, key) else {
            preview.errors.push(KnownHostParseError {
                line_number,
                reason: "公钥非法，或算法与公钥内容不一致".into(),
            });
            continue;
        };
        let count_before = preview.entries.len();
        let errors_before = preview.errors.len();
        parse_hosts(hosts, line_number, &mut preview.entries, &mut preview.errors);
        for entry in &mut preview.entries[count_before..] {
            entry.key_type = key_type.to_string();
            entry.public_key.clone_from(&public_key);
            entry.fingerprint.clone_from(&fingerprint);
        }
        if preview.errors.len() != errors_before {
            // Valid tokens on a partially wildcarded line must not create a
            // false impression that the entire source line was accepted.
            preview.entries.truncate(count_before);
        }
    }
    preview
}

/// Read only the path explicitly selected by the user.
pub fn parse_known_hosts_file(path: &std::path::Path) -> Result<KnownHostPreview, String> {
    let metadata = std::fs::metadata(path).map_err(|e| format!("读取文件失败: {e}"))?;
    if !metadata.is_file() {
        return Err("请选择普通文件".into());
    }
    if metadata.len() > MAX_INPUT_BYTES {
        return Err("known_hosts 文件不能超过 1 MiB".into());
    }
    let bytes = std::fs::read(path).map_err(|e| format!("读取文件失败: {e}"))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "known_hosts 必须是 UTF-8 文本".to_string())?;
    Ok(parse_known_hosts(text))
}

/// Plan each parsed entry without changing stored trust. The first new key for
/// a host+port is importable; later alternatives for that same host are
/// conflicts because MyShell's TOFU table stores exactly one key per host.
pub fn plan_import(conn: &Connection, preview: &KnownHostPreview) -> Result<Vec<PlannedKnownHost>, String> {
    let mut planned = Vec::with_capacity(preview.entries.len());
    let mut seen = std::collections::BTreeSet::new();
    for entry in &preview.entries {
        let status = match crate::db::get_known_host(conn, &entry.host, entry.port)
            .map_err(|e| e.to_string())?
        {
            Some((fingerprint, _)) if fingerprint == entry.fingerprint => KnownHostImportStatus::Duplicate,
            Some(_) => KnownHostImportStatus::Conflict,
            None if seen.insert((entry.host.clone(), entry.port)) => KnownHostImportStatus::Imported,
            None => KnownHostImportStatus::Conflict,
        };
        planned.push(PlannedKnownHost { entry: entry.clone(), status });
    }
    Ok(planned)
}

/// Write only planned `Imported` entries. Re-check inside a write transaction
/// so a stale preview can never replace trust established in the meantime.
pub fn apply_import_plan(
    conn: &Connection,
    planned: &[PlannedKnownHost],
    selected_line_numbers: &[usize],
    now: &str,
) -> Result<KnownHostImportResult, String> {
    if selected_line_numbers.is_empty() {
        return Ok(KnownHostImportResult { imported: 0, duplicates: 0, conflicts: 0 });
    }
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut imported = 0;
    let mut duplicates = 0;
    let mut conflicts = 0;
    for item in planned {
        if !selected_line_numbers.contains(&item.entry.line_number) {
            continue;
        }
        match item.status {
            KnownHostImportStatus::Duplicate => {
                duplicates += 1;
                continue;
            }
            KnownHostImportStatus::Conflict => {
                conflicts += 1;
                continue;
            }
            KnownHostImportStatus::Imported => {}
        }
        // Re-read after acquiring the write lock: the preview may be stale.
        match crate::db::get_known_host(&tx, &item.entry.host, item.entry.port)
            .map_err(|e| e.to_string())?
        {
            None => {
                crate::db::set_known_host(
                    &tx,
                    &item.entry.host,
                    item.entry.port,
                    &item.entry.fingerprint,
                    &item.entry.key_type,
                    now,
                )
                .map_err(|e| e.to_string())?;
                // Preserve the real blob so an export remains usable by SSH.
                tx.execute(
                    "UPDATE known_hosts SET public_key = ?1 WHERE host = ?2 AND port = ?3",
                    rusqlite::params![item.entry.public_key, item.entry.host, item.entry.port],
                )
                .map_err(|e| e.to_string())?;
                imported += 1;
            }
            Some((fingerprint, _)) if fingerprint == item.entry.fingerprint => duplicates += 1,
            Some(_) => conflicts += 1,
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(KnownHostImportResult { imported, duplicates, conflicts })
}

fn export_host(host: &str, port: u16) -> String {
    if host.contains(':') {
        return format!("[{host}]:{port}");
    }
    if port == 22 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    }
}

pub fn format_known_hosts(records: &[KnownHostExportRecord]) -> Result<String, String> {
    let mut output = String::new();
    for (index, record) in records.iter().enumerate() {
        validate_export_record(record)
            .map_err(|e| format!("第 {} 条 known_hosts 记录无法导出: {e}", index + 1))?;
        output.push_str(&format!(
            "{} {} {} # first-seen={}\n",
            export_host(&record.host, record.port),
            record.key_type,
            record.public_key,
            record.first_seen
        ));
    }
    Ok(output)
}

/// Write records supplied by the caller (already filtered for a nonempty blob)
/// to an explicitly selected destination.
pub fn export_to_file(path: &std::path::Path, records: &[KnownHostExportRecord]) -> Result<usize, String> {
    let output = format_known_hosts(records)?;
    std::fs::write(path, output).map_err(|e| format!("写入导出文件失败: {e}"))?;
    Ok(records.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ED25519_KEY: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    const ED25519_FINGERPRINT: &str = "SHA256:kmYcvdi2GkPeWxB6XLjrZB8JHsy2Hm8luHMFp9GMvqk=";
    // Valid ssh-rsa blob: algorithm + positive mpint e + positive mpint n.
    const RSA_KEY: &str = "AAAAB3NzaC1yc2EAAAADAQABAAAAAgEC";

    #[test]
    fn parses_host_ports_aliases_and_multiple_algorithms() {
        // A hashed host cannot be resolved to a connection hostname here, so
        // it is rejected as unimportable rather than stored as a literal host.
        let parsed = parse_known_hosts(&format!(
            "[example.com]:2222 ssh-rsa {RSA_KEY} comment\n\
             alias,other.example ssh-rsa {RSA_KEY}\n\
             example.com ssh-ed25519 {ED25519_KEY}\n"
        ));
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        assert_eq!(parsed.entries.len(), 4);
        assert_eq!(parsed.entries[0].host, "example.com");
        assert_eq!(parsed.entries[0].port, 2222);
        assert_eq!(parsed.entries[1].host, "alias");
        assert_eq!(parsed.entries[2].host, "other.example");
        assert_eq!(parsed.entries[3].host, "example.com");
        assert_eq!(parsed.entries[3].key_type, "ssh-ed25519");
        assert_eq!(parsed.entries[0].public_key, RSA_KEY);
        assert_eq!(parsed.entries[3].public_key, ED25519_KEY);
        assert!(parsed.entries.iter().all(|e| e.fingerprint.starts_with("SHA256:")));
    }

    #[test]
    fn hashed_hosts_are_unimportable_and_never_stored_literally() {
        let parsed = parse_known_hosts(&format!("|1|c2FsdA==|aGFzaA== ssh-ed25519 {ED25519_KEY}\n"));
        assert!(parsed.entries.is_empty());
        assert_eq!(parsed.errors.len(), 1);
        assert!(parsed.errors[0].reason.contains("哈希"));
    }

    #[test]
    fn parses_real_ed25519_key_and_normalizes_base64() {
        let parsed = parse_known_hosts(&format!("example.com ssh-ed25519 {ED25519_KEY}\n"));
        assert!(parsed.errors.is_empty());
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].key_type, "ssh-ed25519");
        assert_eq!(parsed.entries[0].public_key, ED25519_KEY);
        assert_eq!(
            parsed.entries[0].fingerprint,
            ED25519_FINGERPRINT
        );
    }

    #[test]
    fn rejects_illegal_lines_and_wildcards_without_panicking() {
        let parsed = parse_known_hosts(
            "\n# comment\nbroken\n[host] bad\nhost ssh-ed25519 !!!\n\
             *.example ssh-ed25519 AAAA\n@cert-authority host ssh-ed25519 AAAA\n\
             ok.example,*.bad ssh-ed25519 AAAA\n[host]:0 ssh-ed25519 AAAA\n",
        );
        assert_eq!(parsed.errors.len(), 7);
        assert!(parsed.entries.is_empty());
    }

    #[test]
    fn import_plan_skips_duplicates_and_never_overwrites_conflicts() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE known_hosts (host TEXT NOT NULL, port INTEGER NOT NULL, \
             fingerprint TEXT NOT NULL, key_type TEXT NOT NULL, first_seen TEXT NOT NULL, \
             public_key TEXT NOT NULL DEFAULT '', PRIMARY KEY (host, port));",
        )
        .unwrap();
        let parsed = parse_known_hosts(&format!(
            "new.example ssh-rsa {RSA_KEY}\n\
             same.example ssh-rsa {RSA_KEY}\n\
             changed.example ssh-rsa {RSA_KEY}\n\
             new.example ssh-ed25519 {ED25519_KEY}\n"
        ));
        // The fourth line uses ssh-ed25519 with a real Ed25519 blob.
        assert_eq!(parsed.entries.len(), 4);
        assert_eq!(parsed.entries[3].key_type, "ssh-ed25519");
        crate::db::set_known_host(&conn, "same.example", 22, &parsed.entries[1].fingerprint, "ssh-rsa", "0").unwrap();
        crate::db::set_known_host(&conn, "changed.example", 22, "SHA256:old", "ssh-rsa", "0").unwrap();
        let plan = plan_import(&conn, &parsed).unwrap();
        assert_eq!(plan.iter().filter(|p| p.status == KnownHostImportStatus::Imported).count(), 1);
        assert_eq!(plan.iter().filter(|p| p.status == KnownHostImportStatus::Duplicate).count(), 1);
        assert_eq!(plan.iter().filter(|p| p.status == KnownHostImportStatus::Conflict).count(), 2);
        let selected = vec![1, 2, 3, 4];
        let result = apply_import_plan(&conn, &plan, &selected, "123").unwrap();
        assert_eq!((result.imported, result.duplicates, result.conflicts), (1, 1, 2));
        assert_eq!(crate::db::get_known_host(&conn, "changed.example", 22).unwrap().unwrap().0, "SHA256:old");
        let blob: String = conn.query_row(
            "SELECT public_key FROM known_hosts WHERE host = 'new.example' AND port = 22",
            [], |row| row.get(0)
        ).unwrap();
        assert_eq!(blob, parsed.entries[0].public_key);
        // A stale Imported plan cannot overwrite concurrently established trust.
        conn.execute("UPDATE known_hosts SET fingerprint = 'SHA256:newer' WHERE host = 'new.example'", []).unwrap();
        let stale = apply_import_plan(&conn, &plan, &selected, "456").unwrap();
        assert_eq!((stale.imported, stale.duplicates, stale.conflicts), (0, 1, 3));
        assert_eq!(crate::db::get_known_host(&conn, "new.example", 22).unwrap().unwrap().0, "SHA256:newer");
    }

    #[test]
    fn export_rejects_injection_and_opaque_hashed_hosts() {
        let valid = KnownHostExportRecord {
            host: "example.com".into(), port: 22, key_type: "ssh-ed25519".into(),
            public_key: ED25519_KEY.into(), fingerprint: ED25519_FINGERPRINT.into(), first_seen: "0".into(),
        };
        let mut record = valid.clone();
        record.host = "|1|c2FsdA==|aGFzaA==".into();
        assert!(validate_export_record(&record).is_err());
        assert!(format_known_hosts(&[record]).is_err());
        let mut record = valid.clone();
        record.host = "good.example\nattacker ssh-rsa AAAA".into();
        assert!(validate_export_record(&record).is_err());
        let mut record = valid.clone();
        record.first_seen = "0\nattacker".into();
        assert!(validate_export_record(&record).is_err());
        let mut record = valid.clone();
        record.public_key = "AAAA".into();
        assert!(validate_export_record(&record).is_err());
        let mut record = valid;
        record.fingerprint = "SHA256:erqEayJyh7QmWntrUPnmTnPh5fmc5V9zjEJgQYcuQV=".into();
        assert!(validate_export_record(&record).is_err());
    }

    #[test]
    fn exports_real_openssh_lines_with_ports_and_raw_keys() {
        let records = vec![
            KnownHostExportRecord {
                host: "example.com".into(), port: 22, key_type: "ssh-ed25519".into(),
                public_key: ED25519_KEY.into(), fingerprint: ED25519_FINGERPRINT.into(), first_seen: "0".into(),
            },
            KnownHostExportRecord {
                host: "2001:db8::1".into(), port: 2222, key_type: "ssh-ed25519".into(),
                public_key: ED25519_KEY.into(), fingerprint: ED25519_FINGERPRINT.into(), first_seen: "1".into(),
            },
        ];
        let text = format_known_hosts(&records).unwrap();
        assert!(text.starts_with("example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA"));
        assert!(text.contains("[2001:db8::1]:2222 ssh-ed25519 "));
        let parsed = parse_known_hosts(&text);
        assert!(parsed.errors.is_empty());
        assert_eq!(parsed.entries.len(), 2);
        assert_eq!(parsed.entries[0].public_key, ED25519_KEY);
        assert_eq!(parsed.entries[1].port, 2222);
    }
}
