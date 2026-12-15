//! Encrypted command audit log. Kept in its own SQLite database so a broken
//! audit disk cannot take connection management or SSH sessions down with it.

use crate::{crypto, redact};
use rusqlite::{params, Connection, Row};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_RETENTION_DAYS: u32 = 30;
const MAX_RETENTION_DAYS: u32 = 3650;
const MAX_PAGE_SIZE: u32 = 500;

type Result<T, E = String> = std::result::Result<T, E>;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AuditSource {
    Manual,
    Mcp,
    Cli,
}

impl AuditSource {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "manual" => Ok(Self::Manual),
            "mcp" => Ok(Self::Mcp),
            "cli" => Ok(Self::Cli),
            _ => Err("非法审计来源".to_string()),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Mcp => "mcp",
            Self::Cli => "cli",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditSettings {
    pub enabled: bool,
    pub retention_days: u32,
}

impl Default for AuditSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: DEFAULT_RETENTION_DAYS,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewAuditEntry {
    /// Unix epoch milliseconds.
    pub created_at: i64,
    pub connection_id: String,
    pub connection_name: String,
    pub source: AuditSource,
    pub command: String,
    pub exit_code: Option<i32>,
    pub result: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditRecord {
    pub id: i64,
    pub created_at: i64,
    pub connection_id: String,
    pub connection_name: String,
    pub source: AuditSource,
    pub command: String,
    pub exit_code: Option<i32>,
    pub result: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditFilter {
    pub connection_id: Option<String>,
    pub source: Option<String>,
    /// Inclusive Unix epoch milliseconds.
    pub from: Option<i64>,
    /// Inclusive Unix epoch milliseconds.
    pub to: Option<i64>,
    #[serde(default = "default_limit")]
    pub limit: u32,
    #[serde(default)]
    pub offset: u32,
}

fn default_limit() -> u32 {
    100
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditPage {
    pub items: Vec<AuditRecord>,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceCount {
    pub source: AuditSource,
    pub count: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditStats {
    pub total: i64,
    pub successful: i64,
    pub failed: i64,
    pub unknown: i64,
    pub by_source: Vec<SourceCount>,
    pub earliest: Option<i64>,
    pub latest: Option<i64>,
}

#[derive(Clone)]
pub struct AuditStore {
    conn: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for AuditStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AuditStore")
    }
}

pub fn db_path() -> PathBuf {
    let mut path = crate::paths::config_dir().unwrap_or_else(|| PathBuf::from("."));
    path.push("myshell");
    path.push("audit.db");
    path
}

impl AuditStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建审计目录失败: {e}"))?;
        }
        let conn = Connection::open(path).map_err(|e| format!("打开审计数据库失败: {e}"))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| format!("设置审计数据库超时失败: {e}"))?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|e| format!("启用审计数据库 WAL 失败: {e}"))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS audit_entries (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                created_at INTEGER NOT NULL,
                connection_id TEXT NOT NULL,
                connection_name TEXT NOT NULL,
                source TEXT NOT NULL CHECK (source IN ('manual', 'mcp', 'cli')),
                command_enc TEXT NOT NULL,
                result_enc TEXT NOT NULL,
                exit_code INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_audit_created ON audit_entries(created_at DESC, id DESC);
            CREATE INDEX IF NOT EXISTS idx_audit_connection ON audit_entries(connection_id, created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_audit_source_time ON audit_entries(source, created_at DESC);
            CREATE TABLE IF NOT EXISTS audit_settings (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                enabled INTEGER NOT NULL DEFAULT 1,
                retention_days INTEGER NOT NULL DEFAULT 30
            );
            INSERT OR IGNORE INTO audit_settings (id, enabled, retention_days) VALUES (1, 1, 30);",
        )
        .map_err(|e| format!("初始化审计数据库失败: {e}"))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Run the 30-day (or user-configured) cleanup without blocking execution
    /// on a failed audit disk. Best-effort by design; `cleanup_expired` exposes
    /// failures to the settings UI.
    pub fn cleanup_best_effort(&self) {
        let settings = match self.get_settings() {
            Ok(settings) => settings,
            Err(error) => {
                log_write_failure(&error);
                return;
            }
        };
        if settings.enabled {
            if let Err(error) = self.cleanup_expired(now_ms()) {
                log_write_failure(&error);
            }
        }
    }

    /// Caller decides how to degrade a failed write (for example, a sanitized
    /// warning). This method never hides a write failure behind Ok.
    pub fn record(&self, key: &[u8; 32], entry: &NewAuditEntry) -> Result<i64> {
        if !self.get_settings()?.enabled {
            return Ok(0);
        }
        if entry.created_at < 0 || entry.connection_id.is_empty() || entry.command.is_empty() {
            return Err("审计记录缺少时间、连接或命令".to_string());
        }
        let command_enc = crypto::encrypt_with_key(key, entry.command.as_bytes())?;
        // Results can contain the command's output, including credentials.
        let result_enc = crypto::encrypt_with_key(key, entry.result.as_bytes())?;
        let conn = self.lock();
        conn.execute(
            "INSERT INTO audit_entries
                (created_at, connection_id, connection_name, source, command_enc, result_enc, exit_code)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                entry.created_at,
                entry.connection_id,
                entry.connection_name,
                entry.source.as_str(),
                command_enc,
                result_enc,
                entry.exit_code,
            ],
        )
        .map_err(|e| format!("写入审计数据库失败: {e}"))?;
        Ok(conn.last_insert_rowid())
    }

    pub fn get_settings(&self) -> Result<AuditSettings> {
        let conn = self.lock();
        let (enabled, days): (i64, i64) = conn
            .query_row(
                "SELECT enabled, retention_days FROM audit_settings WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| format!("读取审计设置失败: {e}"))?;
        if enabled != 0 && enabled != 1 {
            return Err("审计设置已损坏".to_string());
        }
        let days = u32::try_from(days).map_err(|_| "审计保留天数已损坏".to_string())?;
        if !(1..=MAX_RETENTION_DAYS).contains(&days) {
            return Err("审计保留天数超出允许范围".to_string());
        }
        Ok(AuditSettings {
            enabled: enabled == 1,
            retention_days: days,
        })
    }

    pub fn save_settings(&self, settings: &AuditSettings) -> Result<()> {
        if !(1..=MAX_RETENTION_DAYS).contains(&settings.retention_days) {
            return Err("保留天数须在 1 到 3650 天之间".to_string());
        }
        let conn = self.lock();
        conn.execute(
            "UPDATE audit_settings SET enabled = ?1, retention_days = ?2 WHERE id = 1",
            params![settings.enabled as i64, settings.retention_days],
        )
        .map_err(|e| format!("保存审计设置失败: {e}"))?;
        Ok(())
    }

    pub fn query(&self, key: &[u8; 32], filter: &AuditFilter) -> Result<AuditPage> {
        let limit = filter.limit.clamp(1, MAX_PAGE_SIZE);
        let conditions = query_conditions(filter)?;
        let conn = self.lock();
        let where_sql = conditions.sql.as_str();
        let total: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM audit_entries{where_sql}"),
                rusqlite::params_from_iter(conditions.values.iter()),
                |row| row.get(0),
            )
            .map_err(|e| format!("查询审计记录失败: {e}"))?;
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {COLUMNS} FROM audit_entries{where_sql} \
                 ORDER BY created_at DESC, id DESC LIMIT ?1 OFFSET ?2"
            ))
            .map_err(|e| format!("查询审计记录失败: {e}"))?;
        let mut rows = stmt
            .query(params![limit, filter.offset])
            .map_err(|e| format!("查询审计记录失败: {e}"))?;
        let mut items = Vec::with_capacity(limit.min(total.max(0) as u32) as usize);
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("查询审计记录失败: {e}"))?
        {
            items.push(read_record(key, row)?);
        }
        drop(rows);
        Ok(AuditPage { items, total })
    }

    /// Ciphertext export needs no DEK: the log can be inspected/exported while
    /// the vault is locked without weakening encryption at rest.
    pub fn query_encrypted(&self, filter: &AuditFilter) -> Result<Vec<EncryptedAuditRecord>> {
        let limit = filter.limit.clamp(1, MAX_PAGE_SIZE);
        let conditions = query_conditions(filter)?;
        let where_sql = conditions.sql.as_str();
        let conn = self.lock();
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id, created_at, connection_id, connection_name, source,
                        command_enc, result_enc, exit_code
                 FROM audit_entries{where_sql}
                 ORDER BY created_at DESC, id DESC LIMIT ?1 OFFSET ?2"
            ))
            .map_err(|e| format!("查询审计记录失败: {e}"))?;
        let mut rows = stmt
            .query(params![limit, filter.offset])
            .map_err(|e| format!("查询审计记录失败: {e}"))?;
        let mut items = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|e| format!("查询审计记录失败: {e}"))?
        {
            items.push(EncryptedAuditRecord {
                id: row.get(0).map_err(read_error)?,
                created_at: row.get(1).map_err(read_error)?,
                connection_id: row.get(2).map_err(read_error)?,
                connection_name: row.get(3).map_err(read_error)?,
                source: AuditSource::parse(&row.get::<_, String>(4).map_err(read_error)?)?,
                command_enc: row.get(5).map_err(read_error)?,
                result_enc: row.get(6).map_err(read_error)?,
                exit_code: row.get(7).map_err(read_error)?,
            });
        }
        drop(rows);
        Ok(items)
    }

    pub fn stats(&self) -> Result<AuditStats> {
        let conn = self.lock();
        let (total, successful, failed, unknown): (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT COUNT(*),
                    COALESCE(SUM(CASE WHEN exit_code = 0 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN exit_code IS NOT NULL AND exit_code <> 0 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN exit_code IS NULL THEN 1 ELSE 0 END), 0)
                 FROM audit_entries",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(|e| format!("统计审计记录失败: {e}"))?;
        let mut stmt = conn
            .prepare(
                "SELECT source, COUNT(*) FROM audit_entries GROUP BY source ORDER BY source",
            )
            .map_err(|e| format!("统计审计记录失败: {e}"))?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))
            .map_err(|e| format!("统计审计记录失败: {e}"))?;
        let mut by_source = Vec::new();
        for row in rows {
            let (source, count) = row.map_err(|e| format!("统计审计记录失败: {e}"))?;
            by_source.push(SourceCount {
                source: AuditSource::parse(&source)?,
                count,
            });
        }
        let (earliest, latest) = conn
            .query_row(
                "SELECT MIN(created_at), MAX(created_at) FROM audit_entries",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| format!("统计审计记录失败: {e}"))?;
        Ok(AuditStats {
            total,
            successful,
            failed,
            unknown,
            by_source,
            earliest,
            latest,
        })
    }

    /// Delete entries strictly older than `now - retention_days`.
    pub fn cleanup_expired(&self, now_ms: i64) -> Result<u64> {
        let days = self.get_settings()?.retention_days as i64;
        let cutoff = now_ms
            .checked_sub(days.checked_mul(86_400_000).ok_or("保留天数过大".to_string())?)
            .ok_or("审计时间超出范围".to_string())?;
        let conn = self.lock();
        Ok(conn
            .execute("DELETE FROM audit_entries WHERE created_at < ?1", params![cutoff])
            .map_err(|e| format!("清理过期审计记录失败: {e}"))? as u64)
    }

    pub fn cleanup_expired_now(&self) -> Result<u64> {
        self.cleanup_expired(now_ms())
    }

    /// Poisoning must not permanently disable this independent database.
    #[cfg(test)]
    fn poison_for_test(&self) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = self.lock();
            panic!("simulate audit panic");
        }));
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EncryptedAuditRecord {
    pub id: i64,
    pub created_at: i64,
    pub connection_id: String,
    pub connection_name: String,
    pub source: AuditSource,
    pub command_enc: String,
    pub result_enc: String,
    pub exit_code: Option<i32>,
}

const COLUMNS: &str = "id, created_at, connection_id, connection_name, source, command_enc, result_enc, exit_code";

fn read_error(e: rusqlite::Error) -> String {
    format!("读取审计记录失败: {e}")
}

fn read_record(key: &[u8; 32], row: &Row<'_>) -> Result<AuditRecord> {
    let command_enc: String = row.get(5).map_err(read_error)?;
    let result_enc: String = row.get(6).map_err(read_error)?;
    let command_bytes = crypto::decrypt_with_key(key, &command_enc)?;
    let result_bytes = crypto::decrypt_with_key(key, &result_enc)?;
    let command = String::from_utf8(command_bytes.to_vec())
        .map_err(|_| "审计命令不是有效 UTF-8".to_string())?;
    let result = String::from_utf8(result_bytes.to_vec())
        .map_err(|_| "审计结果不是有效 UTF-8".to_string())?;
    Ok(AuditRecord {
        id: row.get(0).map_err(read_error)?,
        created_at: row.get(1).map_err(read_error)?,
        connection_id: row.get(2).map_err(read_error)?,
        connection_name: row.get(3).map_err(read_error)?,
        source: AuditSource::parse(&row.get::<_, String>(4).map_err(read_error)?)?,
        command,
        exit_code: row.get(7).map_err(read_error)?,
        result,
    })
}

struct Conditions {
    sql: String,
    values: Vec<rusqlite::types::Value>,
}

fn query_conditions(filter: &AuditFilter) -> Result<Conditions> {
    let mut sql = String::from(" WHERE 1 = 1");
    let mut values = Vec::new();
    if let Some(id) = &filter.connection_id {
        sql.push_str(" AND connection_id = ?");
        values.push(id.clone().into());
    }
    if let Some(source) = &filter.source {
        sql.push_str(" AND source = ?");
        values.push(AuditSource::parse(source)?.as_str().to_string().into());
    }
    if let Some(from) = filter.from {
        sql.push_str(" AND created_at >= ?");
        values.push(from.into());
    }
    if let Some(to) = filter.to {
        sql.push_str(" AND created_at <= ?");
        values.push(to.into());
    }
    if let (Some(from), Some(to)) = (filter.from, filter.to) {
        if from > to {
            return Err("开始时间不能晚于结束时间".to_string());
        }
    }
    Ok(Conditions { sql, values })
}

/// JSONL is deliberately line-delimited: exporting a large log never requires
/// building the whole file in memory. Plaintext export is opt-in at the caller.
pub fn export_jsonl(
    store: &AuditStore,
    filter: &AuditFilter,
    path: &Path,
    plaintext: bool,
    key: Option<&[u8; 32]>,
) -> Result<u64> {
    if plaintext && key.is_none() {
        return Err("导出明文审计记录需要解锁保险库".to_string());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建导出目录失败: {e}"))?;
    }
    use std::io::Write;
    let mut out = std::io::BufWriter::new(
        std::fs::File::create(path).map_err(|e| format!("创建审计导出文件失败: {e}"))?,
    );
    let mut offset = filter.offset;
    let mut count = 0;
    loop {
        let page_filter = AuditFilter {
            limit: MAX_PAGE_SIZE,
            offset,
            ..filter.clone()
        };
        let records = if plaintext {
            store
                .query(key.expect("checked above"), &page_filter)?
                .items
                .into_iter()
                .map(ExportRecord::Plain)
                .collect::<Vec<_>>()
        } else {
            store
                .query_encrypted(&page_filter)?
                .into_iter()
                .map(ExportRecord::Encrypted)
                .collect::<Vec<_>>()
        };
        if records.is_empty() {
            break;
        }
        offset = offset.checked_add(records.len() as u32).ok_or("导出偏移量溢出".to_string())?;
        count += records.len() as u64;
        let page_len = records.len();
        for record in &records {
            serde_json::to_writer(&mut out, record)
                .map_err(|e| format!("写入审计 JSONL 失败: {e}"))?;
            out.write_all(b"\n")
                .map_err(|e| format!("写入审计 JSONL 失败: {e}"))?;
        }
        if page_len < MAX_PAGE_SIZE as usize {
            break;
        }
    }
    out.flush().map_err(|e| format!("写入审计 JSONL 失败: {e}"))?;
    Ok(count)
}

#[derive(Serialize)]
#[serde(untagged)]
enum ExportRecord {
    Plain(AuditRecord),
    Encrypted(EncryptedAuditRecord),
}

/// Only this generic message should go to operational logs. Error strings from
/// SQLite/OS may include local paths; callers must never log command/result.
pub fn log_write_failure(error: &str) {
    log::warn!("[audit] 写入失败，已降级：{}", redact::scrub_log_text(error));
}

/// Best-effort redaction for fallback diagnostics, never a substitute for not
/// logging command bodies at all.
pub fn redact_command(command: &str) -> String {
    use regex::Regex;
    use std::sync::LazyLock;
    static RULES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
        [
            (r#"(?i)(\s-p)(?:"[^"]*"|'[^']*'|[^\s]+)"#, "${1}***"),
            (
                r#"(?i)((?:--?)?(?:password|passwd|pwd|secret|token|api[_-]?key|access[_-]?key|private[_-]?key)\b[\s:=]+)(?:"[^"]*"|'[^']*'|[^\s;&|]+)"#,
                "${1}***",
            ),
            (r#"(?i)((?:proxy-)?authorization\s*:\s*)(?:bearer\s+)?[^\s"']+)"#, "${1}***"),
            (r"(?i)([a-z][a-z0-9+.-]*://[^\s:/@]+:)[^\s@]+(@)", "${1}***${2}"),
            (r"(\s-u\s+)([^\s:]+):([^\s@]+)", "${1}${2}:***"),
        ]
        .iter()
        .filter_map(|(pattern, replacement)| Regex::new(pattern).ok().map(|re| (re, *replacement)))
        .collect()
    });
    let masked = command
        .lines()
        .map(|line| {
            RULES.iter().fold(line.to_string(), |acc, (re, replacement)| {
                re.replace_all(&acc, *replacement).to_string()
            })
        })
        .collect::<Vec<_>>()
        .join("\n");
    redact::scrub_log_text(&masked).chars().take(200).collect()
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DB: AtomicU64 = AtomicU64::new(0);

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_DB.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "myshell-audit-test-{}-{id}-{}",
                std::process::id(),
                now_ms()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn entry(at: i64, source: AuditSource, command: &str) -> NewAuditEntry {
        NewAuditEntry {
            created_at: at,
            connection_id: "c1".into(),
            connection_name: "测试连接".into(),
            source,
            command: command.into(),
            exit_code: Some(0),
            result: "ok".into(),
        }
    }

    #[test]
    fn command_is_encrypted_at_rest_and_decrypts_only_with_dek() {
        let dir = TempDir::new();
        let path = dir.0.join("audit.db");
        let store = AuditStore::open(&path).unwrap();
        let key = [7u8; 32];
        let command = "mysql --password=do-not-store-me";
        let id = store.record(&key, &entry(1_700_000_000_000, AuditSource::Manual, command)).unwrap();
        assert_eq!(id, 1);
        assert!(!store.query(&key, &AuditFilter::default()).unwrap().items[0].command.is_empty());
        assert!(store.query(&[8u8; 32], &AuditFilter::default()).is_err());

        let conn = Connection::open(&path).unwrap();
        let encrypted: String = conn.query_row("SELECT command_enc FROM audit_entries", [], |r| r.get(0)).unwrap();
        assert!(!encrypted.contains(command));
        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.windows(command.len()).any(|window| window == command.as_bytes()));
    }

    #[test]
    fn invalid_source_is_rejected_for_writes_and_queries() {
        let store = AuditStore::open(&TempDir::new().0.join("audit.db")).unwrap();
        let raw = serde_json::to_value(AuditSource::Manual).unwrap();
        assert!(serde_json::from_value::<AuditSource>(serde_json::json!("script")).is_err());
        assert_eq!(raw, serde_json::json!("manual"));
        let filter = AuditFilter { source: Some("script".into()), ..Default::default() };
        assert!(store.query_encrypted(&filter).is_err());
        assert!(store.cleanup_expired(0).is_ok());
    }

    #[test]
    fn cleanup_deletes_only_expired_rows() {
        let store = AuditStore::open(&TempDir::new().0.join("audit.db")).unwrap();
        let key = [3u8; 32];
        let day = 86_400_000i64;
        let now = 1_700_000_000_000i64;
        store.record(&key, &entry(now - 31 * day, AuditSource::Manual, "old")).unwrap();
        store.record(&key, &entry(now - 30 * day, AuditSource::Cli, "boundary")).unwrap();
        store.record(&key, &entry(now, AuditSource::Mcp, "new")).unwrap();
        assert_eq!(store.cleanup_expired(now).unwrap(), 1);
        assert_eq!(store.query(&key, &AuditFilter::default()).unwrap().total, 2);
    }

    #[test]
    fn pagination_is_stable_for_equal_timestamps_and_empty_last_page() {
        let store = AuditStore::open(&TempDir::new().0.join("audit.db")).unwrap();
        let key = [4u8; 32];
        for command in ["one", "two", "three"] {
            store.record(&key, &entry(42, AuditSource::Manual, command)).unwrap();
        }
        let first = store.query(&key, &AuditFilter { limit: 2, ..Default::default() }).unwrap();
        let second = store.query(&key, &AuditFilter { limit: 2, offset: 2, ..Default::default() }).unwrap();
        let empty = store.query(&key, &AuditFilter { limit: 2, offset: 3, ..Default::default() }).unwrap();
        assert_eq!(first.total, 3);
        assert_eq!(first.items.iter().map(|r| r.id).collect::<Vec<_>>(), vec![3, 2]);
        assert_eq!(second.items.iter().map(|r| r.id).collect::<Vec<_>>(), vec![1]);
        assert!(empty.items.is_empty());
        assert_eq!(empty.total, 3);
    }

    #[test]
    fn disabled_audit_drops_writes_and_stats_count_unknown_exit_code() {
        let store = AuditStore::open(&TempDir::new().0.join("audit.db")).unwrap();
        let key = [5u8; 32];
        assert!(store.get_settings().unwrap().enabled);
        let mut pending = entry(1, AuditSource::Cli, "pending");
        pending.exit_code = None;
        store.record(&key, &pending).unwrap();
        store.save_settings(&AuditSettings { enabled: false, retention_days: 7 }).unwrap();
        assert_eq!(store.record(&key, &entry(2, AuditSource::Manual, "dropped")).unwrap(), 0);
        let stats = store.stats().unwrap();
        assert_eq!((stats.total, stats.unknown), (1, 1));
    }

    #[test]
    fn ciphertext_export_works_without_dek_and_plaintext_export_requires_it() {
        let dir = TempDir::new();
        let store = AuditStore::open(&dir.0.join("audit.db")).unwrap();
        let key = [9u8; 32];
        store.record(&key, &entry(1, AuditSource::Manual, "echo secret")).unwrap();
        let path = dir.0.join("out.jsonl");
        assert!(export_jsonl(&store, &AuditFilter::default(), &path, true, None).is_err());
        assert_eq!(export_jsonl(&store, &AuditFilter::default(), &path, false, None).unwrap(), 1);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("commandEnc"));
        assert!(!text.contains("echo secret"));
        assert_eq!(export_jsonl(&store, &AuditFilter::default(), &path, true, Some(&key)).unwrap(), 1);
        assert!(std::fs::read_to_string(&path).unwrap().contains("echo secret"));
    }

    #[test]
    fn poisoned_mutex_recovers_and_database_stays_usable() {
        let store = AuditStore::open(&TempDir::new().0.join("audit.db")).unwrap();
        store.poison_for_test();
        assert!(store.conn.is_poisoned());
        let key = [10u8; 32];
        store.record(&key, &entry(1, AuditSource::Manual, "after panic")).unwrap();
        assert_eq!(store.query(&key, &AuditFilter::default()).unwrap().total, 1);
    }

    #[test]
    fn fallback_log_redaction_masks_credentials() {
        let masked = redact_command("mysql -pTopSecret TOKEN=abc curl -u bob:secret https://x");
        assert!(!masked.contains("TopSecret"));
        assert!(!masked.contains("abc"));
        assert!(!masked.contains("secret"));
        assert!(masked.contains("***"));
    }
}
