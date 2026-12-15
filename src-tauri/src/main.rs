// In release builds, hide the console window. Debug builds keep it so
// eprintln! / env_logger output is visible during development. We move
// release-mode logs into a rotating file (`<config_dir>/myshell/logs/`)
// so users can still ship us diagnostics.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use myshell_core::*;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tauri::{Emitter, Listener, Manager, State};
use zeroize::Zeroizing;

// ============ Tauri EventSink adapter ============

/// Bridges the core `EventSink` trait to Tauri's `WebviewWindow::emit`.
/// Constructed per-command-call where a core function needs to emit events
/// back to the frontend (ssh_output, sftp progress, ai tokens, etc.).
struct WindowSink(tauri::WebviewWindow);

impl EventSink for WindowSink {
    fn emit_raw(&self, event: &str, payload: serde_json::Value) {
        let _ = self.0.emit(event, payload);
    }
}

// ============ MCP exec_in_tab: pending request registry ============
//
// When the MCP server asks the GUI to run a command in a visible terminal tab,
// the IPC listener emits a "mcp-gui-command" event and then BLOCKS waiting for
// the frontend to call the `mcp_exec_result` Tauri command with the result.
// We use oneshot channels keyed by request_id to connect the waiting IPC
// thread to the Tauri command handler.
use tokio::sync::oneshot;
type PendingExecMap =
    std::sync::Mutex<std::collections::HashMap<String, oneshot::Sender<serde_json::Value>>>;
static PENDING_EXEC: std::sync::LazyLock<PendingExecMap> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

static MCP_TASKS: std::sync::LazyLock<mcp_tasks::TaskStore> =
    std::sync::LazyLock::new(mcp_tasks::TaskStore::default);

static CONNECTION_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 最近一次 MCP 心跳的 epoch 毫秒（0 = 从未）。
///
/// MCP server 每 30 秒发一次 `mcp_presence` IPC。前端空闲自动锁在触发前
/// 查询它：MCP 客户端在线时跳过锁定，否则用户静置会让正在工作的 MCP 工具
/// 撞上 vault_locked（虽然会置前解锁窗，但长任务已经被打断）。
static MCP_PRESENCE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// GUI is authoritative. Grants are bound to one MCP client instance and one
// stable connection id, so another client or a same-named connection cannot
// inherit a confirmation. The map is in-memory and dies with the GUI process.
static MCP_SESSION_GRANTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(String, String), std::time::Instant>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn mcp_resolve_connection_id(app: &tauri::AppHandle, query: &str) -> Option<String> {
    let query = query.trim();
    if query.is_empty() || query.len() > 512 {
        return None;
    }
    let state = app.state::<AppState>();
    let db = state.db.lock().ok()?;
    let connections = db::get_all_connections_plaintext(&db).ok()?;
    if let Some(c) = connections.iter().find(|c| c.id == query) {
        return Some(c.id.clone());
    }
    let matches: Vec<_> = connections
        .iter()
        .filter(|c| {
            c.name == query
                || format!("{}/{}", c.group_path.trim_end_matches('/'), c.name) == query
        })
        .collect();
    if matches.len() == 1 {
        Some(matches[0].id.clone())
    } else {
        None
    }
}

fn mcp_session_grant_live(connection_id: &str, client_instance_id: &str) -> bool {
    if connection_id.is_empty() || client_instance_id.is_empty() {
        return false;
    }
    let now = std::time::Instant::now();
    let mut grants = MCP_SESSION_GRANTS.lock().unwrap_or_else(|e| e.into_inner());
    let key = (connection_id.to_string(), client_instance_id.to_string());
    match grants.get_mut(&key) {
        Some(last_used) => {
            if now.saturating_duration_since(*last_used).as_secs() < 1_800 {
                *last_used = now;
                true
            } else {
                grants.remove(&key);
                false
            }
        }
        None => false,
    }
}

#[tauri::command]
fn mcp_set_session_allowed(
    app: tauri::AppHandle,
    connection_id: String,
    client_instance_id: String,
    granted: bool,
) {
    let Some(connection_id) = mcp_resolve_connection_id(&app, &connection_id) else {
        return;
    };
    if client_instance_id.is_empty() || client_instance_id.len() > 128 {
        return;
    }
    let key = (connection_id, client_instance_id);
    let mut grants = MCP_SESSION_GRANTS.lock().unwrap_or_else(|e| e.into_inner());
    if granted {
        grants.insert(key, std::time::Instant::now());
    } else {
        grants.remove(&key);
    }
}

#[tauri::command]
fn mcp_check_session_allowed(
    app: tauri::AppHandle,
    connection_id: String,
    client_instance_id: String,
) -> bool {
    let Some(connection_id) = mcp_resolve_connection_id(&app, &connection_id) else {
        return false;
    };
    mcp_session_grant_live(&connection_id, &client_instance_id)
}

/// 最近一次 MCP 心跳的 epoch 毫秒（0 = 从未）。前端空闲自动锁触发前调用：
/// MCP 客户端在线时跳过锁定，避免把正在使用的工具锁到 vault_locked。
#[tauri::command]
fn mcp_presence_state() -> u64 {
    MCP_PRESENCE_MS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Frontend → Rust task events. Output is base64 so chunk boundaries cannot
/// corrupt UTF-8 and no remote bytes ever pass through a shell.
#[tauri::command]
fn audit_record_command(
    state: State<AppState>,
    entry: audit::NewAuditEntry,
) -> Result<i64, String> {
    let key = require_dek(&state)?;
    let store = audit_store(&state)?;
    store.record(&key, &entry).map_err(|e| e.to_string())
}

#[tauri::command]
fn mcp_task_update(event: serde_json::Value) -> Result<(), String> {
    let id = event["task_id"].as_str().ok_or("missing task_id")?;
    crate::path_safety::validate_component(id).map_err(|e| format!("invalid task_id: {e}"))?;
    if event["capture_start"].as_bool() == Some(true) {
        if let Some(session_id) = event["session_id"].as_str().filter(|s| !s.is_empty()) {
            mcp_tasks::register_session_capture(session_id, id);
        }
    }
    if event["capture_end"].as_bool() == Some(true) {
        if let Some(session_id) = event["session_id"].as_str().filter(|s| !s.is_empty()) {
            mcp_tasks::unregister_session_capture(session_id);
        }
    }
    if let Some(chunk) = event["output_b64"].as_str() {
        use base64::Engine as _;
        let cleaned: String = chunk.chars().filter(|c| !c.is_whitespace()).collect();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(cleaned)
            .map_err(|e| format!("invalid output_b64: {e}"))?;
        MCP_TASKS.append_output(id, event["stream"].as_str() == Some("stderr"), &bytes)?;
    }
    if let Some(status) = event["status"].as_str() {
        let status = match status {
            "running" => mcp_tasks::TaskStatus::Running,
            "confirming" => mcp_tasks::TaskStatus::Confirming,
            "succeeded" => mcp_tasks::TaskStatus::Succeeded,
            "failed" => mcp_tasks::TaskStatus::Failed,
            "cancelled" => mcp_tasks::TaskStatus::Cancelled,
            "timed_out" => mcp_tasks::TaskStatus::TimedOut,
            _ => mcp_tasks::TaskStatus::Unknown,
        };
        let result = event
            .get("result")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let error = event["error"].as_str().map(str::to_string);
        let remote = event["possible_remote_still_running"]
            .as_bool()
            .unwrap_or(false);
        let phase = event["phase"].as_str().unwrap_or("running").to_string();
        if MCP_TASKS.get(id).is_ok() {
            MCP_TASKS.patch(id, |r| {
                r.status = status;
                r.phase = phase;
                r.result = result;
                r.error = error;
                r.possible_remote_still_running = remote;
            })?;
        } else {
            let connection = event["connection"].as_str().unwrap_or("gui").to_string();
            let mut record =
                mcp_tasks::TaskRecord::new(id.to_string(), "exec_gui", connection, &phase);
            record.connection_id = event["connection_id"].as_str().map(str::to_string);
            record.session_id = event["session_id"].as_str().map(str::to_string);
            record.tab_id = event["tab_id"].as_str().map(str::to_string);
            record.status = status;
            record.result = result;
            record.error = error;
            record.possible_remote_still_running = remote;
            MCP_TASKS.put(record)?;
        }
    }
    Ok(())
}

#[tauri::command]
fn mcp_task_cancel(app: tauri::AppHandle, task_id: String) -> Result<bool, String> {
    MCP_TASKS.patch(&task_id, |r| r.cancel_requested = true)?;
    let record = MCP_TASKS.get(&task_id)?;
    if let Some(conn_id) = record.connection_id.as_ref() {
        let _ = app.emit(
            "mcp-gui-command",
            serde_json::json!({
                "action": "cancel_task", "connection_id": conn_id, "task_id": task_id
            }),
        );
    }
    Ok(true)
}

// ============ Command audit ============

fn audit_record(
    state: &AppState,
    key: Option<&[u8; 32]>,
    entry: audit::NewAuditEntry,
) {
    let (Some(key), Some(store)) = (key, state.audit.as_ref()) else { return };
    if let Err(error) = store.record(key, &entry) {
        audit::log_write_failure(&error);
    }
}

fn audit_store(state: &AppState) -> Result<&audit::AuditStore, String> {
    state.audit.as_ref().ok_or_else(|| "审计数据库不可用，请检查日志后重试".to_string())
}

#[tauri::command]
fn audit_get_settings(state: State<AppState>) -> Result<audit::AuditSettings, String> {
    audit_store(&state)?.get_settings().map_err(|e| e.to_string())
}

#[tauri::command]
fn audit_save_settings(state: State<AppState>, settings: audit::AuditSettings) -> Result<(), String> {
    audit_store(&state)?.save_settings(&settings).map_err(|e| e.to_string())
}

#[tauri::command]
fn audit_list_entries(state: State<AppState>, filter: audit::AuditFilter) -> Result<audit::AuditPage, String> {
    let key = require_dek(&state)?;
    audit_store(&state)?.query(&key, &filter).map_err(|e| e.to_string())
}

#[tauri::command]
fn audit_get_stats(state: State<AppState>) -> Result<audit::AuditStats, String> {
    audit_store(&state)?.stats().map_err(|e| e.to_string())
}

#[tauri::command]
fn audit_cleanup_expired(state: State<AppState>) -> Result<u64, String> {
    audit_store(&state)?.cleanup_expired_now().map_err(|e| e.to_string())
}

#[tauri::command]
fn audit_export_entries(
    state: State<AppState>,
    filter: audit::AuditFilter,
    path: String,
    plaintext: bool,
) -> Result<u64, String> {
    let key = require_dek(&state)?;
    audit::export_jsonl(audit_store(&state)?, &filter, std::path::Path::new(&path), plaintext, Some(&key))
        .map_err(|e| e.to_string())
}

// ============ OpenSSH known_hosts ============

static KNOWN_HOSTS_PREVIEW: std::sync::LazyLock<
    std::sync::Mutex<Option<(std::path::PathBuf, known_hosts::KnownHostPreview)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

#[tauri::command]
fn plan_known_hosts_import(state: State<AppState>, path: String) -> Result<serde_json::Value, String> {
    let preview = known_hosts::parse_known_hosts_file(std::path::Path::new(&path))?;
    let planned = {
        let db = state.db.lock().map_err(|e| e.to_string())?;
        known_hosts::plan_import(&db, &preview)?
    };
    *KNOWN_HOSTS_PREVIEW.lock().unwrap_or_else(|e| e.into_inner()) = Some((path.into(), preview.clone()));
    Ok(serde_json::json!({
        "items": planned,
        "errors": preview.errors,
    }))
}

#[tauri::command]
fn apply_known_hosts_import(state: State<AppState>, line_numbers: Vec<usize>) -> Result<known_hosts::KnownHostImportResult, String> {
    let (_, preview) = KNOWN_HOSTS_PREVIEW.lock().unwrap_or_else(|e| e.into_inner())
        .clone().ok_or("请先选择并预览 known_hosts 文件")?;
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let plan = known_hosts::plan_import(&db, &preview)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string()).unwrap_or_default();
    known_hosts::apply_import_plan(&db, &plan, &line_numbers, &now)
}

#[tauri::command]
fn list_known_hosts_for_export(state: State<AppState>) -> Result<Vec<known_hosts::KnownHostExportRecord>, String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::get_known_host_export(&db).map_err(|e| e.to_string())
}

#[tauri::command]
fn export_known_hosts(records: Vec<known_hosts::KnownHostExportRecord>, path: String) -> Result<usize, String> {
    known_hosts::export_to_file(std::path::Path::new(&path), &records)
}

// ============ Connection Management Commands ============

#[tauri::command]
fn get_connections(state: State<AppState>) -> Result<Vec<ConnectionConfig>, String> {
    let key = require_dek(&state)?;
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::get_all_connections(&db, &key).map_err(|e| e.to_string())
}

#[tauri::command]
fn save_connection(state: State<AppState>, mut config: ConnectionConfig) -> Result<(), String> {
    let key = require_dek(&state)?;
    // Move the password out of the in-memory config before persisting so the
    // plaintext value never lands in SQLite. The keyring is the only store.
    let pw = config.password.take();
    let key_passphrase = config.key_passphrase.take();
    if matches!(config.auth_method.as_str(), "password" | "keyboard-interactive") {
        if let Some(p) = pw.as_ref() {
            secrets::set_password(&config.id, p, &key)?;
        }
    } else {
        secrets::delete_password(&config.id)?;
    }
    if config.auth_method == "key" && !config.use_agent && !config.clear_private_key {
        if let Some(passphrase) = key_passphrase.as_ref().filter(|p| !p.is_empty()) {
            secrets::set_key_passphrase(&config.id, passphrase, &key)?;
        }
    } else {
        secrets::delete_key_passphrase(&config.id)?;
    }

    // Proxy password: same pattern. An empty proxy_password means "leave the
    // existing keyring entry alone" (UI leaves the field blank when editing
    // a connection that already has a proxy password). A non-empty value
    // overwrites; switching proxy_type to "none" deletes the entry.
    let proxy_pw = config.proxy_password.take();
    match config.proxy_type.as_str() {
        "none" | "" => {
            // Clear any stale proxy credential so flipping type back doesn't
            // reuse a forgotten secret.
            let _ = secrets::delete_proxy_password(&config.id);
        }
        _ => {
            if let Some(p) = proxy_pw.as_ref().filter(|s| !s.is_empty()) {
                secrets::set_proxy_password(&config.id, p, &key)?;
            }
            // Empty proxy_pw on save: leave existing entry intact (edit flow
            // doesn't re-collect password). The connect path resolves from
            // keyring, so a stale None here just means "no auth attempted".
        }
    }

    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::save_connection(&db, &key, &config).map_err(|e| e.to_string())?;
    if let Some(secret) = config
        .otp_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        db::save_connection_otp(&db, &key, &config.id, secret, &config.otp_kind)
            .map_err(|e| e.to_string())?;
    } else if config.clear_otp {
        db::delete_connection_otp(&db, &config.id).map_err(|e| e.to_string())?;
    }
    if let Some(cert) = config
        .certificate_pub
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        db::save_connection_certificate(&db, &key, &config.id, cert)
            .map_err(|e| e.to_string())?;
    } else if config.clear_certificate {
        db::delete_connection_certificate(&db, &config.id).map_err(|e| e.to_string())?;
    }
    CONNECTION_REVISION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

#[tauri::command]
fn delete_connection(state: State<AppState>, id: String) -> Result<(), String> {
    // Soft-delete: the row is kept (stamped deleted_at) so it can be restored
    // from the recycle bin, and its keyring credentials are KEPT so a restore
    // works without re-entering the password. The db layer returns the ids of
    // any connections hard-purged to respect the 30-row cap — only those get a
    // keyring cleanup (they're gone for good).
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let purged_ids = db::delete_connection(&db, &id).map_err(|e| e.to_string())?;
    for pid in &purged_ids {
        if let Err(e) = secrets::delete_password(pid) {
            log::warn!(
                "[delete_connection] keyring purge password failed for {}: {}",
                pid,
                e
            );
        }
        let _ = secrets::delete_key_passphrase(pid);
        if let Err(e) = secrets::delete_proxy_password(pid) {
            log::warn!(
                "[delete_connection] keyring purge proxy password failed for {}: {}",
                pid,
                e
            );
        }
    }
    log::info!(
        "[delete_connection] soft-deleted {} (purged {} overflow recycle rows)",
        id,
        purged_ids.len()
    );
    CONNECTION_REVISION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

/// Forget the stored host key for (host, port) so the next connect re-runs
/// trust-on-first-use. Recovery path for a legitimate server-side host-key
/// change (OS reinstall / regenerated host keys) that the MITM defense would
/// otherwise reject forever as "Unknown server key". Scoped to host+port
/// exactly like the known_hosts store, so resetting one connection doesn't
/// touch another host's trust anchor.
#[tauri::command]
fn reset_known_host(state: State<AppState>, host: String, port: u16) -> Result<(), String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::delete_known_host(&db, &host, port).map_err(|e| e.to_string())?;
    log::info!(
        "[reset_known_host] cleared stored host key for {} (port {})",
        redact::host(&host),
        port
    );
    Ok(())
}

/// Clone a connection: same config, new UUID + incremented name suffix.
/// Name collisions are resolved by scanning `name`, `name(1)`, `name(2)`, …
/// until a free slot is found. The keyring entry is also duplicated so the
/// copy is connectable without re-entering the password.
#[tauri::command]
fn copy_connection(state: State<AppState>, src_id: String) -> Result<ConnectionConfig, String> {
    let key = require_dek(&state)?;
    let new_id = uuid::Uuid::new_v4().to_string();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_string());

    let mut cfg = {
        let db = state.db.lock().map_err(|e| e.to_string())?;
        let src = db::get_connection(&db, &key, &src_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Source connection not found".to_string())?;
        // Find the next available `name(N)` slot. Strip any existing `(N)`
        // suffix off the source name first so copy-of-copy produces
        // `foo(1)` → `foo(2)` rather than `foo(1)(1)`.
        let base = strip_name_suffix(&src.name);
        let mut candidate = format!("{}(1)", base);
        let mut n = 1;
        while db::connection_name_exists(&db, &candidate).map_err(|e| e.to_string())? {
            n += 1;
            candidate = format!("{}({})", base, n);
        }
        ConnectionConfig {
            id: new_id.clone(),
            name: candidate,
            created_at: now,
            // password is transient — sourced from keyring below.
            password: None,
            ..src
        }
    };

    // Clone keyring entry so the copy inherits the source's password. A
    // missing entry (e.g. key auth) is fine — auth_method is also cloned.
    if cfg.auth_method == "password" {
        if let Some(pw) = secrets::get_password(&src_id, &key).map_err(|e| e.to_string())? {
            secrets::set_password(&new_id, &pw, &key)?;
            cfg.password = Some(pw.to_string());
        }
    }
    if let Some(passphrase) = secrets::get_key_passphrase(&src_id, &key).map_err(|e| e.to_string())? {
        secrets::set_key_passphrase(&new_id, &passphrase, &key)?;
    }
    // Same treatment for the proxy password — copy it under the new id so
    // the duplicated connection can dial through the same proxy.
    if cfg.proxy_type != "none" {
        if let Some(pw) = secrets::get_proxy_password(&src_id, &key).map_err(|e| e.to_string())? {
            secrets::set_proxy_password(&new_id, &pw, &key)?;
            cfg.proxy_password = Some(pw.to_string());
        }
    }

    let db = state.db.lock().map_err(|e| e.to_string())?;
    // 私钥正文不在 get_all_connections 的返回里（ConnectionConfig 的
    // private_key_pem 是 skip_serializing），而 save_connection 只按新 id 查
    // 既有加密列——新 id 查不到就写 NULL，复制出的密钥连接因此无法认证。
    // 显式把源私钥读进新配置，交给 save_connection 加密写入新 id。
    if cfg.auth_method == "key" && !cfg.use_agent && cfg.has_private_key {
        cfg.private_key_pem =
            db::get_private_key_pem(&db, &key, &src_id).map_err(|e| e.to_string())?;
    }
    db::save_connection(&db, &key, &cfg).map_err(|e| e.to_string())?;
    Ok(cfg)
}

/// Strip a trailing `(N)` from a name so copies don't stack suffixes:
/// `foo` → `foo`, `foo(1)` → `foo`, `foo(2)` → `foo`.
fn strip_name_suffix(name: &str) -> String {
    if let Some(open) = name.rfind('(') {
        let after = &name[open + 1..];
        if after.ends_with(')') {
            let inner = &after[..after.len() - 1];
            if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_digit()) {
                return name[..open].to_string();
            }
        }
    }
    name.to_string()
}

// ============ Encrypted Import/Export ============
//
// Dump format: JSON envelope with base64-encoded salt/nonce/ciphertext.
// Plaintext is a JSON object: schema / exported_at / folders plus a
// `connections` array. Import deserializes that array into
// `Vec<ConnectionConfig>`; export does NOT serialize `ConnectionConfig`
// directly (see `export_connection_json`).
// AES-256-GCM + PBKDF2-HMAC-SHA256 — see `crypto.rs` for parameters.

/// Import-side dump shape.
///
/// Export deliberately does not reuse this type. `ConnectionConfig` marks
/// `password` / `key_passphrase` / `proxy_password` / `private_key_pem` as
/// `skip_serializing` so they can never cross the IPC boundary into the
/// webview; serializing a `ConnectionConfig` dump therefore silently dropped
/// every credential — the backup reported success and restore had nothing to
/// restore. Export injects those keys into the JSON object by hand, keeping
/// the same field names so old dumps still import.
#[derive(Deserialize)]
struct ConnectionDump {
    /// Schema/format bump — bump on incompatible plaintext shape changes.
    /// Currently always 1.
    schema: u32,
    /// UTC export timestamp (epoch seconds) — informational only.
    exported_at: u64,
    connections: Vec<ConnectionConfig>,
    /// Folder paths dumped alongside connections so group structure survives
    /// a round-trip. Missing on imports from older dumps.
    #[serde(default)]
    folders: Vec<String>,
}

/// Serialize one connection for the backup dump, re-adding the four fields
/// `ConnectionConfig` skips (`password`, `key_passphrase`, `proxy_password`,
/// `private_key_pem`). Field names match the old format exactly.
fn export_connection_json(
    conn: &ConnectionConfig,
    private_key_pem: Option<&str>,
) -> Result<serde_json::Value, String> {
    let mut value = serde_json::to_value(conn).map_err(|e| format!("JSON encode: {e}"))?;
    let obj = value
        .as_object_mut()
        .ok_or_else(|| "JSON encode: connection is not an object".to_string())?;
    if let Some(p) = conn.password.as_deref() {
        obj.insert("password".into(), p.into());
    }
    if let Some(p) = conn.key_passphrase.as_deref() {
        obj.insert("key_passphrase".into(), p.into());
    }
    if let Some(p) = conn.proxy_password.as_deref() {
        obj.insert("proxy_password".into(), p.into());
    }
    if let Some(p) = private_key_pem {
        obj.insert("private_key_pem".into(), p.into());
    }
    Ok(value)
}

/// Outcome of `export_connections`.
///
/// `missing_credentials` exists because the previous version collapsed every
/// keyring failure into "no password stored": a locked credential manager, a
/// corrupt entry, and a genuine decryption error all produced `None`, the
/// command still returned `Ok(count)`, and the UI showed a success toast. The
/// user believed they had a complete off-machine backup and only discovered
/// otherwise at restore time, on a machine where the credentials were gone.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportConnectionsResult {
    pub exported: usize,
    /// Human-readable `name (host)` for each connection whose stored password
    /// or proxy password could not be read. Empty in the happy path.
    pub missing_credentials: Vec<String>,
}

/// Export every connection (with keyring-fetched passwords) and every folder
/// to an encrypted JSON envelope written to `path`.
#[tauri::command]
fn export_connections(
    state: State<AppState>,
    passphrase: String,
    path: String,
) -> Result<ExportConnectionsResult, String> {
    let passphrase = Zeroizing::new(passphrase);
    let key = require_dek(&state)?;
    let (connections, folders, missing) = {
        let db = state.db.lock().map_err(|e| e.to_string())?;
        let mut conns = db::get_all_connections(&db, &key).map_err(|e| e.to_string())?;
        let mut missing: Vec<String> = Vec::new();
        let mut exported: Vec<serde_json::Value> = Vec::with_capacity(conns.len());
        // Populate each config's transient password from the keyring so the
        // dump is importable on a fresh machine. Anything other than a clean
        // read is recorded so the UI can warn — the dump is written either way
        // (a partial backup is better than none), but never silently.
        for c in conns.iter_mut() {
            let label = format!("{} ({})", c.name, c.host);
            if matches!(c.auth_method.as_str(), "password" | "keyboard-interactive") {
                match secrets::get_password(&c.id, &key) {
                    Ok(Some(pw)) => c.password = Some(pw.to_string()),
                    Ok(None) => missing.push(format!("{label} — 未保存密码")),
                    Err(e) => {
                        log::warn!("[export] 读取 {} 的密码失败: {}", label, e);
                        missing.push(format!("{label} — 读取失败（{e}）"));
                    }
                }
            }
            if c.auth_method == "key" && !c.use_agent {
                match secrets::get_key_passphrase(&c.id, &key) {
                    Ok(Some(passphrase)) => c.key_passphrase = Some(passphrase.to_string()),
                    Ok(None) => {}
                    Err(e) => {
                        log::warn!("[export] 读取 {} 的私钥口令失败: {}", label, e);
                        missing.push(format!("{label} — 私钥口令读取失败（{e}）"));
                    }
                }
            }
            if c.proxy_type != "none" {
                match secrets::get_proxy_password(&c.id, &key) {
                    Ok(Some(pw)) => c.proxy_password = Some(pw.to_string()),
                    Ok(None) => missing.push(format!("{label} — 未保存代理密码")),
                    Err(e) => {
                        log::warn!("[export] 读取 {} 的代理密码失败: {}", label, e);
                        missing.push(format!("{label} — 代理密码读取失败（{e}）"));
                    }
                }
            }
            // 私钥正文不在 get_all_connections 的返回里（ConnectionConfig 的
            // private_key_pem 是 skip_serializing，刻意不进 webview），备份必须
            // 单独从加密列读一次，否则导出文件里根本没有 key。
            let pem = if c.auth_method == "key" && !c.use_agent {
                match db::get_private_key_pem(&db, &key, &c.id) {
                    Ok(Some(pem)) => Some(pem),
                    Ok(None) => {
                        if c.has_private_key {
                            missing.push(format!("{label} — 私钥缺失"));
                        }
                        None
                    }
                    Err(e) => {
                        log::warn!("[export] 读取 {} 的私钥失败: {}", label, e);
                        missing.push(format!("{label} — 私钥读取失败（{e}）"));
                        None
                    }
                }
            } else {
                None
            };
            exported.push(export_connection_json(c, pem.as_deref())?);
        }
        let folders = db::list_folders(&db).map_err(|e| e.to_string())?;
        (exported, folders, missing)
    };

    let count = connections.len();
    let dump = serde_json::json!({
        "schema": 1,
        "exported_at": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        "connections": connections,
        "folders": folders,
    });
    let plaintext = serde_json::to_vec(&dump).map_err(|e| format!("JSON encode: {}", e))?;
    let envelope = crypto::encrypt(&plaintext, &passphrase)?;
    std::fs::write(&path, envelope).map_err(|e| format!("write {}: {}", path, e))?;
    if !missing.is_empty() {
        log::warn!(
            "[export] 导出完成，但 {} 项凭据未能读取：{}",
            missing.len(),
            missing.join("; ")
        );
    }
    Ok(ExportConnectionsResult {
        exported: count,
        missing_credentials: missing,
    })
}

/// Import connections + folders from an encrypted dump at `path`. Each
/// imported connection gets a fresh UUID to avoid colliding with existing
/// entries (so re-importing the same file is idempotent at the file level
/// but produces duplicate connections — the user can clean up after).
/// Returns the number of connections imported.
#[tauri::command]
fn import_connections(
    state: State<AppState>,
    passphrase: String,
    path: String,
) -> Result<usize, String> {
    let passphrase = Zeroizing::new(passphrase);
    let key = require_dek(&state)?;
    let envelope = std::fs::read_to_string(&path).map_err(|e| format!("read {}: {}", path, e))?;
    let plaintext = crypto::decrypt(&envelope, &passphrase)?;
    let dump: ConnectionDump =
        serde_json::from_slice(&plaintext).map_err(|e| format!("decode dump: {}", e))?;

    const MAX_IMPORT: usize = 5000;
    if dump.connections.len() > MAX_IMPORT {
        return Err(format!(
            "导入条目过多（{} > {}）",
            dump.connections.len(),
            MAX_IMPORT
        ));
    }
    if dump.folders.len() > 1000 {
        return Err("文件夹数量过多".to_string());
    }

    let count = dump.connections.len();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_string());

    {
        let db = state.db.lock().map_err(|e| e.to_string())?;
        // Folders first so connection FK-style grouping doesn't reference a
        // missing path. INSERT OR IGNORE keeps re-imports from erroring on
        // duplicate folder paths.
        for f in &dump.folders {
            let _ = db::save_folder(&db, f, &now);
        }
        for mut c in dump.connections.into_iter() {
            let new_id = uuid::Uuid::new_v4().to_string();
            // Stash the password (if present) into the keyring under the new
            // ID before clearing it from the in-memory config — save_connection
            // would otherwise skip the keyring write.
            if matches!(c.auth_method.as_str(), "password" | "keyboard-interactive") {
                if let Some(pw) = c.password.as_ref() {
                    secrets::set_password(&new_id, pw, &key)?;
                }
            }
            if c.auth_method == "key" && !c.use_agent {
                if let Some(passphrase) = c.key_passphrase.as_ref() {
                    secrets::set_key_passphrase(&new_id, passphrase, &key)?;
                }
            }
            // Same for proxy password — write under new id, clear from config.
            if c.proxy_type != "none" {
                if let Some(pw) = c.proxy_password.as_ref() {
                    secrets::set_proxy_password(&new_id, pw, &key)?;
                }
            }
            c.id = new_id;
            c.created_at = now.clone();
            c.password = None;
            c.key_passphrase = None;
            c.proxy_password = None;
            db::save_connection(&db, &key, &c).map_err(|e| e.to_string())?;
        }
    }
    Ok(count)
}

// ============ Vault Commands ============
//
// Master-password gate. The frontend calls vault_status on startup to
// decide which screen to render: setup (no salt on disk yet) or unlock
// (salt present, master_key not yet loaded into AppState). Both flows
// end with master_key populated, after which the connection commands
// can run.

// require_dek is now in myshell_core (takes &AppState). Deref coercion
// from &State<AppState> → &AppState makes existing call sites work unchanged.

#[derive(Serialize)]
struct VaultStatus {
    initialized: bool,
    unlocked: bool,
}

#[tauri::command]
fn vault_status(state: State<AppState>) -> VaultStatus {
    let initialized = vault::is_initialized();
    let unlocked = state.dek.lock().map(|k| k.is_some()).unwrap_or(false);
    VaultStatus {
        initialized,
        unlocked,
    }
}

/// First-time setup:
/// 1. Generate random salt for password derivation
/// 2. Derive master_key from passphrase
/// 3. Generate random DEK (data encryption key)
/// 4. Encrypt DEK with master_key and store
/// 5. Create verifier for password verification
/// 6. Migrate any existing plaintext DB rows
#[tauri::command]
fn setup_vault(state: State<AppState>, passphrase: String) -> Result<(), String> {
    // 主密码是本进程里价值最高的机密：命令一返回就把这份拷贝擦掉。
    let passphrase = Zeroizing::new(passphrase);
    if passphrase.len() < 6 {
        return Err("主密码至少 6 个字符".into());
    }
    if vault::is_initialized() {
        return Err("Vault 已初始化，请使用解锁".into());
    }

    // Generate salt + derive master_key from passphrase at the current
    // default iteration count (600k as of this build).
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let master_key = crypto::derive_master_key(&passphrase, &salt);

    // Generate random DEK (32 bytes)
    let mut dek = Zeroizing::new([0u8; 32]);
    rand::thread_rng().fill_bytes(&mut dek[..]);

    // Encrypt DEK with master_key
    let encrypted_dek = crypto::encrypt_with_key(&master_key, &dek[..])?;

    // Create verifier for password verification
    let verifier = crypto::make_verifier(&master_key)?;

    // Persist salt + verifier + encrypted_dek + KDF metadata as ONE atomic
    // record. Writing these as separate files could leave a partial vault that
    // no passphrase can open (see `VaultBundle`).
    vault::write_vault_bundle(
        &salt,
        &verifier,
        Some(&encrypted_dek),
        &vault::default_kdf_meta(),
    )?;

    // Populate dek before triggering DB migration
    {
        let mut slot = state.dek.lock().map_err(|e| e.to_string())?;
        *slot = Some(dek.clone());
    }

    // Migrate any pre-vault DB content
    let mut conn = state.db.lock().map_err(|e| e.to_string())?;
    if let Err(e) = db::migrate_to_vault(&mut conn, &dek) {
        return Err(format!("数据迁移失败: {}", e));
    }
    if let Err(e) = db::migrate_plaintext_history(&mut conn, &dek) {
        log::warn!("[vault] history encryption migration failed: {}", e);
    }
    Ok(())
}

/// Unlock: verify passphrase and decrypt DEK
#[tauri::command]
fn unlock_vault(state: State<AppState>, passphrase: String) -> Result<(), String> {
    let passphrase = Zeroizing::new(passphrase);
    // Check lockout status first
    let mut lockout = vault::LockoutState::load();
    if let Some(remaining) = lockout.check_lockout() {
        return Err(format!("密码错误次数过多，请等待 {} 秒后重试", remaining));
    }

    let salt = vault::read_salt().ok_or_else(|| "Vault 未初始化".to_string())?;
    let verifier = vault::read_verifier().ok_or_else(|| "Vault 未初始化".to_string())?;
    // dek.enc may be missing on vaults created by a pre-DEK build (before
    // commit bd530e6). Those builds encrypted column data directly with the
    // PBKDF2-derived master_key, so if the verifier passes we can recover
    // by reusing master_key as the DEK — existing rows stay readable. We
    // persist a freshly-encrypted dek.enc below so future unlocks go through
    // the normal path.
    let encrypted_dek_opt = vault::read_encrypted_dek();

    // Pick the iteration count to derive with. Vaults created after the
    // 200k→600k bump ship a `vault.kdf` metadata file; older vaults don't,
    // and we fall back to the legacy 200k count so we can still authenticate
    // them. On a successful unlock of an old vault we transparently re-KDF
    // and re-encrypt everything under 600k (see below).
    let (iterations, kdf_meta_present) = match vault::read_kdf_meta() {
        Some(meta) => (meta.iterations, true),
        None => (crypto::LEGACY_PBKDF2_ITERATIONS, false),
    };
    let master_key = crypto::derive_master_key_with_iterations(&passphrase, &salt, iterations);
    if !crypto::check_verifier(&master_key, &verifier) {
        // Record failed attempt
        lockout.record_failure()?;
        return Err("密码错误".to_string());
    }

    // Recover DEK. New vaults: decrypt dek.enc with master_key. Legacy
    // pre-DEK vaults (dek.enc missing): master_key IS the dek — the old
    // build used it directly to encrypt columns, so reusing it preserves
    // existing rows without re-encrypting the whole DB.
    let dek: Zeroizing<[u8; 32]> = match encrypted_dek_opt {
        Some(blob) => {
            let bytes = crypto::decrypt_with_key(&master_key, &blob)?;
            Zeroizing::new(
                bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| "DEK 长度错误".to_string())?,
            )
        }
        None => {
            eprintln!("[vault] legacy pre-DEK vault detected — reusing master_key as DEK");
            master_key
        }
    };

    // Success - reset failure counters
    lockout.record_success();

    // Legacy migration: if the vault predates the KDF metadata file, the
    // verifier + DEK are still derived at the old 200k count. Re-derive a
    // fresh 600k master_key from the same passphrase/salt and re-encrypt
    // both blobs in place. From the next launch onward, unlock reads the
    // metadata and goes straight to 600k.
    if !kdf_meta_present {
        let new_master_key = crypto::derive_master_key(&passphrase, &salt);
        match crypto::encrypt_with_key(&new_master_key, &dek[..]) {
            Ok(new_encrypted_dek) => match crypto::make_verifier(&new_master_key) {
                Ok(new_verifier) => {
                    // One atomic commit of the re-derived record. This is also
                    // where a pre-bundle vault gets migrated to `vault.bundle`.
                    match vault::write_vault_bundle(
                        &salt,
                        &new_verifier,
                        Some(&new_encrypted_dek),
                        &vault::default_kdf_meta(),
                    ) {
                        Ok(()) => eprintln!(
                            "[vault] KDF migration: re-derived at 600k iterations, \
                             migrated to the atomic bundle"
                        ),
                        Err(e) => {
                            eprintln!("[vault] KDF migration: failed to persist: {}", e)
                        }
                    }
                }
                Err(e) => eprintln!("[vault] KDF migration: failed to build verifier: {}", e),
            },
            Err(e) => eprintln!("[vault] KDF migration skipped: {}", e),
        }
    }

    let mut slot = state.dek.lock().map_err(|e| e.to_string())?;
    *slot = Some(dek.clone());

    // Encrypt any plaintext history rows left over from a pre-encryption
    // build (idempotent — only touches rows with NULL command_enc).
    {
        let mut conn = state.db.lock().map_err(|e| e.to_string())?;
        if let Err(e) = db::migrate_plaintext_history(&mut conn, &dek) {
            log::warn!("[vault] history encryption migration failed: {}", e);
        }
    }
    Ok(())
}

/// Lock: drop the in-memory DEK
///
/// The slot holds a `Zeroizing`, so assigning `None` actually scrubs the
/// 32 key bytes instead of leaving them in freed memory. This is what makes
/// the command honest — before, "lock" only released the allocation.
#[tauri::command]
fn lock_vault(state: State<AppState>) -> Result<(), String> {
    let mut slot = state.dek.lock().map_err(|e| e.to_string())?;
    *slot = None;
    Ok(())
}

/// Verify the master password (KDF + verifier) with the shared lockout
/// policy. Shared by the `verify_password` UI command and the atomic reveal
/// commands below. Ok(()) = password correct; Err = wrong password (after
/// lockout accounting) or lockout active.
fn verify_master_password_inner(passphrase: &str) -> Result<(), String> {
    let mut lockout = vault::LockoutState::load();
    if let Some(remaining) = lockout.check_lockout() {
        return Err(format!("密码错误次数过多，请等待 {} 秒后重试", remaining));
    }

    let salt = vault::read_salt().ok_or_else(|| "Vault 未初始化".to_string())?;
    let verifier = vault::read_verifier().ok_or_else(|| "Vault 未初始化".to_string())?;

    // Match unlock_vault's iteration-count logic: prefer vault.kdf metadata,
    // fall back to legacy 200k for old vaults.
    let iterations = match vault::read_kdf_meta() {
        Some(meta) => meta.iterations,
        None => crypto::LEGACY_PBKDF2_ITERATIONS,
    };
    let master_key = crypto::derive_master_key_with_iterations(passphrase, &salt, iterations);
    if crypto::check_verifier(&master_key, &verifier) {
        lockout.record_success();
        return Ok(());
    }
    // record_failure always returns Err with a friendly message — covers
    // both the "this attempt failed" case and the lockout / daily-limit
    // caps. We surface it so the UI can show "locked for N seconds".
    Err(lockout
        .record_failure()
        .err()
        .unwrap_or_else(|| "密码错误".to_string()))
}

/// Verify login password (for the UI's inline password-check dialog).
#[tauri::command]
fn verify_password(passphrase: String) -> Result<bool, String> {
    let passphrase = Zeroizing::new(passphrase);
    verify_master_password_inner(&passphrase)?;
    Ok(true)
}

/// SECURITY BOUNDARY: reveal a stored connection password. The master
/// password re-verification happens HERE, in the backend, in the same
/// command as the decryption — a compromised webview can no longer bypass
/// the "confirm before reveal" step by calling a decrypt-only command
/// (the old `get_connection_password` only required an unlocked vault).
#[tauri::command]
fn reveal_connection_password(
    state: State<AppState>,
    id: String,
    passphrase: String,
) -> Result<Option<String>, String> {
    let passphrase = Zeroizing::new(passphrase);
    let key = require_dek(&state)?;
    verify_master_password_inner(&passphrase)?;
    secrets::get_password(&id, &key).map(|p| p.map(|s| s.to_string()))
}

/// Reveal a stored proxy password after backend master-password verification.
#[tauri::command]
fn reveal_connection_proxy_password(
    state: State<AppState>,
    id: String,
    passphrase: String,
) -> Result<Option<String>, String> {
    let passphrase = Zeroizing::new(passphrase);
    let key = require_dek(&state)?;
    verify_master_password_inner(&passphrase)?;
    secrets::get_proxy_password(&id, &key).map(|p| p.map(|s| s.to_string()))
}

/// Get lockout status info for the UI
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LockoutInfo {
    /// Current consecutive failure count
    consecutive_failures: u32,
    /// Daily failure count
    daily_failures: u32,
    /// Last failure time as Unix timestamp
    last_failure_time: Option<u64>,
    /// Seconds remaining in lockout (if locked)
    lockout_remaining: Option<u64>,
    /// Is currently locked out
    is_locked: bool,
}

#[tauri::command]
fn get_lockout_info() -> LockoutInfo {
    let mut lockout = vault::LockoutState::load();
    let lockout_remaining = lockout.check_lockout();

    LockoutInfo {
        consecutive_failures: lockout.consecutive_failures,
        daily_failures: lockout.daily_failures,
        last_failure_time: lockout.last_failure_time,
        lockout_remaining,
        is_locked: lockout_remaining.is_some(),
    }
}

/// Change login password:
/// 1. Verify old passphrase (using whichever KDF iteration count is current)
/// 2. Re-encrypt DEK with new passphrase at the current default iteration count
/// 3. Update verifier
#[tauri::command]
fn change_master_password(
    state: State<AppState>,
    old_passphrase: String,
    new_passphrase: String,
) -> Result<(), String> {
    // 两份主密码都擦：旧密码在轮换后就是废的，但它在本次调用里
    // 同样是不该留在内存里的东西。
    let old_passphrase = Zeroizing::new(old_passphrase);
    let new_passphrase = Zeroizing::new(new_passphrase);
    if new_passphrase.len() < 6 {
        return Err("新密码至少 6 个字符".into());
    }

    let salt = vault::read_salt().ok_or_else(|| "Vault 未初始化".to_string())?;
    let verifier = vault::read_verifier().ok_or_else(|| "Vault 未初始化".to_string())?;
    let encrypted_dek = vault::read_encrypted_dek().ok_or_else(|| "Vault 未初始化".to_string())?;

    // Verify old passphrase — match unlock_vault's iteration-count logic.
    let old_iterations = match vault::read_kdf_meta() {
        Some(meta) => meta.iterations,
        None => crypto::LEGACY_PBKDF2_ITERATIONS,
    };
    let old_master_key =
        crypto::derive_master_key_with_iterations(&old_passphrase, &salt, old_iterations);
    if !crypto::check_verifier(&old_master_key, &verifier) {
        return Err("原密码错误".into());
    }

    // Decrypt DEK with old master_key
    let dek_bytes = crypto::decrypt_with_key(&old_master_key, &encrypted_dek)?;
    let dek: Zeroizing<[u8; 32]> = Zeroizing::new(
        dek_bytes
            .as_slice()
            .try_into()
            .map_err(|_| "DEK 长度错误".to_string())?,
    );

    // Derive new master_key at the current default iteration count (600k)
    // and re-encrypt DEK. This implicitly migrates an old 200k vault to
    // the new KDF when the user changes their password.
    let new_master_key = crypto::derive_master_key(&new_passphrase, &salt);
    let new_encrypted_dek = crypto::encrypt_with_key(&new_master_key, &dek[..])?;
    let new_verifier = crypto::make_verifier(&new_master_key)?;

    // Persist as ONE atomic record. The previous three-call sequence wrote
    // dek.enc (now under the new key) BEFORE the verifier (still under the
    // old key); a crash in between left the old password passing verification
    // but failing to decrypt, and the new password failing verification —
    // neither worked, and the vault was unrecoverable.
    vault::write_vault_bundle(
        &salt,
        &new_verifier,
        Some(&new_encrypted_dek),
        &vault::default_kdf_meta(),
    )?;

    // P1-9: backups carry their own copy of dek.enc, encrypted under the OLD
    // master key, together with the matching salt/verifier and a full
    // connections.db. Leaving them means the retired passphrase still opens
    // the entire credential store from a copied profile long after the user
    // believes they rotated it. Re-key each backup under the new key; if that
    // is impossible, purge.
    match backup::rekey_backups(&old_master_key, &new_master_key) {
        Ok(n) if n > 0 => log::warn!(
            "[vault] master password changed — {} backup(s) re-keyed under the new password",
            n
        ),
        Ok(_) => {}
        Err(e) => log::warn!(
            "[vault] master password changed, but backups could not be re-keyed \
             ({}). They remain readable with the OLD password — delete {} to be safe.",
            e,
            backup::backup_root_display()
        ),
    }

    // Update in-memory DEK (should already be set, but ensure it's correct)
    {
        let mut slot = state.dek.lock().map_err(|e| e.to_string())?;
        *slot = Some(dek.clone());
    }

    Ok(())
}

// ============ Backup Commands ============

/// Backup info for UI
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct BackupInfoUi {
    version: String,
    timestamp: u64,
    files: Vec<String>,
    timestamp_str: String,
}

/// Get list of available backups
#[tauri::command]
fn list_backups() -> Result<Vec<BackupInfoUi>, String> {
    let backups = backup::list_backups()?;
    Ok(backups
        .into_iter()
        .map(|b| {
            let datetime = chrono::DateTime::from_timestamp(b.timestamp as i64, 0)
                .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_else(|| b.timestamp.to_string());
            BackupInfoUi {
                version: b.version,
                timestamp: b.timestamp,
                files: b.files,
                timestamp_str: datetime,
            }
        })
        .collect())
}

/// Schedule a rollback to a specific version. The restore is applied at the
/// NEXT launch, before the database is opened — swapping `connections.db` while
/// the app holds it open (long-lived SQLite handle + warm page cache) would
/// leave the running process using the pre-rollback DEK against a restored
/// database. See `backup::request_rollback`.
#[tauri::command]
fn rollback_backup(version: String) -> Result<String, String> {
    backup::request_rollback(&version)
}

/// Get current app version
#[tauri::command]
fn get_app_version() -> String {
    backup::APP_VERSION.to_string()
}

// ── What's-new acknowledgment (file-based, NOT webview localStorage) ──
//
// The changelog popup used to key off `myshell.knownVersion` in the webview's
// localStorage. That LevelDB can be permanently wedged by an unclean shutdown
// (a torn write mid-log makes every replay stop at the bad record, so all
// later appends are silently unreadable — seen in the wild, popup on every
// launch). The ack therefore lives in a plain file next to connections.db,
// written through the same atomic-write pattern as the version marker.
fn whatsnew_ack_path() -> std::path::PathBuf {
    let mut path = paths::config_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
    path.push("myshell");
    path.push("whatsnew-ack");
    path
}

/// Version whose changelog the user last acknowledged (None = never shown).
#[tauri::command]
fn get_whatsnew_ack() -> Option<String> {
    std::fs::read_to_string(whatsnew_ack_path())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Persist the acknowledged version; the changelog popup shows once per
/// upgrade (known != current), never again afterwards.
#[tauri::command]
fn ack_whatsnew(version: String) -> Result<(), String> {
    let path = whatsnew_ack_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
    }
    std::fs::write(&path, version.trim()).map_err(|e| format!("write whatsnew ack: {e}"))
}

/// Get previous version available for quick rollback
#[tauri::command]
fn get_previous_version() -> Option<String> {
    backup::get_previous_version()
}

// ============ Update check ============
//
// Lightweight update detection. We do NOT integrate tauri-plugin-updater
// (no signing keys, no CI manifest). Instead the Rust backend does a single
// GET against the Gitee releases API and compares the highest reported tag
// against the running version. On Windows a matched `.exe` asset then takes
// the in-app path: `download_update` (official sources only) followed by
// `install_update` (elevated launch of exactly that file). Every other case
// shows a "go download" button that opens the browser.
//
// Why backend and not frontend fetch: tauri.conf.json CSP pins
// `connect-src 'self' ipc: http://ipc.localhost`, so a fetch() to Gitee from
// the webview would be blocked. Rust's reqwest is unaffected by CSP and also
// sidesteps CORS. reqwest is already a dependency (used by ai.rs).

/// Gitee releases list endpoint for this repo. Returns a JSON array of all
/// releases (newest-first by creation time), each with `tag_name`, `assets[]`,
/// `body`, `created_at`, `html_url`, etc. Public, no auth needed (subject to
/// Gitee's unauthenticated rate limits).
///
/// We intentionally do NOT use `/releases/latest`: Gitee's "latest" marker is
/// unreliable for API-published releases — it kept pointing at v1.11.2 (created
/// 2026-07-17) long after v2.x was published, so the in-app update check never
/// saw anything newer. Fetching the full list and picking the max version
/// client-side (via `is_newer`) is immune to that marker drifting. per_page=100
/// is well above the ~30 releases published to date.
const GITEE_RELEASES_LIST: &str =
    "https://gitee.com/api/v5/repos/argustang/myshell/releases?per_page=100&page=1";

/// Release-notes body is capped before returning to the frontend so a giant
/// changelog can't balloon the webview memory.
const MAX_NOTES_CHARS: usize = 2000;

#[derive(Debug, Clone, Serialize)]
struct UpdateInfo {
    current_version: String,
    latest_version: String,
    has_update: bool,
    /// html_url of the release (fallback for the "download" button).
    release_url: String,
    /// browser_download_url of the first asset, falling back to release_url.
    download_url: String,
    /// Truncated release body (Markdown).
    notes: String,
    /// created_at of the release, raw string from the API.
    published_at: String,
    checked_at: u64,
    /// Set when the check failed (network/parse/no release). Frontend treats
    /// any non-empty `error` as "no info / stay silent".
    error: Option<String>,
    /// `"auto"` (Windows + matched `.exe` asset) = in-app download, then an
    /// elevated launch of the installer; `"browser"` = open the official
    /// release page and install manually.
    update_strategy: String,
}

/// Build an UpdateInfo marked as failed. Never returns Result — the command
/// contract is "always resolve with a struct", so transient network issues
/// can't surface as unhandled promise rejections in the frontend.
fn update_info_error(current_version: &str, message: impl Into<String>) -> UpdateInfo {
    UpdateInfo {
        current_version: current_version.to_string(),
        latest_version: String::new(),
        has_update: false,
        release_url: String::new(),
        download_url: String::new(),
        notes: String::new(),
        published_at: String::new(),
        checked_at: unix_now_secs(),
        error: Some(message.into()),
        update_strategy: String::new(),
    }
}

/// `std::time::SystemTime` seconds since the epoch. Used to stamp the check
/// so the frontend can show "checked N minutes ago".
fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parse a dotted version like "v1.4.5" or "1.4.5" into numeric segments.
/// Non-numeric trailing junk in a segment (e.g. "1.4.5-rc1" -> [1,4,5]) is
/// truncated at the first non-digit. Empty/garbage input yields `vec![0]`.
fn parse_version(raw: &str) -> Vec<u64> {
    let cleaned = raw.trim().trim_start_matches('v').trim_start_matches('V');
    cleaned
        .split('.')
        .map(|seg| {
            let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u64>().unwrap_or(0)
        })
        .collect()
}

/// True if `latest` is strictly newer than `current` by dotted-numeric
/// comparison. Equal or older -> false.
fn is_newer(latest: &str, current: &str) -> bool {
    let l = parse_version(latest);
    let c = parse_version(current);
    let n = l.len().max(c.len());
    for i in 0..n {
        let lv = l.get(i).copied().unwrap_or(0);
        let cv = c.get(i).copied().unwrap_or(0);
        if lv != cv {
            return lv > cv;
        }
    }
    false
}

/// Check Gitee for the latest release and report whether an update is
/// available. Resolves with a populated `UpdateInfo` on every path; failures
/// are encoded in the `error` field rather than rejected.
///
/// Network timeout is 30s (per the update-check spec) — generous enough for a
/// slow first connection, short enough that a dead link doesn't hang the
/// background check indefinitely. The client-level timeout governs the whole
/// request lifecycle (connect + headers + body).
#[tauri::command]
async fn check_for_updates() -> UpdateInfo {
    let current_version = backup::APP_VERSION.to_string();

    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
    {
        Ok(c) => c,
        Err(e) => return update_info_error(&current_version, format!("客户端构建失败: {e}")),
    };

    let resp = match client.get(GITEE_RELEASES_LIST).send().await {
        Ok(r) => r,
        Err(e) => return update_info_error(&current_version, format!("网络请求失败: {e}")),
    };

    if !resp.status().is_success() {
        return update_info_error(
            &current_version,
            format!("接口返回状态 {}", resp.status().as_u16()),
        );
    }

    let json: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => return update_info_error(&current_version, format!("解析响应失败: {e}")),
    };

    // The list endpoint returns an array of releases. Pick the one with the
    // highest semver tag (via `is_newer`) rather than relying on Gitee's
    // creation-order or "latest" marker — both have been observed wrong.
    let releases = match json.as_array() {
        Some(arr) if !arr.is_empty() => arr,
        _ => return update_info_error(&current_version, "未找到任何发布版本".to_string()),
    };
    let latest_json = releases
        .iter()
        .max_by(|a, b| {
            let av = a
                .get("tag_name")
                .and_then(|v| v.as_str())
                .or_else(|| a.get("name").and_then(|v| v.as_str()))
                .unwrap_or("0");
            let bv = b
                .get("tag_name")
                .and_then(|v| v.as_str())
                .or_else(|| b.get("name").and_then(|v| v.as_str()))
                .unwrap_or("0");
            if is_newer(av, bv) {
                std::cmp::Ordering::Greater
            } else if is_newer(bv, av) {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .expect("non-empty array checked above");

    // tag_name is the canonical version source on a Gitee release. Fall back
    // to the deprecated `name` field only if tag is absent.
    let tag = latest_json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            latest_json
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        });
    let Some(latest_version) = tag else {
        return update_info_error(&current_version, "未找到版本信息".to_string());
    };

    let release_url = latest_json
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or("https://gitee.com/argustang/myshell/releases")
        .to_string();

    // Prefer the first asset's download URL; otherwise the release page.
    // Platform-aware asset selection. On Windows we look for a `.exe` asset
    // (the NSIS installer); on Linux a `.deb`; other platforms have no
    // installer yet. Falling back to the release page means the UI's
    // download button always points somewhere useful rather than grabbing
    // `assets[0]` which could be the wrong platform's installer when both
    // are uploaded to the same release.
    let asset_suffix = if cfg!(target_os = "windows") {
        ".exe"
    } else if cfg!(target_os = "linux") {
        ".deb"
    } else {
        // macOS / others: no auto-installable asset; let UI fall back to
        // the release page (browser mode).
        ""
    };
    let matched_asset_url = latest_json
        .get("assets")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter().find_map(|asset| {
                let url = asset.get("browser_download_url").and_then(|v| v.as_str())?;
                if !asset_suffix.is_empty() {
                    if url.to_ascii_lowercase().ends_with(asset_suffix) {
                        Some(url.to_string())
                    } else {
                        None
                    }
                } else {
                    Some(url.to_string())
                }
            })
        });
    let has_windows_installer = cfg!(target_os = "windows") && matched_asset_url.is_some();
    let download_url = matched_asset_url.unwrap_or_else(|| release_url.clone());

    // Windows with a matched .exe installer uses in-app download + launch;
    // other platforms or releases without an .exe fall back to the browser.
    let update_strategy = if has_windows_installer {
        "auto"
    } else {
        "browser"
    }
    .to_string();

    let published_at = latest_json
        .get("created_at")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let notes_raw = latest_json
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let notes = truncate_chars(&notes_raw, MAX_NOTES_CHARS);

    let has_update = is_newer(&latest_version, &current_version);

    UpdateInfo {
        current_version,
        latest_version,
        has_update,
        release_url,
        download_url,
        notes,
        published_at,
        checked_at: unix_now_secs(),
        error: None,
        update_strategy,
    }
}

/// Truncate a string to at most `max_chars` Unicode chars, appending an
/// ellipsis marker if it was cut. Steps along `chars()` so we never split a
/// multibyte UTF-8 sequence (avoids the panic from indexing mid-codepoint).
fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push_str("\n…(已截断)");
    out
}

/// Open an external URL in the user's default browser. The URL must be an
/// absolute http(s) link — anything else (file:, javascript:, relative, etc.)
/// is rejected so this can't be abused as a local-file-open primitive.
///
/// `Shell::open` is deprecated upstream in favour of the separate
/// `tauri-plugin-opener`, but we intentionally stay on `tauri-plugin-shell`
/// (already registered + already granted the `open` capability in
/// tauri.conf.json) to avoid pulling in a second plugin for a single
/// browser-open call. The deprecated method still routes through the OS
/// default handler exactly as before.
#[tauri::command]
#[allow(deprecated)]
fn open_external_url(app: tauri::AppHandle, url: String) -> Result<(), String> {
    let lower = url.trim().to_ascii_lowercase();
    if !(lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("mailto:"))
    {
        return Err("仅支持 http(s) 链接和 mailto:".to_string());
    }
    use tauri_plugin_shell::ShellExt;
    app.shell()
        .open(url, None)
        .map_err(|e| format!("打开链接失败: {e}"))
}

#[derive(Clone, Serialize)]
struct DownloadProgress {
    downloaded: u64,
    total: u64,
}

static DOWNLOADED_UPDATE_PATH: std::sync::Mutex<Option<std::path::PathBuf>> =
    std::sync::Mutex::new(None);

fn is_allowed_update_url(url: &str) -> bool {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("https://gitee.com/argustang/myshell/")
        || lower.starts_with("https://github.com/deartang/myshell/")
}

fn validate_update_install_path(
    requested: &str,
    expected: Option<&std::path::Path>,
) -> Result<std::path::PathBuf, String> {
    let Some(expected_path) = expected else {
        return Err("尚未完成更新安装包下载".to_string());
    };
    let req_path = std::path::Path::new(requested);
    if req_path != expected_path {
        return Err("安装包路径校验失败，拒绝执行非本次下载的文件".to_string());
    }
    if !expected_path.is_file() {
        return Err("安装包文件不存在，请重新下载".to_string());
    }
    Ok(expected_path.to_path_buf())
}

/// Download the installer from `url` into the app config dir, streaming
/// `update_download_progress` events to the originating window. Returns the
/// path on success; the frontend hands it back to `install_update`, which
/// only launches the file THIS process downloaded.
///
/// No signature verification (that needs the full tauri-plugin-updater
/// pipeline): trust is HTTPS + the official-source whitelist + the user's
/// explicit click.
#[tauri::command]
async fn download_update(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    url: String,
) -> Result<String, String> {
    if !is_allowed_update_url(&url) {
        return Err("仅允许从官方 Gitee/GitHub 发布源下载更新".to_string());
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|e| format!("客户端构建失败: {e}"))?;

    let resp = client
        .get(url.trim())
        .send()
        .await
        .map_err(|e| format!("下载请求失败: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("下载失败，服务器返回状态 {}", resp.status().as_u16()));
    }

    let total = resp.content_length().unwrap_or(0);

    // Fixed name under the app config dir, NOT std::env::temp_dir(): some
    // Windows setups report a temp path that doesn't exist or sits on a
    // network share. Re-downloading just overwrites.
    let dest = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("获取应用目录失败: {e}"))?
        .join("myshell-update-setup.exe");

    use tokio::io::AsyncWriteExt;
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("创建目录失败: {e}"))?;
    }
    let mut file = tokio::fs::File::create(&dest)
        .await
        .map_err(|e| format!("创建安装包文件失败: {e}"))?;

    use futures_util::StreamExt;
    let mut stream = resp.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut last_emitted: u64 = 0;
    // ~every 32 KB keeps the bar smooth; 256 KB was visibly jerky.
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("读取数据失败: {e}"))?;
        // The whitelist pins the source, not the response: a rate-limit or
        // login interstitial is also a 200. Never hand anything but a PE
        // image to the elevated launch.
        if downloaded == 0 && !chunk.starts_with(b"MZ") {
            drop(file);
            let _ = tokio::fs::remove_file(&dest).await;
            return Err("下载到的内容不是安装程序，请稍后重试或用浏览器下载".to_string());
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("写入安装包失败: {e}"))?;
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded - last_emitted >= 32 * 1024 || total == 0 {
            let _ = window.emit(
                "update_download_progress",
                DownloadProgress { downloaded, total },
            );
            last_emitted = downloaded;
        }
    }
    file.flush()
        .await
        .map_err(|e| format!("写入安装包失败: {e}"))?;
    drop(file);

    let _ = window.emit(
        "update_download_progress",
        DownloadProgress {
            downloaded,
            total: if total > 0 { total } else { downloaded },
        },
    );

    if let Ok(mut slot) = DOWNLOADED_UPDATE_PATH.lock() {
        *slot = Some(dest.clone());
    }

    dest.to_str()
        .map(|s| s.to_string())
        .ok_or_else(|| "安装包路径含非法字符".to_string())
}

/// Launch the downloaded installer (elevated) and exit so it can replace the
/// running files. The NSIS installer is perMachine with a `requireAdministrator`
/// manifest, so it MUST go through ShellExecuteW + "runas": a plain
/// `Command::spawn()` inherits our token and fails with os error 740.
#[tauri::command]
fn install_update(app: tauri::AppHandle, path: String) -> Result<(), String> {
    let expected = DOWNLOADED_UPDATE_PATH
        .lock()
        .map_err(|_| "更新状态锁异常".to_string())?
        .clone();
    let verified = validate_update_install_path(&path, expected.as_deref())?;

    #[cfg(target_os = "windows")]
    {
        use std::ptr::null_mut;
        use winapi::um::shellapi::ShellExecuteW;
        use winapi::um::winuser::SW_SHOWNORMAL;

        let path_wide: Vec<u16> = verified
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // "runas" asks Windows to elevate the child even from a non-admin parent.
        let verb: Vec<u16> = "runas\0".encode_utf16().collect();
        let empty: Vec<u16> = vec![0];

        // SAFETY: every pointer references a valid NUL-terminated wide string;
        // the unused optional parameters are null.
        let ret = unsafe {
            ShellExecuteW(
                null_mut(),
                verb.as_ptr(),
                path_wide.as_ptr(),
                empty.as_ptr(),
                empty.as_ptr(),
                SW_SHOWNORMAL,
            )
        };
        // > 32 is success; <= 32 is an SE_ERR_* code (5 = UAC prompt dismissed).
        if ret as usize <= 32 {
            return Err(format!(
                "启动安装程序失败 (ShellExecuteW code: {})",
                ret as usize
            ));
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (app, verified);
        return Err("当前系统暂不支持应用内自动安装，请前往下载页手动安装".to_string());
    }

    // Exit so the installer can overwrite our binaries. `exit(0)` runs the
    // RunEvent::Exit cleanups first.
    #[cfg(target_os = "windows")]
    app.exit(0);
    Ok(())
}

/// Returns the canonical log directory path, mirroring `setup_file_logging`.
/// Kept as a free function so both `setup_file_logging` (release startup) and
/// `get_feedback_log` (user-triggered) agree on the location without sharing
/// mutable state.
fn log_dir_path() -> std::path::PathBuf {
    paths::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("myshell")
        .join("logs")
}

/// Payload for `get_feedback_log` — what the feedback dialog needs to show
/// the user their log content and to reveal the folder in the file explorer.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FeedbackLogInfo {
    /// Absolute path to the logs dir, for the "open folder" button.
    log_dir: String,
    /// Today's (+ optionally yesterday's) log content, already scrubbed by
    /// `redact::scrub_log_text` so point-of-origin misses / third-party
    /// crate output can't leak hosts or IPs into a feedback email.
    content: String,
    /// True if the content was truncated from its full size.
    truncated: bool,
}

/// Read the current (and previous day's) log file for the feedback dialog.
///
/// Security: the content is scrubbed a second time via `redact::scrub_log_text`
/// — even if a code path forgot to mask a host at its log site, or a log file
/// predates the redaction work, no IP / user@host survives into the feedback
/// payload. Capped at 200 KiB (tail) so a runaway log can't OOM the email or
/// the webview.
#[tauri::command]
fn get_feedback_log() -> Result<FeedbackLogInfo, String> {
    const MAX_BYTES: usize = 200 * 1024;

    let log_dir = log_dir_path();
    let log_dir_str = log_dir.to_string_lossy().to_string();

    if !log_dir.exists() {
        // Debug builds don't set up file logging (setup_file_logging is
        // #[cfg(not(debug_assertions))]). Return empty rather than erroring —
        // the feedback dialog shows a "logs unavailable in dev build" note.
        return Ok(FeedbackLogInfo {
            log_dir: log_dir_str,
            content: String::new(),
            truncated: false,
        });
    }

    // Day index since epoch, same formula as setup_file_logging.
    let day = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / 86400)
        .unwrap_or(0);

    // Read today + yesterday so a late-night report written just past
    // midnight still has context. Yesterday first so chronology reads top-down.
    let mut combined = String::new();
    for offset in [1u64, 0] {
        let path = log_dir.join(format!("myshell-{}.log", day.saturating_sub(offset)));
        if let Ok(text) = std::fs::read_to_string(&path) {
            if !combined.is_empty() {
                combined.push_str("\n\n");
            }
            combined.push_str(&format!("===== {} =====\n", path.display()));
            combined.push_str(&text);
        }
    }

    // Tail-truncate if oversized (keep the most recent entries — those are
    // what's relevant to a just-encountered bug).
    let truncated = combined.len() > MAX_BYTES;
    if truncated {
        // Walk forward from the byte cut point to the next UTF-8 boundary so
        // we never split a multibyte codepoint (logs may contain Chinese).
        let mut start = combined.len() - MAX_BYTES;
        while !combined.is_char_boundary(start) {
            start += 1;
        }
        combined = format!(
            "[…earlier log truncated, showing last {} KiB…]\n",
            MAX_BYTES / 1024
        ) + &combined[start..];
    }

    // Defence-in-depth scrub: mask any IP / user@host that slipped through.
    let content = redact::scrub_log_text(&combined);

    Ok(FeedbackLogInfo {
        log_dir: log_dir_str,
        content,
        truncated,
    })
}

/// Windows: find an existing Explorer window showing `target` and bring it to
/// the foreground. Returns true if a matching window was found and focused,
/// false if no window exists (caller should spawn a new explorer).
///
/// Explorer exposes the current folder path via the address bar, but reading
/// it reliably requires UI Automation (complex). Instead we compare window
/// titles — Explorer sets the title to the folder name (e.g. "feedback"), so
/// we match on the last path segment. This is good enough for the feedback /
/// log folder use case where we only ever open these two specific dirs.
#[cfg(target_os = "windows")]
fn try_focus_existing_explorer(target: &std::path::Path) -> bool {
    use winapi::um::winuser::{
        EnumWindows, GetWindowTextLengthW, GetWindowTextW, IsWindowVisible, SetForegroundWindow,
        ShowWindow, SW_RESTORE, SW_SHOWNORMAL,
    };

    let folder_name = target.file_name().and_then(|n| n.to_str()).unwrap_or("");

    if folder_name.is_empty() {
        return false;
    }

    // Enumerate all top-level windows and look for an Explorer window whose
    // title matches our folder name. Explorer titles are just the folder name
    // (e.g. "feedback"), so this is a reliable match.
    struct EnumCtx {
        folder: String,
        found: u32, // HWND as u32
    }

    let mut ctx = EnumCtx {
        folder: folder_name.to_lowercase(),
        found: 0,
    };

    extern "system" fn enum_proc(
        hwnd: winapi::shared::windef::HWND,
        lparam: winapi::shared::minwindef::LPARAM,
    ) -> winapi::shared::minwindef::BOOL {
        unsafe {
            // Only consider visible windows.
            if IsWindowVisible(hwnd) == 0 {
                return 1; // continue
            }

            let len = GetWindowTextLengthW(hwnd);
            if len == 0 {
                return 1;
            }

            let mut buf = vec![0u16; (len as usize) + 1];
            GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
            let title = String::from_utf16_lossy(&buf[..len as usize]);

            // Explorer titles are just the folder name (e.g. "feedback").
            // Also match "feedback" inside longer paths in the title.
            let ctx = &mut *(lparam as *mut EnumCtx);
            if title.to_lowercase() == ctx.folder {
                ctx.found = hwnd as u32;
                return 0; // stop enumerating
            }
            1 // continue
        }
    }

    unsafe {
        // SAFETY: `enum_proc`'s contract is that the `lparam` it receives is
        // the pointer we pass here, and it casts it straight back to
        // `*mut EnumCtx`. We pass `&mut ctx`, which is alive on this stack and
        // outlives the call: `EnumWindows` enumerates synchronously and returns
        // before `ctx` is read again below. The `ctx`/`found` pair is mutated
        // only from inside the callback, and the callback is not invoked
        // concurrently with this thread, so there is no aliasing.
        EnumWindows(
            Some(enum_proc),
            &mut ctx as *mut _ as winapi::shared::minwindef::LPARAM,
        );
    }

    if ctx.found == 0 {
        return false;
    }

    let hwnd = ctx.found as winapi::shared::windef::HWND;
    unsafe {
        ShowWindow(hwnd, SW_RESTORE);
        ShowWindow(hwnd, SW_SHOWNORMAL);
        SetForegroundWindow(hwnd);
    }
    true
}

/// Reveal a path in the OS file explorer. Whitelisted to the MyShell log dir
/// ONLY — arbitrary path opening would be a footgun (could be tricked into
/// running a malicious explorer registered for a path type). The feedback
/// dialog uses this for its "open feedback / log folder" button.
#[tauri::command]
#[allow(deprecated)]
fn reveal_path(app: tauri::AppHandle, path: String) -> Result<(), String> {
    // Canonicalize both sides so the allowlist isn't defeated by `..`, symlinks,
    // or differing separators. A non-existent path canonicalizes to itself on
    // Windows, which still fails the contains() check for a bogus path.
    let target = std::fs::canonicalize(&path).unwrap_or_else(|_| std::path::PathBuf::from(&path));
    // Allow the entire myshell config dir (logs/, feedback/, etc.) — not just
    // the logs subdir. The feedback dialog needs to open the feedback folder
    // which is a sibling of logs/ under the same parent.
    let allowed_root = log_dir_path()
        .parent() // …/myshell/
        .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
        .unwrap_or_else(|| log_dir_path());

    if !target.starts_with(&allowed_root) {
        return Err("仅允许打开 MyShell 配置目录".to_string());
    }

    #[cfg(target_os = "windows")]
    {
        // Check if an explorer window is already open at this path; if so,
        // bring it to the foreground instead of spawning a duplicate.
        if !try_focus_existing_explorer(&target) {
            use tauri_plugin_shell::ShellExt;
            app.shell()
                .command("explorer.exe")
                .args([target.to_string_lossy().to_string()])
                .spawn()
                .map_err(|e| format!("打开文件夹失败: {e}"))?;
        }
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        use tauri_plugin_shell::ShellExt;
        app.shell()
            .command("open")
            .args([target.to_string_lossy().to_string()])
            .spawn()
            .map_err(|e| format!("打开文件夹失败: {e}"))?;
        return Ok(());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use tauri_plugin_shell::ShellExt;
        app.shell()
            .command("xdg-open")
            .args([target.to_string_lossy().to_string()])
            .spawn()
            .map_err(|e| format!("打开文件夹失败: {e}"))?;
        Ok(())
    }
}

/// Save a feedback package (zip) built by the frontend (fflate) into a
/// `feedback/` subfolder of the log dir. Returns the full path so the UI can
/// show it and offer "open folder". This avoids pulling in a Tauri fs plugin
/// — the write is sandboxed to the feedback dir, not an arbitrary path.
///
/// The filename is supplied by the caller but sanitized: only alphanumerics,
/// `-`, `_`, `.` survive; a `.zip` extension is enforced. A collision
/// (unlikely with the timestamp) appends a counter.
#[tauri::command]
fn save_feedback_zip(filename: String, data: Vec<u8>) -> Result<String, String> {
    // Sanitize filename — strip anything that could escape the dir or confuse
    // the filesystem (path separators, control chars, etc.).
    let safe_name: String = filename
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe_name = if safe_name.ends_with(".zip") {
        safe_name
    } else {
        format!("{safe_name}.zip")
    };

    let dir = log_dir_path()
        .parent() // …/myshell/  (logs/ is one level down)
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("feedback");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建反馈目录失败: {e}"))?;

    // Disambiguate collisions with a counter.
    let mut path = dir.join(&safe_name);
    let mut counter = 1;
    while path.exists() {
        let stem = safe_name.trim_end_matches(".zip");
        path = dir.join(format!("{stem}-{counter}.zip"));
        counter += 1;
    }

    std::fs::write(&path, &data).map_err(|e| format!("写入反馈包失败: {e}"))?;
    Ok(path.to_string_lossy().to_string())
}

/// Clear all files in the feedback directory. Called when the feedback dialog
/// closes (after the user has had a chance to email the zip) to prevent
/// accumulation of old feedback zips on disk.
#[tauri::command]
fn clear_feedback_dir() -> Result<(), String> {
    let dir = log_dir_path()
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("feedback");

    if !dir.exists() {
        return Ok(());
    }

    let entries = std::fs::read_dir(&dir).map_err(|e| format!("读取反馈目录失败: {e}"))?;

    for entry in entries.flatten() {
        let path = entry.path();
        // Only remove files (the zip packages), leave subdirs untouched.
        if path.is_file() {
            if let Err(e) = std::fs::remove_file(&path) {
                log::warn!("[feedback] failed to remove {}: {e}", path.display());
            }
        }
    }

    Ok(())
}

//
// WebView2 (Windows) / WebKitGTK (Linux) render via the GPU. On some GPU +
// driver combinations the WebGL/canvas compositing misbehaves — the root cause
// behind the "terminal cursor invisible / selection highlight invisible"
// reports. We let the user disable GPU acceleration as an escape hatch.
//
// On Windows this is achieved by seeding the WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS
// environment variable with --disable-gpu BEFORE WebView2 initializes (i.e.
// before the first window is created). Because the env var must be set that
// early, the flag is persisted to a plain file the Rust side reads at the very
// top of run(), so it takes effect on the NEXT app launch — not the current
// one. The frontend surfaces this "restart to apply" caveat in the UI.
//
// The flag lives at <config_dir>/myshell/gpu-disabled (presence = disabled),
// deliberately OUTSIDE the versioned backup set so an emergency GPU-off isn't
// rolled back by a version restore.

/// Path of the GPU-off marker file. Presence of the file (regardless of
/// contents) means "disable GPU on next launch".
fn gpu_disabled_flag_path() -> Option<std::path::PathBuf> {
    let mut path = paths::config_dir()?;
    path.push("myshell");
    path.push("gpu-disabled");
    Some(path)
}

/// Read the persisted GPU-off flag. `true` when the marker file exists (GPU
/// should be disabled). Defaults to `false` (GPU on — the historical default)
/// on any IO error, since disabling GPU has a perf cost and shouldn't happen
/// accidentally.
#[tauri::command]
fn get_gpu_acceleration_disabled() -> bool {
    gpu_disabled_flag_path()
        .map(|p| p.exists())
        .unwrap_or(false)
}

/// Set the persisted GPU-off flag. `disabled = true` creates the marker file
/// (GPU off on next launch); `false` removes it. Idempotent. The change takes
/// effect only on the next app restart.
#[tauri::command]
fn set_gpu_acceleration_disabled(disabled: bool) -> Result<(), String> {
    let path = gpu_disabled_flag_path().ok_or_else(|| "无法定位配置目录".to_string())?;
    // Ensure the parent dir exists (it normally does, but be defensive — a
    // first-ever launch with no DB yet has never created it).
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
    }
    if disabled {
        // Write a tiny, human-readable note so a user poking around the config
        // dir understands what this mystery file is.
        std::fs::write(&path, "1\n").map_err(|e| format!("写入标志文件失败: {e}"))?;
    } else {
        // RemoveFile is fine if the file is absent (no-op-ish); only treat a
        // non-NotFound error as real.
        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(format!("删除标志文件失败: {e}"));
            }
        }
    }
    Ok(())
}

// ============ Attachment directory + screenshot save ============
//
// User-configurable directory where terminal screenshots (and other AI/MCP
// attachments) are saved. Stored as a plain-text file containing the absolute
// path the user picked via the directory picker. Defaults to None (not
// configured) — the GUI prompts the user to set it the first time they try to
// take a screenshot.

/// Path of the marker file that stores the user's chosen attachment directory.
/// The FILE's location is fixed (always <config_dir>/myshell/attachment-dir);
/// the FILE's *contents* are the user-chosen directory path.
// ============ App settings (file-based JSON) ============
//
// Lightweight user preferences that must NOT live in the vault-locked DB
// (they're read pre-unlock) — same file-backed pattern as the attachment dir
// and GPU flag.

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
struct AppSettings {
    /// When true the backend silently drops add_command_history calls —
    /// a real privacy switch, not just a frontend cosmetic.
    disable_command_history: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        AppSettings {
            disable_command_history: false,
        }
    }
}

fn app_settings_path() -> Option<std::path::PathBuf> {
    let mut path = paths::config_dir()?;
    path.push("myshell");
    path.push("settings.json");
    Some(path)
}

fn load_app_settings() -> AppSettings {
    app_settings_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

#[tauri::command]
fn get_app_settings() -> AppSettings {
    load_app_settings()
}

#[tauri::command]
fn set_app_settings(settings: AppSettings) -> Result<(), String> {
    let path = app_settings_path().ok_or_else(|| "无法定位配置目录".to_string())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
    }
    let json =
        serde_json::to_string_pretty(&settings).map_err(|e| format!("序列化设置失败: {e}"))?;
    std::fs::write(&path, json).map_err(|e| format!("写入设置失败: {e}"))?;
    Ok(())
}

fn attachment_dir_setting_path() -> Option<std::path::PathBuf> {
    let mut path = paths::config_dir()?;
    path.push("myshell");
    path.push("attachment-dir");
    Some(path)
}

/// Read the user's configured attachment directory. `None` if not yet set.
#[tauri::command]
fn get_attachment_dir() -> Option<String> {
    let path = attachment_dir_setting_path()?;
    let raw = std::fs::read_to_string(&path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Persist the user's chosen attachment directory. Validates that the path
/// exists (or creates it) before saving.
#[tauri::command]
fn set_attachment_dir(dir: String) -> Result<String, String> {
    // Validate / create the target directory first — never remember a path
    // that doesn't work.
    let p = std::path::Path::new(&dir);
    std::fs::create_dir_all(p).map_err(|e| format!("创建目录失败: {e}"))?;
    let canonical = p
        .canonicalize()
        .map_err(|e| format!("无法解析目录路径: {e}"))?
        .to_string_lossy()
        .to_string();
    // Persist the canonical path.
    let setting_path =
        attachment_dir_setting_path().ok_or_else(|| "无法定位配置目录".to_string())?;
    if let Some(parent) = setting_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
    }
    std::fs::write(&setting_path, &canonical).map_err(|e| format!("写入配置失败: {e}"))?;
    Ok(canonical)
}

/// Save a PNG screenshot to the attachment directory.
///
/// `data_url` is a `data:image/png;base64,...` URL (what canvas.toDataURL
/// produces). `connection_name` is used to build a human-friendly filename.
/// `label` is an optional caller-supplied tag that leads the filename — the
/// MCP screenshot tool uses it so a jump-host capture can name the TARGET
/// machine instead of the connection identity (a capture of 135.32.64.201
/// taken through a connection named ias@135.32.64.34 used to be filed as
/// `截图_ias@135.32.64.34_...png`, which is simply wrong to read later).
///
/// Filename: `截图_<label|conn>_<conn>_<YYYYMMDD-HHmmss.fff>.png` — the
/// connection identity is KEPT even when a label is given, so the source of
/// the capture stays answerable from the filename alone.
///
/// Returns the absolute path of the saved file.
#[tauri::command]
fn save_screenshot(
    data_url: String,
    connection_name: String,
    label: Option<String>,
) -> Result<String, String> {
    use base64::Engine as _;

    // Strip the `data:image/png;base64,` prefix.
    let b64_payload = data_url
        .strip_prefix("data:image/png;base64,")
        .ok_or_else(|| "期望 data:image/png;base64,... 格式".to_string())?;
    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode(b64_payload)
        .map_err(|e| format!("base64 解码失败: {e}"))?;

    // Resolve the attachment dir.
    let dir_str = get_attachment_dir().ok_or_else(|| {
        "未配置附件目录。请在「设置 → MCP 支持」中配置附件目录后重试。".to_string()
    })?;
    let dir = std::path::Path::new(&dir_str);
    std::fs::create_dir_all(dir).map_err(|e| format!("附件目录不存在且无法创建: {e}"))?;

    // Build filename: 截图_[<label>_]<conn>_<YYYYMMDD-HHmmss>.png
    // Sanitize both segments — Windows forbids \ / : * ? " < > |
    let safe_name = |s: &str| -> String {
        s.chars()
            .map(|c| match c {
                '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                _ => c,
            })
            .collect()
    };
    let safe_conn = safe_name(&connection_name);
    // An empty / whitespace-only label is treated as absent: a filename like
    // `截图___conn_...png` (double underscore from an empty segment) is noise.
    let label = label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(safe_name);
    let stem = match &label {
        Some(l) => format!("{}_{}", l, safe_conn),
        None => safe_conn,
    };
    // %Y%m%d-%H%M%S%.3f = YYYYMMDD-HHMMSS.fff (3 millisecond digits). The
    // fractional part prevents filename collisions when the user rapid-fires
    // the 📷 button — multiple screenshots within the same second would
    // otherwise overwrite each other.
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S%.3f");
    let filename = format!("截图_{}_{}.png", stem, ts);
    let filepath = dir.join(filename);

    std::fs::write(&filepath, &png_bytes).map_err(|e| format!("写入截图文件失败: {e}"))?;

    Ok(filepath.to_string_lossy().to_string())
}

// ============ MCP command confirmation rules ============
//
// User-configurable whitelist + blacklist (regex) that control which `ssh_exec`
// commands skip the human-confirmation dialog. Stored as JSON in the config
// dir so both the GUI (these commands) and the MCP server (separate process,
// reads the same file) stay in sync.

fn command_rules_path() -> Option<std::path::PathBuf> {
    let mut path = paths::config_dir()?;
    path.push("myshell");
    path.push("mcp-command-rules.json");
    Some(path)
}

/// Load the configured rules, distinguishing "file not written yet" (a
/// legitimate first launch → built-in defaults) from a real read or parse
/// failure. Failures are propagated so every caller fails CLOSED; silently
/// reverting to the defaults would drop all user-added blacklist entries AND
/// flip `confirm_unknown` back to false, i.e. a safety downgrade with no signal.
fn load_command_rules() -> Result<myshell_core::command_rules::CommandRules, String> {
    let path = command_rules_path().ok_or_else(|| "无法定位配置目录".to_string())?;
    match std::fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw).map_err(|e| format!("解析命令规则失败: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(myshell_core::command_rules::CommandRules::default())
        }
        Err(e) => Err(format!("读取命令规则失败: {e}")),
    }
}

/// Read the configured command rules. Returns the built-in defaults only when
/// the file has never been written; a corrupt file surfaces as an error.
#[tauri::command]
fn get_command_rules() -> Result<myshell_core::command_rules::CommandRules, String> {
    load_command_rules()
}

/// Persist the command rules to the JSON config file.
#[tauri::command]
fn set_command_rules(rules: myshell_core::command_rules::CommandRules) -> Result<(), String> {
    let path = command_rules_path().ok_or_else(|| "无法定位配置目录".to_string())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
    }
    let json =
        serde_json::to_string_pretty(&rules).map_err(|e| format!("序列化命令规则失败: {e}"))?;
    // tmp + rename: a crash mid-write must not leave truncated JSON behind,
    // which would make every later load fail and (before this fix) silently
    // downgrade to the built-in defaults.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|e| format!("写入命令规则失败: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("保存命令规则失败: {e}"))?;
    Ok(())
}

/// Evaluate whether an MCP command needs human confirmation, using the SAME
/// rules file and the SAME decision function as the headless MCP server
/// (`command_rules::command_needs_confirmation`). The GUI's confirm dialog must
/// not re-implement the policy — a drifted client-side copy was the historical
/// source of the whitelist bypass. A rules file that cannot be read is an
/// error, so the caller fails closed and shows the dialog.
#[tauri::command]
fn check_command_confirmation(command: String) -> Result<bool, String> {
    let rules = load_command_rules()?;
    Ok(myshell_core::command_rules::command_needs_confirmation(
        &command, &rules,
    ))
}

/// Human-readable reasons why `command` was flagged (one per matched danger
/// rule; empty ⇒ not flagged). **Display-only** — the confirm/deny verdict
/// still comes from `check_command_confirmation`; this just lets the dialog
/// explain WHICH rule matched and WHAT it can destroy.
#[tauri::command]
fn check_command_danger_reasons(command: String) -> Result<Vec<String>, String> {
    let rules = load_command_rules()?;
    Ok(myshell_core::command_rules::command_danger_reasons(
        &command, &rules,
    ))
}

// ============ MCP file-op confirmation (GUI-rendered) ============
//
// `exec_in_tab` commands confirm inside the GUI already. The destructive
// FILE tools (sftp_upload / sftp_remove / sftp_rename / upload_project /
// download_project / zmodem_upload) used to raise a native MB_SYSTEMMODAL box
// from the MCP process, which is invisible to a user working inside MyShell —
// and a missed prompt on an irreversible operation is a missed confirmation.
// These now ask the GUI to render the same dialog and report back here.
type PendingConfirmMap = std::sync::Mutex<HashMap<String, oneshot::Sender<String>>>;

/// How long a file-op confirmation may stay open before we answer "deny".
/// Long enough for a human to read a one-line summary and click, short
/// enough that an unattended prompt does not wedge the MCP client forever.
const MCP_CONFIRM_TIMEOUT_SECS: u64 = 180;

struct PendingConfirm {
    map: PendingConfirmMap,
    /// Latched while a dialog is on screen so a second request is rejected
    /// instead of replacing the first (which would orphan its resolver).
    busy: std::sync::atomic::AtomicBool,
}

/// Drop a pending confirmation entry and clear the busy latch.
///
/// Takes `&State<PendingConfirm>` rather than `&AppHandle`: `state()` returns
/// a guard borrowing the handle, so storing it across branches does not
/// compile. One helper keeps every exit path (emit failed, socket clone
/// failed, decision received, timeout) doing the same two steps.
fn clear_pending_confirm(app: &tauri::AppHandle, request_id: &str) {
    let state = app.state::<PendingConfirm>();
    state.busy.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut pending = state.map.lock().unwrap_or_else(|e| e.into_inner());
    pending.remove(request_id);
}

/// Called by the frontend to deliver the user's decision for an `mcp_confirm`
/// request. `decision` is `allow` / `deny` / `session`.
#[tauri::command]
fn mcp_confirm_result(app: tauri::AppHandle, request_id: String, decision: String) {
    let tx = app
        .state::<PendingConfirm>()
        .map
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&request_id);
    if let Some(tx) = tx {
        app.state::<PendingConfirm>()
            .busy
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let _ = tx.send(decision);
    }
}

/// Called by the frontend to deliver the result of an `exec_in_tab` request
/// back to the waiting IPC listener thread. The listener registered a oneshot
/// sender under `request_id`; we look it up, send the result, and clean up.
///
/// `result` is a JSON object: `{ok: bool, stdout?: string, exit_code?: int, error?: string}`.
#[tauri::command]
fn mcp_exec_result(request_id: String, result: serde_json::Value) -> Result<(), String> {
    let mut pending = PENDING_EXEC.lock().map_err(|e| e.to_string())?;
    if let Some(tx) = pending.remove(&request_id) {
        // Send the result to the waiting IPC thread. Ignore send errors — the
        // thread may have already timed out and dropped the receiver.
        let _ = tx.send(result);
        Ok(())
    } else {
        // No pending request for this ID — likely a duplicate call or the
        // request already timed out. Not an error (idempotent).
        Ok(())
    }
}

/// Bring the main window to the foreground for a HUMAN CONFIRMATION only.
///
/// The MCP bridge deliberately never focuses the window for ordinary execs:
/// an AI running commands must not yank the user away from whatever they are
/// doing. A confirmation dialog is the one exception — a dialog nobody sees
/// blocks the AI until its denial timeout. No tab switching happens here; the
/// caller decides which tab needs attention.
#[tauri::command]
fn focus_main_window(app: tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// Reveal the mouse pointer with a 1px nudge-and-return (imperceptible).
/// Workaround for WebView2 Runtime 152+ honoring Windows' "hide pointer
/// while typing" (MicrosoftEdge/WebView2Feedback#5687): the ZMODEM pickers
/// open right after the user TYPES `sz <file>`, so the pointer is still in
/// the hidden-while-typing state and stays invisible over the native
/// folder/file dialog even though hover highlighting keeps working. A
/// synthetic relative mouse move clears that hidden state. No-op on
/// non-Windows.
#[tauri::command]
fn nudge_mouse_cursor() {
    #[cfg(target_os = "windows")]
    unsafe {
        // Minimal layout-compatible INPUT/MOUSEINPUT declarations so we
        // don't pull the `windows` crate in as a direct dependency just for
        // one call. MOUSEINPUT is the largest union member, so this struct
        // is size/layout-identical to Win32 INPUT for mouse events.
        #[repr(C)]
        struct MouseInput {
            dx: i32,
            dy: i32,
            mouse_data: u32,
            dw_flags: u32,
            time: u32,
            dw_extra_info: usize,
        }
        #[repr(C)]
        struct Input {
            r#type: u32,
            u: MouseInput,
        }
        extern "system" {
            fn SendInput(c_inputs: u32, p_inputs: *const Input, cb_size: i32) -> u32;
        }
        const INPUT_MOUSE: u32 = 0;
        const MOUSEEVENTF_MOVE: u32 = 0x0001;
        let mk = |dx: i32, dy: i32| Input {
            r#type: INPUT_MOUSE,
            u: MouseInput {
                dx,
                dy,
                mouse_data: 0,
                dw_flags: MOUSEEVENTF_MOVE,
                time: 0,
                dw_extra_info: 0,
            },
        };
        // +1 then -1: the two relative moves cancel out, but each generates
        // a mouse-move event that clears the hidden-while-typing state.
        let inputs = [mk(1, 0), mk(-1, 0)];
        SendInput(2, inputs.as_ptr(), std::mem::size_of::<Input>() as i32);
    }
}

/// Open a file or folder in the OS file manager. On Windows, selects the file
/// in Explorer (like "Show in Folder"); on macOS, reveals in Finder; on Linux,
/// opens the containing directory in xdg-open.
#[tauri::command]
fn show_in_folder(path: String) -> Result<(), String> {
    let p = std::path::Path::new(&path);
    if !p.exists() {
        return Err(format!("路径不存在: {}", path));
    }

    #[cfg(target_os = "windows")]
    {
        // `explorer.exe /select,<path>` selects the file in Explorer. For a
        // directory, just open the directory.
        use std::process::Command;
        let arg = if p.is_dir() {
            path.clone()
        } else {
            // /select, expects backslashes — canonicalize already gave us native
            // separators on Windows.
            format!("/select,{}", path)
        };
        Command::new("explorer.exe")
            .arg(&arg)
            .spawn()
            .map_err(|e| format!("无法打开文件管理器: {e}"))?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        if p.is_dir() {
            Command::new("open").arg(&path).spawn()
        } else {
            Command::new("open").args(["-R", &path]).spawn()
        }
        .map_err(|e| format!("无法打开 Finder: {e}"))?;
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::process::Command;
        // xdg-open only opens directories, not "reveal file", so open the parent.
        let target = if p.is_dir() {
            path.clone()
        } else {
            p.parent()
                .map(|x| x.to_string_lossy().to_string())
                .unwrap_or_else(|| path.clone())
        };
        Command::new("xdg-open")
            .arg(&target)
            .spawn()
            .map_err(|e| format!("无法打开文件管理器: {e}"))?;
        Ok(())
    }
}

// ============ Frontend log forwarding ============
//
// The webview's JS runtime (console) isn't persisted on the user's machine —
// they'd have to open devtools, which they won't. To diagnose frontend-side
// anomalies (the "cursor invisible" class of report, a render crash, an
// unhandled promise rejection), the frontend forwards its errors here so they
// land in the SAME daily log file as the Rust backend output. The two then
// share a timeline, so a frontend render error can be correlated with the
// backend SSH/PTY event that preceded it.
//
// Every line is tagged `[frontend]` so a reader can tell at a glance which
// side of the IPC boundary produced it.

/// Severity the frontend may forward. Anything outside this set is coerced to
/// `info` so a typo can't be used to suppress an error via an invalid level.
fn frontend_log_level(raw: &str) -> log::Level {
    match raw.to_ascii_lowercase().as_str() {
        "error" => log::Level::Error,
        "warn" => log::Level::Warn,
        "info" => log::Level::Info,
        "debug" => log::Level::Debug,
        _ => log::Level::Info,
    }
}

/// Write terminal export/recording content to a user-chosen path.
#[tauri::command]
fn write_export_file(path: String, content: String) -> Result<(), String> {
    if content.len() > 64 * 1024 * 1024 {
        return Err("导出内容过大（上限 64 MB）".to_string());
    }
    let p = std::path::Path::new(&path);
    if path.trim().is_empty() || p.file_name().is_none() {
        return Err("导出路径无效".to_string());
    }
    std::fs::write(p, content).map_err(|e| format!("写入导出文件失败: {e}"))
}

/// Write a single frontend log line into the shared log file. `message` should
/// already be a single line (the frontend joins multi-line stacks); we replace
/// any residual newlines so one event = one log line, keeping the file greppable.
#[tauri::command]
fn write_frontend_log(level: String, message: String) {
    let one_line = message.replace(['\n', '\r'], " ⏎ ");
    let lvl = frontend_log_level(&level);
    match lvl {
        log::Level::Error => log::error!("[frontend] {}", one_line),
        log::Level::Warn => log::warn!("[frontend] {}", one_line),
        log::Level::Info => log::info!("[frontend] {}", one_line),
        log::Level::Debug => log::debug!("[frontend] {}", one_line),
        // trace isn't reachable from frontend_log_level, but match must be exhaustive.
        log::Level::Trace => log::trace!("[frontend] {}", one_line),
    }
}

/// Read the GPU-off flag at the very top of run() and, when set, seed the
/// WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS env var so WebView2 boots without GPU
/// compositing. Runs before any window is created — that ordering is what makes
/// it actually work (the env var is read once during WebView2 environment
/// creation). Idempotent + silent on non-Windows (the env var is harmless
/// there but also pointless, so we skip it to avoid surprises).
fn apply_gpu_pref_if_disabled() {
    let disabled = gpu_disabled_flag_path()
        .map(|p| p.exists())
        .unwrap_or(false);
    if !disabled {
        return;
    }
    // Only meaningful on Windows (WebView2). WebKitGTK on Linux/macOS doesn't
    // honor this env var, so don't set it there.
    #[cfg(windows)]
    {
        // Append rather than overwrite: respect any user/system value already in
        // the environment (e.g. a proxy flag set externally) and just tack
        // --disable-gpu on if it isn't already present.
        const FLAG: &str = "--disable-gpu";
        let existing = std::env::var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").unwrap_or_default();
        let merged = if existing.split_whitespace().any(|f| f == FLAG) {
            existing
        } else if existing.trim().is_empty() {
            FLAG.to_string()
        } else {
            format!("{existing} {FLAG}")
        };
        // SAFETY: setenv of a thread-local-ish env var before any WebView2
        // thread spawns. We're still single-threaded at the top of run().
        std::env::set_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", merged);
        log::info!("[startup] GPU acceleration disabled via gpu-disabled flag (applies to WebView2 on next window creation)");
    }
}

/// Read a PEM-formatted text file at an absolute path. Used by the private-
/// key picker in ConnectionDialog: the user picks a path via the dialog
/// plugin, and this reads the content so we can stash it (encrypted) in
/// the vault rather than keeping a reference to a plaintext file on disk.
///
/// Security: historically this command accepted any path and returned any
/// file's contents to the frontend, which combined with `csp: null` made it
/// a complete arbitrary-file-read primitive (e.g. `~/.ssh/id_rsa`,
/// `%APPDATA%\myshell\dek.enc`) — and it did so **while the vault was
/// locked**, unlike `read_file_base64`. We now constrain it:
///   0. Vault must be unlocked (`require_dek`) — the key picker only exists
///      inside the connection dialog, which needs an unlocked vault anyway.
///   1. Size cap of 1 MiB — PEM keys are <100 KB, anything bigger is suspect.
///   2. Content must be key/cert material (PEM, OpenSSH cert/key, or PPK).
///   3. NUL bytes in the path are rejected (block PATH-truncation tricks).
///   4. Error messages are uniform — we never echo the OS error string or
///      the path back to the frontend, so this can't double as a file
///      existence oracle.
#[tauri::command]
fn read_text_file(state: State<'_, AppState>, path: String) -> Result<String, String> {
    use std::io::Read;
    require_dek(&state)?;
    if path.bytes().any(|b| b == 0) {
        return Err("无效路径".to_string());
    }
    if path.len() > 4096 {
        return Err("路径过长".to_string());
    }
    // Open once and stat the handle (not the path) so the size check and the
    // read observe the same file — a path-based metadata() followed by read()
    // is a TOCTOU window where the file can be swapped/truncated/grown
    // between the two calls.
    let file = std::fs::File::open(&path).map_err(|_| "读取文件失败".to_string())?;
    let meta = file.metadata().map_err(|_| "读取文件失败".to_string())?;
    if !meta.is_file() {
        return Err("读取文件失败".to_string());
    }
    const MAX_PEM_BYTES: u64 = 1024 * 1024;
    if meta.len() > MAX_PEM_BYTES {
        return Err("文件过大".to_string());
    }
    // Take() bounds the read to MAX_PEM_BYTES even if the file grew between
    // the stat above and here (defence-in-depth against the residual race).
    let mut content = Vec::new();
    file.take(MAX_PEM_BYTES)
        .read_to_end(&mut content)
        .map_err(|_| "读取文件失败".to_string())?;
    let text = String::from_utf8(content).map_err(|_| "文件编码无效".to_string())?;
    if !local_text::looks_like_key_material(&text) {
        return Err("文件格式无效".to_string());
    }
    Ok(text)
}

/// Read a user-selected local import / Xresources file as text. Unlike
/// `read_text_file` (key material only), this accepts the connection-export and
/// Xresources extensions, decodes UTF-16 (Xshell `.xsh`), caps at 1 MiB and
/// rejects the app secret dirs / `~/.ssh`.
#[tauri::command]
fn read_import_text_file(state: State<'_, AppState>, path: String) -> Result<String, String> {
    use std::io::Read;
    require_dek(&state)?;
    if path.bytes().any(|b| b == 0) {
        return Err("无效路径".to_string());
    }
    if path.len() > 4096 {
        return Err("路径过长".to_string());
    }
    if !local_text::is_import_path(&path) || is_secret_path(std::path::Path::new(&path)) {
        return Err("读取文件失败".to_string());
    }
    let file = std::fs::File::open(&path).map_err(|_| "读取文件失败".to_string())?;
    let meta = file.metadata().map_err(|_| "读取文件失败".to_string())?;
    if !meta.is_file() {
        return Err("读取文件失败".to_string());
    }
    const MAX_IMPORT_BYTES: u64 = 1024 * 1024;
    if meta.len() > MAX_IMPORT_BYTES {
        return Err("文件过大".to_string());
    }
    let mut bytes = Vec::new();
    file.take(MAX_IMPORT_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|_| "读取文件失败".to_string())?;
    local_text::decode_text(&bytes)
}

/// Read an image file from disk and return it as a base64 data URL. Used for
/// the background image (设置 → 外观) and feedback screenshots (反馈对话框).
///
/// Security: this is reachable from the webview, so an unconstrained path is a
/// full arbitrary-file-read primitive — it could exfiltrate
/// `<config>/myshell/gui-ipc-port` (whose contents ARE the MCP IPC auth token),
/// `dek.enc`, `vault.verifier` / `vault.salt`, or an extension-less
/// `~/.ssh/id_rsa`, and it did so even while the vault was locked, bypassing
/// `require_dek` entirely. Now constrained to:
///   1. Vault must be unlocked — same gate the credential reveals use.
///   2. Extension must be a real image type (blocks extension-less secrets).
///   3. Never reads anything under the MyShell config dir or the user's `.ssh`,
///      compared on canonicalized paths so `..` cannot escape the check.
/// The extension check also closes SVG off from the background-image feature:
/// an inlined `<svg>` data URL is a script-execution sink in a webview.
#[tauri::command]
fn read_file_base64(state: State<AppState>, path: String) -> Result<String, String> {
    use base64::Engine as _;
    use std::io::Read;

    // (1) Vault must be unlocked.
    require_dek(&state)?;

    if path.bytes().any(|b| b == 0) {
        return Err("无效路径".to_string());
    }
    if path.len() > 4096 {
        return Err("路径过长".to_string());
    }

    // (2) Image extensions only.
    let ext = std::path::Path::new(&path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "avif"];
    if !IMAGE_EXTS.contains(&ext.as_str()) {
        return Err("仅支持图片文件（png/jpg/gif/webp/bmp/ico/avif）".to_string());
    }

    // (3) Never serve application secrets, whatever the caller names the file.
    //     Uniform error so this cannot double as an existence oracle.
    if let Ok(target) = std::fs::canonicalize(&path) {
        let mut denied: Vec<std::path::PathBuf> = Vec::new();
        if let Some(cfg) = paths::config_dir() {
            denied.push(cfg.join("myshell"));
        }
        if let Some(home) = dirs::home_dir() {
            denied.push(home.join(".ssh"));
        }
        for dir in denied {
            let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
            if target.starts_with(&dir) {
                return Err("读取文件失败".to_string());
            }
        }
    }

    // Open once + stat the handle: avoids the TOCTOU window between a
    // path-based metadata() and a separate read() (file could be swapped or
    // grown in between, defeating the size cap).
    let file = std::fs::File::open(&path).map_err(|_| "读取文件失败".to_string())?;
    let meta = file.metadata().map_err(|_| "读取文件失败".to_string())?;
    if !meta.is_file() {
        return Err("读取文件失败".to_string());
    }
    // Limit to 8 MiB for background images
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    if meta.len() > MAX_BYTES {
        return Err("文件过大（最大 8 MB）".to_string());
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|_| "读取文件失败".to_string())?;

    // Simple extension-based MIME detection — avoids a dependency
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "avif" => "image/avif",
        _ => "application/octet-stream",
    };

    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(format!("data:{mime};base64,{b64}"))
}

// ============ Font Commands ============

/// Thin Tauri adapter for `fonts::list_system_fonts`.
///
/// `myshell_core` states that it is Tauri-free ("no `State`, no
/// `WebviewWindow`, no `AppHandle`; the GUI binary wraps these pure functions
/// with thin `#[tauri::command]` adapters"). The core function used to carry
/// the attribute itself, which forced every non-GUI consumer to link Tauri just
/// to enumerate fonts. The IPC command name is unchanged, so the frontend
/// needs no change.
#[tauri::command]
fn list_system_fonts() -> Vec<String> {
    fonts::list_system_fonts()
}

// ============ Folder Management Commands ============

#[tauri::command]
fn list_folders(state: State<AppState>) -> Result<Vec<String>, String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::list_folders(&db).map_err(|e| e.to_string())
}

#[tauri::command]
fn save_folder(state: State<AppState>, path: String) -> Result<(), String> {
    let trimmed = normalize_folder_path(&path);
    if trimmed == "/" || trimmed.is_empty() {
        return Err("无效的文件夹路径".to_string());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_string());
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::save_folder(&db, &trimmed, &now).map_err(|e| e.to_string())
}

#[tauri::command]
fn delete_folder(state: State<AppState>, path: String) -> Result<String, String> {
    let trimmed = normalize_folder_path(&path);
    let db = state.db.lock().map_err(|e| e.to_string())?;
    // Cascade delete: soft-deletes child connections into the recycle bin
    // (restoreable) and physically drops this folder + all descendants. The
    // frontend has already asked the user to confirm when the folder is
    // non-empty (showing the exact counts), so we don't block here. Overflow
    // connections (beyond the 30-row cap) are hard-purged and their keyring
    // entries cleaned here.
    let outcome = db::delete_folder_recursive(&db, &trimmed).map_err(|e| e.to_string())?;
    for pid in &outcome.purged_conn_ids {
        if let Err(e) = secrets::delete_password(pid) {
            log::warn!(
                "[delete_folder] keyring purge password failed for {}: {}",
                pid,
                e
            );
        }
        if let Err(e) = secrets::delete_proxy_password(pid) {
            log::warn!(
                "[delete_folder] keyring purge proxy password failed for {}: {}",
                pid,
                e
            );
        }
    }
    Ok(format!(
        "已删除 {} 个文件夹，{} 个连接移入回收站",
        outcome.folders_deleted,
        outcome.soft_deleted_conn_ids.len()
    ))
}

/// A connection in the recycle bin: its config + when it was soft-deleted.
/// Used by the RecycleDialog so the user can see name/host and deletion time.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletedConnection {
    #[serde(flatten)]
    pub config: ConnectionConfig,
    pub deleted_at: String,
}

#[tauri::command]
fn get_deleted_connections(state: State<AppState>) -> Result<Vec<DeletedConnection>, String> {
    let key = require_dek(&state)?;
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let rows = db::get_deleted_connections(&db, &key).map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|(config, deleted_at)| DeletedConnection { config, deleted_at })
        .collect())
}

#[tauri::command]
fn restore_connection(state: State<AppState>, id: String) -> Result<(), String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::restore_connection(&db, &id).map_err(|e| e.to_string())?;
    CONNECTION_REVISION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

/// Permanently delete a single recycled connection (from the RecycleDialog's
/// per-row "彻底删除"). Hard-deletes the row + quick_commands and purges its
/// keyring entries.
#[tauri::command]
fn purge_connection(state: State<AppState>, id: String) -> Result<(), String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::hard_delete_connection(&db, &id).map_err(|e| e.to_string())?;
    if let Err(e) = secrets::delete_password(&id) {
        log::warn!(
            "[purge_connection] keyring purge password failed for {}: {}",
            id,
            e
        );
    }
    let _ = secrets::delete_key_passphrase(&id);
    if let Err(e) = secrets::delete_proxy_password(&id) {
        log::warn!(
            "[purge_connection] keyring purge proxy password failed for {}: {}",
            id,
            e
        );
    }
    Ok(())
}

/// Empty the recycle bin (from the RecycleDialog's "清空回收站"). Hard-deletes
/// every soft-deleted row + its quick_commands, then purges their keyring.
#[tauri::command]
fn purge_all_deleted_connections(state: State<AppState>) -> Result<(), String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let ids = db::purge_all_deleted(&db).map_err(|e| e.to_string())?;
    for id in &ids {
        if let Err(e) = secrets::delete_password(id) {
            log::warn!(
                "[purge_all_deleted_connections] keyring purge password failed for {}: {}",
                id,
                e
            );
        }
        if let Err(e) = secrets::delete_proxy_password(id) {
            log::warn!(
                "[purge_all_deleted_connections] keyring purge proxy password failed for {}: {}",
                id,
                e
            );
        }
    }
    Ok(())
}

#[tauri::command]
fn rename_connection(state: State<AppState>, id: String, new_name: String) -> Result<(), String> {
    let trimmed = new_name.trim().to_string();
    if trimmed.is_empty() {
        return Err("名称不能为空".to_string());
    }
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::rename_connection(&db, &id, &trimmed).map_err(|e| e.to_string())
}

#[tauri::command]
fn rename_folder(state: State<AppState>, old_path: String, new_path: String) -> Result<(), String> {
    let old = normalize_folder_path(&old_path);
    let new = normalize_folder_path(&new_path);
    if old == "/" || new == "/" {
        return Err("不能重命名根路径".to_string());
    }
    // Cycle guard: reject if new_path is inside old_path.
    if new == old || new.starts_with(&format!("{}/", old)) {
        return Err("目标路径不能是源路径的子目录".to_string());
    }
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::rename_folder(&db, &old, &new).map_err(|e| e.to_string())
}

#[tauri::command]
fn move_connection(
    state: State<AppState>,
    conn_id: String,
    new_group_path: String,
) -> Result<(), String> {
    // Single-column rewrite of group_path by id equality. Parameterized, so
    // injection-safe; does NOT touch the keyring or re-encrypt host/user/key
    // (unlike save_connection). Moving into "/" is allowed (= unfile).
    let target = normalize_folder_path(&new_group_path);
    log::info!("[move_connection] {} -> group_path {}", conn_id, target);
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::move_connection(&db, &conn_id, &target).map_err(|e| e.to_string())
}

// ============ Command History Commands ============

#[tauri::command]
fn add_command_history(
    state: State<AppState>,
    connection_id: String,
    command: String,
) -> Result<i64, String> {
    let trimmed = command.trim();
    // Drop empty + junk commands. `is_junk_command` covers the user-reported
    // noise (commands made only of 'a'/'d' like "A", "AD"). Ok(0) → "nothing
    // inserted", same shape the caller already sees for the empty case.
    if trimmed.is_empty() || is_junk_command(trimmed) {
        return Ok(0);
    }
    // User-facing privacy switch — backend-enforced, not just UI cosmetics.
    if load_app_settings().disable_command_history {
        return Ok(0);
    }
    let key = require_dek(&state)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_string());
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::add_command_history(&db, &key, &connection_id, trimmed, &now).map_err(|e| e.to_string())
}

/// Whether a command should be silently dropped from history. Currently matches
/// the user's complaint: commands consisting only of 'a'/'d' (case-insensitive)
/// — accidental single/double taps like "A", "D", "AD", "DA" — that are never
/// useful history. NOTE this also matches "dd"; add a whitelist here if a real
/// command starts getting dropped.
fn is_junk_command(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|c| matches!(c.to_ascii_lowercase(), 'a' | 'd'))
}

#[tauri::command]
fn list_command_history(
    state: State<AppState>,
    connection_id: String,
) -> Result<Vec<CommandHistoryItem>, String> {
    let key = require_dek(&state)?;
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let rows = db::list_command_history(&db, &key, &connection_id).map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|(id, command, pinned, created_at)| CommandHistoryItem {
            id,
            command,
            pinned,
            created_at,
        })
        .collect())
}

#[tauri::command]
fn set_command_history_pinned(state: State<AppState>, id: i64, pinned: bool) -> Result<(), String> {
    let pinned_at = if pinned {
        Some(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs().to_string())
                .unwrap_or_else(|_| "0".to_string()),
        )
    } else {
        None
    };
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::set_command_history_pinned(&db, id, pinned, pinned_at.as_deref()).map_err(|e| e.to_string())
}

#[tauri::command]
fn delete_command_history(state: State<AppState>, id: i64) -> Result<(), String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::delete_command_history(&db, id).map_err(|e| e.to_string())
}

#[tauri::command]
fn clear_command_history(
    state: State<AppState>,
    connection_id: String,
    include_pinned: bool,
) -> Result<(), String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::clear_command_history(&db, &connection_id, include_pinned).map_err(|e| e.to_string())
}

// ============ Quick Commands Commands ============

#[tauri::command]
fn add_quick_command(
    state: State<AppState>,
    connection_id: Option<String>,
    label: String,
    command: String,
) -> Result<i64, String> {
    let label = label.trim();
    let command = command.trim();
    if label.is_empty() || command.is_empty() {
        return Err("名称和命令不能为空".to_string());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_string());
    let key = require_dek(&state)?;
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let new_id = db::add_quick_command(&db, &key, connection_id.as_deref(), label, command, &now)
        .map_err(|e| e.to_string())?;
    log::info!(
        "[quick-cmd] added id={} label={:?} scope={:?}",
        new_id,
        label,
        connection_id
    );
    Ok(new_id)
}

#[tauri::command]
fn list_quick_commands(
    state: State<AppState>,
    connection_id: Option<String>,
) -> Result<Vec<QuickCommandItem>, String> {
    let key = require_dek(&state)?;
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let rows =
        db::list_quick_commands(&db, &key, connection_id.as_deref()).map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|(id, cid, label, command, sort_order)| QuickCommandItem {
            id,
            connection_id: cid,
            label,
            command,
            sort_order,
        })
        .collect())
}

#[tauri::command]
fn list_quick_commands_for_connection(
    state: State<AppState>,
    connection_id: String,
) -> Result<Vec<QuickCommandExecItem>, String> {
    let key = require_dek(&state)?;
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let rows = db::list_quick_commands_for_connection(&db, &key, &connection_id)
        .map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|(id, is_global, label, command)| QuickCommandExecItem {
            id,
            is_global,
            label,
            command,
        })
        .collect())
}

#[tauri::command]
fn update_quick_command(
    state: State<AppState>,
    id: i64,
    label: String,
    command: String,
) -> Result<(), String> {
    let label = label.trim();
    let command = command.trim();
    if label.is_empty() || command.is_empty() {
        return Err("名称和命令不能为空".to_string());
    }
    let key = require_dek(&state)?;
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::update_quick_command(&db, &key, id, label, command).map_err(|e| e.to_string())?;
    log::info!("[quick-cmd] updated id={} label={:?}", id, label);
    Ok(())
}

#[tauri::command]
fn update_quick_command_order(
    state: State<AppState>,
    id: i64,
    sort_order: i64,
) -> Result<(), String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::update_quick_command_order(&db, id, sort_order).map_err(|e| e.to_string())
}

#[tauri::command]
fn delete_quick_command(state: State<AppState>, id: i64) -> Result<(), String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::delete_quick_command(&db, id).map_err(|e| e.to_string())?;
    log::info!("[quick-cmd] deleted id={}", id);
    Ok(())
}

/// Normalize a folder path: trim, ensure leading slash, collapse duplicate
/// slashes, strip trailing slash (except root).
fn normalize_folder_path(input: &str) -> String {
    let trimmed = input.trim();
    let mut segments: Vec<&str> = vec![];
    for part in trimmed.split('/') {
        let p = part.trim();
        if !p.is_empty() {
            segments.push(p);
        }
    }
    if segments.is_empty() {
        return "/".to_string();
    }
    format!("/{}", segments.join("/"))
}

/// Does `target` (already canonicalized) live inside the app's own secret
/// area (`<config_dir>/myshell` — vault bundle, IPC port+token file, DB) or
/// the user's `~/.ssh`? Best-effort: if a directory doesn't exist yet, walk
/// up to its deepest existing ancestor and compare that, so a not-yet-created
/// file inside the config dir is still rejected. Callers degrade to a generic
/// error so this can't double as an existence oracle.
fn is_secret_path(target: &std::path::Path) -> bool {
    let mut denied: Vec<std::path::PathBuf> = Vec::new();
    if let Some(cfg) = paths::config_dir() {
        denied.push(cfg.join("myshell"));
    }
    if let Some(home) = dirs::home_dir() {
        denied.push(home.join(".ssh"));
    }
    for dir in &denied {
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
        // Walk up while the file itself doesn't exist yet; the moment the
        // probe exists, canonicalize resolves symlinks too and we compare.
        // probe restarts from `target` per denied dir — a walk-up for one
        // dir must not shrink the starting point of the next.
        let mut probe = target.to_path_buf();
        loop {
            match std::fs::canonicalize(&probe) {
                Ok(resolved) => {
                    if resolved.starts_with(&dir) {
                        return true;
                    }
                    break;
                }
                Err(_) => {
                    // Not yet on disk (or unreadable): try the parent.
                    if !probe.pop() {
                        break;
                    }
                }
            }
        }
    }
    false
}

/// Reject writes to system-critical locations. Defense-in-depth for
/// `sz_open_write` — even though the path should originate from a save
/// dialog, the cost of an over-broad check is low while the cost of an
/// over-write into `%APPDATA%\...\Startup\` or `/etc/` is high.
///
/// The check is prefix-based (case-insensitive on Windows) so it's
/// intentionally conservative — if a real save target falls under one of
/// these prefixes, the user will have to pick another folder.
fn is_protected_write_path(path: &str) -> bool {
    let p = path.replace('\\', "/");
    let lower = p.to_lowercase();

    // Windows startup / system locations.
    let win_blocks = [
        "/startup/",
        "/start menu/programs/startup/",
        "/windows/system32/",
        "/windows/system/",
        "/boot/",
        "/program files/",
        "/program files (x86)/",
    ];
    if lower.contains(':') {
        for b in win_blocks {
            if lower.contains(b) {
                return true;
            }
        }
    }

    // Unix system locations.
    let unix_blocks = [
        "/etc/", "/usr/", "/boot/", "/bin/", "/sbin/", "/lib/", "/lib64/", "/proc/", "/sys/",
        "/dev/",
    ];
    for b in unix_blocks {
        if p.starts_with(b) {
            return true;
        }
    }
    false
}

// ============ Transfer temporary workspace ============

fn transfer_temp_root() -> Result<std::path::PathBuf, String> {
    std::env::temp_dir().canonicalize().map_err(|e| format!("无法解析临时目录: {e}"))
}

fn transfer_workspace(path: &str, must_exist: bool) -> Result<std::path::PathBuf, String> {
    let path = std::path::Path::new(path);
    if path.components().count() < 2 {
        return Err("临时传输路径无效".to_string());
    }
    let root = transfer_temp_root()?;
    let relative = path.strip_prefix(&root).map_err(|_| "仅允许系统临时目录中的传输文件".to_string())?;
    let first = relative.components().next().and_then(|c| c.as_os_str().to_str())
        .ok_or("临时传输路径缺少工作目录")?;
    if !first.starts_with("transfer-myshell-") {
        return Err("临时传输路径不在受控工作目录中".to_string());
    }
    let workspace = root.join(first);
    if must_exist {
        let meta = std::fs::symlink_metadata(&workspace).map_err(|_| "临时传输工作目录不存在".to_string())?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err("临时传输工作目录无效".to_string());
        }
        let parent = path.parent().ok_or("临时传输路径无效")?;
        let parent = parent.canonicalize().map_err(|e| format!("无法解析临时传输路径: {e}"))?;
        if !parent.starts_with(&workspace) {
            return Err("临时传输路径越出工作目录".to_string());
        }
    }
    Ok(workspace)
}

#[tauri::command]
fn create_transfer_workspace() -> Result<String, String> {
    let root = transfer_temp_root()?;
    for _ in 0..8 {
        let path = root.join(format!("transfer-myshell-{}", uuid::Uuid::new_v4()));
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path.to_string_lossy().into_owned()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("创建临时传输目录失败: {e}")),
        }
    }
    Err("无法创建唯一临时传输目录".to_string())
}

#[tauri::command]
fn cleanup_transfer_workspace(path: String) -> Result<(), String> {
    let workspace = transfer_workspace(&path, true)?;
    let meta = std::fs::symlink_metadata(&workspace).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        return Err("拒绝删除符号链接工作目录".to_string());
    }
    std::fs::remove_dir_all(&workspace).map_err(|e| format!("清理临时传输目录失败: {e}"))
}

#[tauri::command]
fn read_transfer_text(path: String) -> Result<String, String> {
    const MAX_BYTES: u64 = 2 * 1024 * 1024;
    transfer_workspace(&path, true)?;
    let meta = std::fs::symlink_metadata(&path).map_err(|_| "临时传输文件不存在".to_string())?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_BYTES {
        return Err("临时传输文件无效或超过 2 MiB".to_string());
    }
    std::fs::read_to_string(&path).map_err(|e| format!("读取临时传输文件失败: {e}"))
}

#[tauri::command]
fn write_transfer_text(path: String, content: String) -> Result<(), String> {
    const MAX_BYTES: usize = 2 * 1024 * 1024;
    transfer_workspace(&path, true)?;
    if content.len() > MAX_BYTES {
        return Err("临时传输文件超过 2 MiB".to_string());
    }
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return Err("拒绝写入符号链接".to_string());
        }
    }
    std::fs::write(&path, content).map_err(|e| format!("写入临时传输文件失败: {e}"))
}

#[tauri::command]
fn remove_transfer_file(path: String) -> Result<(), String> {
    transfer_workspace(&path, true)?;
    let meta = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err("临时传输文件无效".to_string());
    }
    std::fs::remove_file(&path).map_err(|e| format!("清理临时传输文件失败: {e}"))
}

// ============ SSH Commands ============

#[tauri::command]
async fn ssh_connect(
    state: State<'_, AppState>,
    window: tauri::WebviewWindow,
    mut config: ConnectionConfig,
) -> Result<String, String> {
    // 日志里的连接目标按 redact 规则掩码：完整 user@host:port 会落盘留存，
    // 与 ftp.rs / reset_known_host 的脱敏口径保持一致。
    let target = format!(
        "{}@{}:{}",
        redact::user(&config.username),
        redact::host(&config.host),
        config.port
    );
    log::info!(
        "[ssh] connect requested: {} (auth={}, proxy={})",
        target,
        config.auth_method,
        config.proxy_type
    );
    // Resolve password from keyring here, not in ssh.rs, so the SSH module
    // doesn't need to know about the vault. Key auth uses private_key_pem
    // which is already in the config (populated by get_connections).
    if matches!(config.auth_method.as_str(), "password" | "keyboard-interactive") && config.password.is_none() {
        let key = require_dek(&state)?;
        config.password = secrets::get_password(&config.id, &key)?.map(|p| p.to_string());
    }
    if config.auth_method == "key" && config.key_passphrase.is_none() {
        let key = require_dek(&state)?;
        config.key_passphrase = secrets::get_key_passphrase(&config.id, &key)?.map(|p| p.to_string());
    }
    // Key auth: resolve the private key from the vault here too, mirroring the
    // password above, so ssh.rs stays vault-agnostic. The frontend no longer
    // receives the PEM (`ConnectionConfig::private_key_pem` is
    // skip_serializing), so it can never arrive in the config we were handed.
    if config.auth_method == "key" && config.private_key_pem.is_none() {
        let key = require_dek(&state)?;
        let pem = {
            let db = state.db.lock().map_err(|e| e.to_string())?;
            db::get_private_key_pem(&db, &key, &config.id).map_err(|e| e.to_string())?
        };
        config.private_key_pem = pem;
    }
    // Refuse to authenticate with an empty password. A missing keyring entry
    // resolves to None (then ssh.rs would send "" via unwrap_or_default),
    // which many servers count as a failed attempt and lock the account
    // after N tries. Surface the real cause instead.
    if config.auth_method == "password"
        && config
            .password
            .as_deref()
            .map(str::is_empty)
            .unwrap_or(true)
    {
        return Err("未找到保存的密码，请重新编辑该连接并输入密码".to_string());
    }
    // Same for proxy password: pull from keyring so ssh.rs sees a complete
    // proxy config and can hand it to proxy.rs without knowing about the
    // vault.
    if config.proxy_type != "none" && config.proxy_password.is_none() {
        let key = require_dek(&state)?;
        config.proxy_password =
            secrets::get_proxy_password(&config.id, &key)?.map(|p| p.to_string());
    }
    // hold_startup=true: GUI tab — the reader holds the login banner until
    // the frontend's ssh_output listener is attached (see ssh_ready).
    let result = ssh::connect(&state, Arc::new(WindowSink(window)), config, true).await;
    match &result {
        Ok(sid) => log::info!("[ssh:{}] connected to {}", sid, target),
        Err(e) => log::error!("[ssh] connect failed for {}: {}", target, e),
    }
    result
}

#[tauri::command]
async fn telnet_connect(
    state: State<'_, AppState>,
    window: tauri::WebviewWindow,
    config: crate::ConnectionConfig,
    cols: u16,
    rows: u16,
) -> Result<String, String> {
    telnet::connect(
        Arc::clone(&state.telnet_sessions),
        Arc::new(WindowSink(window)),
        config.host,
        config.port,
        config.connect_timeout_secs.unwrap_or(10) as u64,
        cols,
        rows,
    ).await
}

#[tauri::command]
async fn telnet_ready(state: State<'_, AppState>, session_id: String) -> Result<(), String> {
    telnet::frontend_ready(&state.telnet_sessions, &session_id).await
}

#[tauri::command]
async fn telnet_send(state: State<'_, AppState>, session_id: String, data: String) -> Result<(), String> {
    telnet::send_input(&state.telnet_sessions, &session_id, data.as_bytes()).await
}

#[tauri::command]
async fn telnet_resize(state: State<'_, AppState>, session_id: String, cols: u16, rows: u16) -> Result<(), String> {
    telnet::resize_terminal(&state.telnet_sessions, &session_id, cols, rows).await
}

#[tauri::command]
async fn telnet_disconnect(state: State<'_, AppState>, session_id: String) -> Result<(), String> {
    telnet::disconnect(&state.telnet_sessions, &session_id).await
}

#[tauri::command]
async fn serial_connect(
    state: State<'_, AppState>,
    window: tauri::WebviewWindow,
    config: crate::ConnectionConfig,
) -> Result<String, String> {
    let serial = serial::SerialOptions {
        baud_rate: config.serial_baud_rate,
        data_bits: config.serial_data_bits,
        parity: config.serial_parity.clone(),
        stop_bits: config.serial_stop_bits,
        flow_control: config.serial_flow_control.clone(),
    }.into_config()?;
    serial::connect(Arc::clone(&state.serial_sessions), Arc::new(WindowSink(window)), config.host, serial).await
}

#[tauri::command]
async fn serial_ready(state: State<'_, AppState>, session_id: String) -> Result<(), String> {
    if state.serial_sessions.lock().map_err(|e| e.to_string())?.contains_key(&session_id) {
        Ok(())
    } else {
        Err("Session not found".to_string())
    }
}

#[tauri::command]
async fn serial_send(state: State<'_, AppState>, session_id: String, data: String) -> Result<(), String> {
    serial::send_input(&state.serial_sessions, &session_id, data.as_bytes()).await
}

#[tauri::command]
async fn serial_resize(state: State<'_, AppState>, session_id: String, cols: u16, rows: u16) -> Result<(), String> {
    serial::resize_terminal(&state.serial_sessions, &session_id, cols, rows).await
}

#[tauri::command]
async fn serial_disconnect(state: State<'_, AppState>, session_id: String) -> Result<(), String> {
    serial::disconnect(&state.serial_sessions, &session_id).await
}

#[tauri::command]
async fn ssh_send(
    state: State<'_, AppState>,
    session_id: String,
    data: String,
) -> Result<(), String> {
    // Cap per-call input. Normal typing is a few bytes; even a deliberate
    // paste is rarely >64 KiB. A 100 MB blob from a compromised renderer
    // would otherwise sit in the unbounded command channel and balloon
    // process memory.
    const MAX_INPUT_BYTES: usize = 256 * 1024;
    if data.len() > MAX_INPUT_BYTES {
        return Err("输入数据过大".to_string());
    }
    ssh::send_input(&state, &session_id, data.as_bytes()).await
}

#[tauri::command]
async fn ssh_resize(
    state: State<'_, AppState>,
    session_id: String,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    ssh::resize_terminal(&state, &session_id, cols, rows).await
}

/// Frontend → reader handshake: the tab attached its `ssh_output` listener,
/// so release the startup hold and emit the connect-time banner (MOTD /
/// "Last login"). No-op for unknown / already-gone sessions.
#[tauri::command]
async fn ssh_ready(state: State<'_, AppState>, session_id: String) -> Result<(), String> {
    ssh::frontend_ready(&state, &session_id).await
}

#[tauri::command]
async fn ssh_disconnect(state: State<'_, AppState>, session_id: String) -> Result<(), String> {
    log::info!("[ssh:{}] disconnect requested", session_id);
    match ssh::disconnect(&state, &session_id).await {
        Ok(()) => {
            log::info!("[ssh:{}] disconnected", session_id);
            Ok(())
        }
        Err(e) => {
            log::warn!("[ssh:{}] disconnect failed: {}", session_id, e);
            Err(e)
        }
    }
}

#[tauri::command]
async fn ssh_send_zmodem(
    state: State<'_, AppState>,
    session_id: String,
    data: Vec<u8>,
) -> Result<(), String> {
    const MAX_ZMODEM_BYTES: usize = 16 * 1024 * 1024;
    if data.len() > MAX_ZMODEM_BYTES {
        return Err("数据块过大".to_string());
    }
    ssh::zmodem_send_bytes(&state, &session_id, &data).await
}

#[tauri::command]
async fn ssh_send_zmodem_abort(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<(), String> {
    ssh::zmodem_abort(&state, &session_id).await
}

/// Frontend signals the ZMODEM session is over (zmodem.js parsed ZFIN or user
/// aborted). Switches the reader task back to Normal mode authoritatively.
#[tauri::command]
async fn ssh_zmodem_finish(state: State<'_, AppState>, session_id: String) -> Result<(), String> {
    ssh::zmodem_finish(&state, &session_id).await
}

/// Native ZMODEM download: frontend chose a save path for the offered file
/// (`path` = full path) or passes `null` to skip this file.
#[tauri::command]
async fn zmodem_accept_offer(
    state: State<'_, AppState>,
    session_id: String,
    path: Option<String>,
) -> Result<(), String> {
    ssh::zmodem_accept_offer(&state, &session_id, path).await
}

/// Native ZMODEM upload: frontend selected local file(s) to upload. The reader
/// loop opens the first file, creates a ZmodemSender, and streams data directly
/// over the SSH channel (zero IPC, symmetric to the native download path).
#[tauri::command]
async fn zmodem_start_upload(
    state: State<'_, AppState>,
    session_id: String,
    paths: Vec<String>,
) -> Result<(), String> {
    ssh::zmodem_start_upload(&state, &session_id, paths).await
}

// ============ Local Terminal Commands ============
//
// Local terminal sessions (conn_type='local') spawn a shell under a PTY. They
// reuse the SSH event channel (ssh_output / ssh_closed) so the frontend
// TerminalPanel doesn't branch on event names — only on which connect/send
// commands to invoke.

#[tauri::command]
async fn local_connect(
    state: State<'_, AppState>,
    window: tauri::WebviewWindow,
    config: ConnectionConfig,
) -> Result<String, String> {
    log::info!(
        "[local] connect requested: name={} shell={:?}",
        config.name,
        config.shell_path
    );
    // No DEK/keyring resolution — a local shell has no credentials. The vault
    // must still be unlocked to list the connection row (enforced by
    // get_connections), but local_connect itself needs no secret.
    match local::connect(&state, Arc::new(WindowSink(window)), config, 80, 24).await {
        Ok(sid) => {
            log::info!("[local:{}] connected", sid);
            Ok(sid)
        }
        Err(e) => Err(e),
    }
}

#[tauri::command]
async fn local_send(
    state: State<'_, AppState>,
    session_id: String,
    data: String,
) -> Result<(), String> {
    // Same per-call cap as ssh_send — a paste is rarely >64 KiB and a
    // compromised renderer shouldn't be able to balloon the channel.
    const MAX_INPUT_BYTES: usize = 256 * 1024;
    if data.len() > MAX_INPUT_BYTES {
        return Err("输入数据过大".to_string());
    }
    local::send_input(&state, &session_id, data.as_bytes()).await
}

#[tauri::command]
async fn local_resize(
    state: State<'_, AppState>,
    session_id: String,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    local::resize_terminal(&state, &session_id, cols, rows).await
}

#[tauri::command]
async fn local_disconnect(state: State<'_, AppState>, session_id: String) -> Result<(), String> {
    log::info!("[local:{}] disconnect requested", session_id);
    match local::disconnect(&state, &session_id).await {
        Ok(()) => {
            log::info!("[local:{}] disconnected", session_id);
            Ok(())
        }
        Err(e) => {
            log::warn!("[local:{}] disconnect failed: {}", session_id, e);
            Err(e)
        }
    }
}

// ============ AI assistant ============

/// Non-secret projection of the `ai_settings` row for the settings UI. The
/// API key never leaves the backend — `has_key` only tells the form a key is
/// already stored.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct AiSettingsView {
    provider: String,
    model: Option<String>,
    base_url: Option<String>,
    proxy_url: Option<String>,
    has_key: bool,
    temperature: f64,
}

/// Stream a chat completion. Tokens arrive as `ai_token` events; the stream
/// ends with `ai_done` (or `ai_error` on failure). Vault must be unlocked,
/// since the API key is encrypted with the DEK.
#[tauri::command]
async fn ai_chat(
    state: State<'_, AppState>,
    window: tauri::WebviewWindow,
    request_id: String,
    messages: Vec<ai::ChatMessage>,
    system: Option<String>,
    context: Option<ai::AiContext>,
    supplier_id: Option<i64>,
    model_string: Option<String>,
) -> Result<(), String> {
    let sink = WindowSink(window);
    ai::chat_stream(
        &state,
        &sink,
        ai::AiChatParams {
            request_id,
            messages,
            system,
            context,
            supplier_id,
            model_string,
        },
    )
    .await
}

/// Run the read-only Linux diagnostic script over an open SSH session, then
/// stream an AI health report. Mirrors `ssh_get_server_info`'s use of
/// `ssh::exec_once`.
#[tauri::command]
async fn ai_inspect_health_ssh(
    state: State<'_, AppState>,
    window: tauri::WebviewWindow,
    session_id: String,
    request_id: String,
    supplier_id: Option<i64>,
    model_string: Option<String>,
) -> Result<(), String> {
    let sink = WindowSink(window);
    ai::inspect_health_ssh(
        &state,
        &sink,
        &session_id,
        &request_id,
        supplier_id,
        model_string,
    )
    .await
}

/// Run the read-only diagnostic script on the local machine, then stream an
/// AI health report. No PTY session needed — it's the user's own machine.
#[tauri::command]
async fn ai_inspect_health_local(
    state: State<'_, AppState>,
    window: tauri::WebviewWindow,
    request_id: String,
    supplier_id: Option<i64>,
    model_string: Option<String>,
) -> Result<(), String> {
    let sink = WindowSink(window);
    ai::inspect_health_local(&state, &sink, &request_id, supplier_id, model_string).await
}

/// Read the AI provider config. The API key is NOT returned — only `has_key`.
/// Works with the vault locked, so the settings form can render before unlock.
#[tauri::command]
fn get_ai_settings(state: State<'_, AppState>) -> Result<AiSettingsView, String> {
    let (provider, model, base_url, api_key_enc, proxy_url, temperature) = {
        let db = state.db.lock().map_err(|e| e.to_string())?;
        match db.query_row(
            "SELECT provider, model, base_url, api_key_enc, proxy_url, temperature FROM ai_settings WHERE id = 1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, f64>(5)?,
                ))
            },
        ) {
            Ok(row) => row,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                ("claude".to_string(), None, None, None, None, 0.7)
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    Ok(AiSettingsView {
        provider,
        model,
        base_url,
        proxy_url,
        has_key: api_key_enc
            .as_deref()
            .map(|s| !s.is_empty())
            .unwrap_or(false),
        temperature,
    })
}

/// Save the AI provider config. `api_key` is Optional: a non-empty value
/// re-encrypts & overwrites; empty/None leaves the existing key untouched (so
/// the user can change model without re-entering the key). Requires an
/// unlocked vault (key is encrypted with the DEK).
#[tauri::command]
async fn save_ai_settings(
    state: State<'_, AppState>,
    provider: String,
    model: Option<String>,
    base_url: Option<String>,
    proxy_url: Option<String>,
    api_key: Option<String>,
    temperature: f64,
) -> Result<(), String> {
    let dek = require_dek(&state)?;
    let new_key_enc = api_key
        .filter(|s| !s.is_empty())
        .map(|k| crypto::encrypt_with_key(&dek, k.as_bytes()))
        .transpose()?;

    let db = state.db.lock().map_err(|e| e.to_string())?;
    db.execute(
        "INSERT INTO ai_settings (id, provider, model, base_url, api_key_enc, proxy_url, temperature)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET
            provider   = excluded.provider,
            model      = excluded.model,
            base_url   = excluded.base_url,
            proxy_url  = excluded.proxy_url,
            temperature = excluded.temperature,
            api_key_enc = COALESCE(excluded.api_key_enc, ai_settings.api_key_enc)",
        rusqlite::params![provider, model, base_url, new_key_enc, proxy_url, temperature],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn get_ai_context_redaction(state: State<'_, AppState>) -> Result<bool, String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    Ok(db::ai_context_redaction_enabled(&db))
}

#[tauri::command]
fn set_ai_context_redaction(state: State<'_, AppState>, enabled: bool) -> Result<(), String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::set_ai_context_redaction(&db, enabled).map_err(|e| e.to_string())
}

/// Probe a connection config without registering a persistent session or
/// opening a tab. Dispatches to the per-protocol `test_connection` probe
/// (ssh/sftp share the SSH path; ftp + local have their own).
///
/// Credentials mirror `ssh_connect`/`ftp_connect`: the form's typed
/// `password`/`proxy_password` win when present; otherwise we resolve from the
/// keyring by `config.id` (edit mode, where the dialog shows "留空保持不变").
/// For password auth in new-connection mode with no id and no typed password,
/// we refuse to test rather than send an empty password (many servers count
/// that as a failed attempt and lock the account). The whole probe is wrapped
/// in a 15s timeout so a hung host returns a clean error instead of blocking
/// the UI.
#[tauri::command]
async fn test_connection(
    state: State<'_, AppState>,
    mut config: ConnectionConfig,
) -> Result<String, String> {
    // ── 1. Resolve credentials (same rules as ssh_connect / ftp_connect) ──
    if config.conn_type != "local" && config.auth_method != "key" && config.password.is_none() {
        if !config.id.is_empty() {
            let key = require_dek(&state)?;
            config.password = secrets::get_password(&config.id, &key)?.map(|p| p.to_string());
        }
        // Empty/missing password on password-auth: refuse to test. Sending an
        // empty password would be counted as a failed attempt by many servers
        // and can trigger lockout after N tries — same guard as ssh_connect.
        if config.auth_method == "password"
            && config
                .password
                .as_deref()
                .map(str::is_empty)
                .unwrap_or(true)
        {
            return Err("未填写密码，无法测试".to_string());
        }
    }
    if config.conn_type != "local"
        && config.proxy_type != "none"
        && config.proxy_password.is_none()
        && !config.id.is_empty()
    {
        let key = require_dek(&state)?;
        config.proxy_password =
            secrets::get_proxy_password(&config.id, &key)?.map(|p| p.to_string());
    }

    // ── 2. Dispatch under a 15s timeout ──
    let probe = async {
        match config.conn_type.as_str() {
            "ssh" | "sftp" => ssh::test_connection(&state, &config).await,
            "ftp" => ftp::test_connection(&config).await,
            "local" => local::test_connection(&config).await,
            "telnet" => {
                let host = config.host.clone();
                let port = config.port;
                tokio::time::timeout(std::time::Duration::from_secs(5), tokio::net::TcpStream::connect((host.as_str(), port)))
                    .await
                    .map_err(|_| "Telnet 连接超时".to_string())?
                    .map_err(|e| format!("Telnet 连接失败: {}", e))?;
                Ok(format!("Telnet {}:{} 可连接", host, port))
            }
            "serial" => {
                let path = config.shell_path.clone().filter(|p| !p.trim().is_empty())
                    .ok_or_else(|| "请填写串口设备路径".to_string())?;
                let serial_config = crate::serial::SerialConfig {
                    baud_rate: config.serial_baud_rate.unwrap_or(115200),
                    data_bits: config.serial_data_bits.unwrap_or(8),
                    parity: config.serial_parity.as_deref().map(|v| serde_json::from_value::<crate::serial::SerialParity>(serde_json::json!(v))).transpose().map_err(|e| e.to_string())?.unwrap_or_default(),
                    stop_bits: config.serial_stop_bits.unwrap_or(1),
                    flow_control: config.serial_flow_control.as_deref().map(|v| serde_json::from_value::<crate::serial::SerialFlowControl>(serde_json::json!(v))).transpose().map_err(|e| e.to_string())?.unwrap_or_default(),
                };
                serial_config.validate()?;
                struct ProbeSink;
                impl crate::EventSink for ProbeSink {
                    fn emit_raw(&self, _event: &str, _payload: serde_json::Value) {}
                }
                let sessions = Arc::new(Mutex::new(std::collections::HashMap::new()));
                let sink = Arc::new(ProbeSink);
                let session_id = crate::serial::connect(sessions.clone(), sink, path, serial_config).await?;
                let _ = crate::serial::disconnect(&sessions, &session_id).await;
                Ok::<_, String>("串口设备可打开".to_string())
            }
            other => Err(format!("未知连接类型: {}", other)),
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(15), probe)
        .await
        .map_err(|_| "连接测试超时（15s）— 通常网络不可达、防火墙拦截、或服务未运行".to_string())?
}

/// Test the AI provider config with a minimal non-streaming request. Accepts
/// optional overrides so the user can validate the CURRENT FORM VALUES
/// (including an unsaved typed API key) without saving first. When an
/// override is None or empty, the vault-stored value is used.
#[tauri::command]
async fn ai_test_settings(
    state: State<'_, AppState>,
    overrides: Option<ai::AiTestOverrides>,
) -> Result<String, String> {
    let overrides = overrides.unwrap_or_default();
    ai::test_settings(&state, overrides).await
}

// ── Multi-model management commands ──────────────────────────────────────

#[tauri::command]
fn list_ai_models(state: State<'_, AppState>) -> Result<Vec<ai::AiModelInfo>, String> {
    ai::list_ai_models_cmd(&state)
}

#[tauri::command]
fn get_active_ai_model_id(state: State<'_, AppState>) -> Result<Option<i64>, String> {
    ai::get_active_model_id(&state)
}

#[tauri::command]
fn get_active_ai_selection(state: State<'_, AppState>) -> Result<ai::ActiveAiSelection, String> {
    ai::get_active_selection_cmd(&state)
}

#[tauri::command]
fn save_ai_model(
    state: State<'_, AppState>,
    id: Option<i64>,
    name: String,
    provider: String,
    model_id: String,
    base_url: Option<String>,
    api_key: Option<String>,
    proxy_url: Option<String>,
    temperature: f64,
    models: Option<Vec<SupplierModelPayload>>,
) -> Result<i64, String> {
    let models_arg = models.map(|list| {
        list.into_iter()
            .map(|m| (m.model_id, m.label))
            .collect::<Vec<_>>()
    });
    ai::save_ai_model_cmd(
        &state,
        id,
        name,
        provider,
        model_id,
        base_url,
        api_key,
        proxy_url,
        temperature,
        models_arg,
    )
}

#[tauri::command]
fn delete_ai_model(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    ai::delete_ai_model_cmd(&state, id)
}

#[tauri::command]
fn set_active_ai_model(
    state: State<'_, AppState>,
    id: i64,
    model_string: Option<String>,
) -> Result<(), String> {
    ai::set_active_ai_model_cmd(&state, id, model_string)
}

#[tauri::command]
fn init_ai_presets(state: State<'_, AppState>) -> Result<(), String> {
    ai::init_ai_presets_cmd(&state)
}

/// Fetch available models from a provider's /models endpoint (OpenAI format).
#[tauri::command]
async fn fetch_provider_models(
    provider: String,
    base_url: String,
    api_key: String,
) -> Result<Vec<String>, String> {
    ai::fetch_provider_models(&provider, &base_url, &api_key).await
}

/// Fetch available models for a specific supplier by id. Decrypts the stored
/// key server-side — used after save so the frontend doesn't handle plaintext.
#[tauri::command]
async fn fetch_models_for_supplier(
    state: State<'_, AppState>,
    supplier_id: i64,
    override_key: Option<String>,
) -> Result<Vec<String>, String> {
    ai::fetch_models_for_supplier(&state, supplier_id, override_key).await
}

// ── Supplier model management ─────────────────────────────────────────────

/// Payload for a single model entry when saving a supplier (model_id + label).
#[derive(serde::Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SupplierModelPayload {
    pub model_id: String,
    pub label: Option<String>,
}

#[tauri::command]
fn list_supplier_models(
    state: State<'_, AppState>,
    supplier_id: i64,
) -> Result<Vec<ai::SupplierModelInfo>, String> {
    ai::list_supplier_models_cmd(&state, supplier_id)
}

#[tauri::command]
fn add_supplier_model(
    state: State<'_, AppState>,
    supplier_id: i64,
    model_id: String,
    label: Option<String>,
) -> Result<i64, String> {
    ai::add_supplier_model_cmd(&state, supplier_id, model_id, label)
}

#[tauri::command]
fn remove_supplier_model(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    ai::remove_supplier_model_cmd(&state, id)
}

#[tauri::command]
fn toggle_ai_model_enabled(
    state: State<'_, AppState>,
    id: i64,
    enabled: bool,
) -> Result<(), String> {
    ai::toggle_ai_model_enabled_cmd(&state, id, enabled)
}

// ============ Elevation (run as admin) ============

/// Whether MyShell is running elevated (admin on Windows, root on Unix). Drives
/// the "管理员权限" status chip in Settings — the local-terminal admin story is
/// "elevate the whole app" (see `elevation.rs`), so the UI just reports state.
#[tauri::command]
fn is_elevated() -> bool {
    elevation::is_elevated()
}

/// Re-launch MyShell elevated via the UAC consent dialog, then exit the current
/// (non-elevated) process. The elevated instance starts independently. Errors
/// if the user cancels UAC — in which case we stay running as-is.
#[tauri::command]
fn restart_as_admin(app: tauri::AppHandle) -> Result<(), String> {
    elevation::restart_as_admin()?;
    // Elevated instance is launching; tear this process down. `exit(0)` runs the
    // ExitRequested handler so live SSH/local sessions drain gracefully.
    app.exit(0);
    Ok(())
}

// ============ Port Forwarding ============

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ForwardRuleView {
    id: String,
    name: String,
    connection_id: String,
    /// "local" | "remote"
    direction: String,
    bind_host: String,
    bind_port: u16,
    target_host: String,
    target_port: u16,
    enabled: bool,
    created_at: String,
    /// Live tunnel snapshot when the rule is running; None when stopped.
    tunnel: Option<forward::TunnelStatus>,
}

impl ForwardRuleView {
    fn from_row(row: db::PortForwardRow, tunnel: Option<forward::TunnelStatus>) -> Self {
        Self {
            id: row.id,
            name: row.name,
            connection_id: row.connection_id,
            direction: row.direction,
            bind_host: row.bind_host,
            bind_port: row.bind_port,
            target_host: row.target_host,
            target_port: row.target_port,
            enabled: row.enabled,
            created_at: row.created_at,
            tunnel,
        }
    }
}

/// Every stored rule plus its live tunnel state. Does NOT require an unlocked
/// vault: rules are plaintext by design (see `db::save_port_forward`), so the
/// settings panel can list them before unlock.
#[tauri::command]
fn forward_list_rules(state: State<'_, AppState>) -> Result<Vec<ForwardRuleView>, String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let rows = db::list_port_forwards(&db).map_err(|e| e.to_string())?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let tunnel = state.port_forwards.status(&r.id);
            ForwardRuleView::from_row(r, tunnel)
        })
        .collect())
}

/// Create or update a rule. `id` empty means "new" (a UUID is minted here);
/// a non-empty id updates in place, which is how the edit dialog works.
#[tauri::command]
fn forward_save_rule(state: State<'_, AppState>, rule: ForwardRuleView) -> Result<String, String> {
    let id = if rule.id.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        rule.id.clone()
    };
    let now = chrono::Utc::now().to_rfc3339();
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::save_port_forward(
        &db,
        &id,
        &rule.name,
        &rule.connection_id,
        &rule.direction,
        &rule.bind_host,
        rule.bind_port,
        &rule.target_host,
        rule.target_port,
        rule.enabled,
        &now,
    )?;
    Ok(id)
}

#[tauri::command]
async fn forward_delete_rule(state: State<'_, AppState>, id: String) -> Result<(), String> {
    // Stop first: deleting a running rule's DB row while its listener is
    // still bound would orphan the socket with no way to stop it. Reuse the
    // same teardown as `forward_stop` so the rule's dedicated SSH connection
    // is dropped too.
    teardown_tunnel(&state, &id).await;
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::delete_port_forward(&db, &id)
}

#[tauri::command]
fn forward_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<(), String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db::set_port_forward_enabled(&db, &id, enabled)
}

/// Start a tunnel. Resolves the rule's connection, dials a dedicated SSH
/// session for it, then binds (local) or asks the server to listen (remote).
///
/// The tunnel owns its own SSH connection rather than reusing a terminal
/// tab's session: a forward must outlive the tab it was configured from, and
/// sharing a session would make closing that tab silently kill the tunnel.
#[tauri::command]
async fn forward_start(state: State<'_, AppState>, id: String) -> Result<u16, String> {
    let row = {
        let db = state.db.lock().map_err(|e| e.to_string())?;
        db::get_port_forward(&db, &id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "规则不存在".to_string())?
    };
    let rule = forward::ForwardRule {
        id: row.id,
        name: row.name,
        connection_id: row.connection_id.clone(),
        direction: row.direction,
        bind_host: row.bind_host,
        bind_port: row.bind_port,
        target_host: row.target_host,
        target_port: row.target_port,
        enabled: row.enabled,
        created_at: row.created_at,
    };

    // Credentials follow the same precedence as ssh_connect: typed values win,
    // otherwise resolve from the keyring by connection id.
    let key = require_dek(&state)?;
    let mut config = {
        let db = state.db.lock().map_err(|e| e.to_string())?;
        db::get_connection(&db, &key, &row.connection_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "该规则引用的连接已不存在".to_string())?
    };
    if matches!(config.auth_method.as_str(), "password" | "keyboard-interactive") && config.password.is_none() {
        config.password = secrets::get_password(&config.id, &key)?.map(|p| p.to_string());
    }
    if config.auth_method == "key" {
        if config.private_key_pem.is_none() {
            let pem = {
                let db = state.db.lock().map_err(|e| e.to_string())?;
                db::get_private_key_pem(&db, &key, &config.id).map_err(|e| e.to_string())?
            };
            config.private_key_pem = pem;
        }
        if config.key_passphrase.is_none() {
            config.key_passphrase = secrets::get_key_passphrase(&config.id, &key)?.map(|p| p.to_string());
        }
    }
    if config.conn_type != "local" && config.proxy_password.is_none() && config.proxy_type != "none"
    {
        config.proxy_password =
            secrets::get_proxy_password(&config.id, &key)?.map(|p| p.to_string());
    }
    drop(key);

    // A dedicated dial: no PTY, no shell, no tab. `hold_startup` is irrelevant
    // here — the session never spawns a channel reader, so nothing holds bytes.
    //
    // The handle is wrapped once and shared: the session registry keeps a
    // clone so `forward_stop` / `disconnect` can reach it (to cancel a
    // server-side listener), and the tunnel task clones the same Arc.
    let handle = Arc::new(ssh::dial_and_authenticate(&state, &config, false).await?);
    let session_id = uuid::Uuid::new_v4().to_string();

    // Register the handle under a synthetic session id so the manager's
    // teardown path (which keys off session ids) can find and release it.
    {
        let mut sessions = state.ssh_sessions.lock().map_err(|e| e.to_string())?;
        sessions.insert(
            session_id.clone(),
            ssh::SshSession {
                handle: Arc::clone(&handle),
                config: Arc::new(config),
                // No reader task owns this session, so the command channel is
                // never polled. A dead sender is harmless: nothing sends.
                command_tx: {
                    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
                    tx
                },
            },
        );
    }

    let port = match rule.direction.as_str() {
        "remote" => {
            state
                .port_forwards
                .start_remote(&rule, &handle, &session_id)
                .await?
        }
        "dynamic" => {
            state
                .port_forwards
                .start_dynamic(&rule, &handle, &session_id)
                .await?
        }
        _ => {
            state
                .port_forwards
                .start_local(&rule, &handle, &session_id)
                .await?
        }
    };
    log::info!(
        "[fwd:{}] {} tunnel up on {}:{} → {}:{}",
        rule.id,
        rule.direction,
        rule.bind_host,
        port,
        rule.target_host,
        rule.target_port
    );
    Ok(port)
}

/// Tear a tunnel down completely: drop its bookkeeping, then disconnect the
/// SSH connection it dialled (see `forward_start`).
///
/// `ssh::disconnect` already releases the server-side listener and stops any
/// remaining tunnels bound to that session, so no separate `release_remote`
/// call is needed here.
///
/// Skipping the disconnect leaked one live SSH connection plus its
/// `ssh_sessions` map entry on every start/stop cycle; the handle stayed open
/// for the process lifetime.
async fn teardown_tunnel(state: &AppState, id: &str) {
    // Snapshot the tunnel's synthetic session ids BEFORE `stop()`: `stop`
    // clears the session bindings, so they are unreachable afterwards.
    let session_ids: Vec<String> = {
        state
            .port_forwards
            .session_owner_snapshot()
            .into_iter()
            .filter(|(rid, _)| rid == id)
            .map(|(_, sid)| sid)
            .collect()
    };
    // Drop the tunnel's bookkeeping first so no new connection is accepted.
    state.port_forwards.stop(id);
    for sid in session_ids {
        let _ = ssh::disconnect(state, &sid).await;
    }
}

#[tauri::command]
async fn forward_stop(state: State<'_, AppState>, id: String) -> Result<(), String> {
    teardown_tunnel(&state, &id).await;
    Ok(())
}

// ============ SSH Server Info ============
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerInfo {
    os_pretty: String,
    kernel: String,
    /// `hostname` (fallback `/proc/sys/kernel/hostname`). Empty when both fail.
    hostname: String,
    /// CPU model from `/proc/cpuinfo` (`model name`, ARM `Hardware`). Empty
    /// when the kernel exposes none (e.g. restricted containers).
    cpu_model: String,
    cpu_cores: u32,
    /// MemTotal from `/proc/meminfo` (kB × 1024); `free -b` fallback on
    /// systems where /proc is unreadable.
    mem_total_bytes: u64,
    /// Used memory = `total − MemAvailable` (the kernel's usable-memory
    /// estimate; matches htop 3.x / node_exporter). Falls back to the
    /// old-kernel estimate (no MemAvailable), then to procps's corrected
    /// `used`.
    mem_used_bytes: u64,
    cpu_usage_pct: f32,
    /// `mem_used_bytes / mem_total_bytes * 100`. 0 when total is 0.
    mem_usage_pct: f32,
    /// Aggregate bytes across all `/dev/...` partitions. Reported as the
    /// "整体磁盘" number; individual partition sizes are surfaced separately.
    disk_total_bytes: u64,
    disk_used_bytes: u64,
    /// `disk_used_bytes / disk_total_bytes * 100`. 0 when total is 0.
    disk_total_pct: f32,
    /// Device node of the busiest `/dev/...` partition, e.g. `/dev/sda1`.
    disk_max_dev: String,
    /// Mount path of the busiest partition, e.g. `/` or `/home`. Empty when
    /// no real block-device partitions exist.
    disk_max_mount: String,
    /// Size of the busiest partition, in the human-readable unit emitted by
    /// `df -h` (e.g. `100G`, `1.5T`). Frontend renders verbatim.
    disk_max_size: String,
    /// Used bytes of the busiest partition, same unit source as `disk_max_size`.
    disk_max_used: String,
    /// Utilization percent (0–100) of the busiest partition — drives the
    /// usage-bar color threshold in the UI.
    disk_max_pct: f32,
    /// Aggregate disk I/O throughput in bytes/sec across hardware-backed
    /// block devices (partitions and stacked virtual devices excluded).
    /// Two consecutive `/proc/diskstats` samples over the same 1s window as
    /// the CPU samples, so the numbers are directly comparable.
    disk_read_bps: u64,
    disk_write_bps: u64,
    /// Aggregate network throughput in bytes/sec across physical NICs
    /// (`/proc/net/dev`, `lo` and virtual devices excluded).
    net_rx_bps: u64,
    net_tx_bps: u64,
    /// TCP-connect round-trip to the host's own loopback in milliseconds.
    /// A cheap liveness/latency signal that needs no extra tooling.
    /// 0 when the measurement failed (no /dev/tcp, restricted shell).
    latency_ms: u32,
    /// 1/5/15-minute load averages from `/proc/loadavg`.
    loadavg_1: f32,
    loadavg_5: f32,
    loadavg_15: f32,
    /// Swap from `/proc/meminfo` (kB × 1024); `free -b` `Swap:` row fallback.
    swap_total_bytes: u64,
    swap_used_bytes: u64,
    /// Seconds since boot (`/proc/uptime`, whole seconds).
    uptime_secs: u64,
    /// Number of process directories under `/proc` at probe time.
    processes: u32,
    /// True when the last refresh timed out — the frontend should grey out
    /// the values to signal staleness.
    stale: bool,
}

/// Combined probe script — runs in a single exec round-trip (~1s due to the
/// sleep between /proc/stat samples). All sections are delimited by `=TAG=`
/// markers so the parser can slice without relying on line counts.
///
/// Extra identity/health sections: `=HN=` hostname, `=CM=` CPU model (the
/// `model name` key on x86, `Hardware` on ARM — `/proc/cpuinfo` never has
/// both), `=LA=` load averages, `=UP=` uptime seconds, `=PC=` process count
/// (`/proc/<pid>` directories; cheap and portable, unlike `ps`).
///
/// Memory reads `/proc/meminfo` directly: the kernel generates it, so the
/// keys are always English and the unit always kB regardless of the server's
/// locale — `free` localizes its row labels (e.g. `内存：` on zh_CN.UTF-8),
/// which the parser can't match. `LC_ALL=C free -b` stays as the fallback
/// for systems where /proc is unreadable.
///
/// Disk uses two passes:
/// - `=DT=` sums bytes across all `/dev/...` partitions for the aggregate
///   total + used (the user-facing "how full is this box" number).
/// - `=DM=` keeps `df -h` human-readable strings per partition so we can
///   surface the busiest partition's size/used without lossy byte→unit
///   reformatting in Rust.
///
/// `=N1=` / `=N2=` and `=D1=` / `=D2=` are the two-sample pairs for network
/// and disk throughput, taken either side of the same `sleep 1` that feeds
/// the CPU samples — one round-trip, three rates.
///
/// Network filters to physical NICs: `/proc/net/dev` lists `lo` plus every
/// virtual device (docker0, veth*, br-*, tun*). Summing them all double- or
/// triple-counts container traffic, so the awk skips `lo`, `veth`, `docker`,
/// `br-`, `tun`, `tap`, and `virbr` prefixes. `/proc/net/dev` has no
/// interface-count field to filter against, so prefix matching is the
/// pragmatic option; a missed exotic name shows up as a slightly higher
/// rate, never a wrong connection.
///
/// Disk filters to whole disks: `/proc/diskstats` field 1 is the device
/// name, and a partition is `<disk><number>` (sda1). We count a device only
/// when its name has no trailing digit AND its name isn't in the stacked
/// set (`dm-`, `md`, `loop`, `ram`, `sr`, `zram`) — otherwise `sda` + `sda1`
/// both count the same bytes, and an LVM/LUKS stack counts them a third and
/// fourth time. Sector counts are converted with `*512`.
///
/// Latency uses bash's `/dev/tcp` when the shell has it (bash, not dash —
/// hence the `command -v bash` guard). One connect + immediate close to
/// 127.0.0.1:22, timed with `date +%s%N`. 0 on any failure path: a
/// restricted shell without /dev/tcp reports nothing rather than a bogus
/// number.
const SERVER_INFO_SCRIPT: &str = r#"echo "=OS="; (. /etc/os-release 2>/dev/null && echo "$PRETTY_NAME") || uname -sr
echo "=K="; uname -r
echo "=HN="; hostname 2>/dev/null || cat /proc/sys/kernel/hostname 2>/dev/null
echo "=CM="; awk -F: '/^(model name|Hardware)/{sub(/^[ \t]+/,"",$2); if ($2 != "") {print $2; exit}}' /proc/cpuinfo 2>/dev/null
echo "=C="; nproc 2>/dev/null || grep -c '^processor' /proc/cpuinfo
echo "=M="; awk '/^(MemTotal|MemAvailable|MemFree|Buffers|Cached|SReclaimable|SwapTotal|SwapFree):/' /proc/meminfo 2>/dev/null || LC_ALL=C free -b 2>/dev/null
echo "=LA="; cat /proc/loadavg 2>/dev/null
echo "=UP="; cut -d. -f1 /proc/uptime 2>/dev/null
echo "=PC="; ls -d /proc/[0-9]* 2>/dev/null | wc -l
echo "=DT="; df -B1 2>/dev/null | awk 'NR>1 && $1 ~ /^\/dev\// {print $2,$3}'
echo "=DM="; df -h 2>/dev/null | awk 'NR>1 && $1 ~ /^\/dev\// {sub(/%/,"",$5); print $1,$2,$3,$5,$6}'
echo "=N1="; awk 'NR>2 {sub(/:/,"",$1); if ($1 !~ /^(lo|veth|docker|br-|tun|tap|virbr)/) {r+=$2; t+=$10}} END {print r+0, t+0}' /proc/net/dev 2>/dev/null
echo "=D1="; awk '$3 !~ /[0-9]$/ && $3 !~ /^(dm-|md|loop|ram|sr|zram)/ {r+=$6; w+=$10} END {print (r+0)*512, (w+0)*512}' /proc/diskstats 2>/dev/null
echo "=S1="; head -n1 /proc/stat
sleep 1
echo "=S2="; head -n1 /proc/stat
echo "=N2="; awk 'NR>2 {sub(/:/,"",$1); if ($1 !~ /^(lo|veth|docker|br-|tun|tap|virbr)/) {r+=$2; t+=$10}} END {print r+0, t+0}' /proc/net/dev 2>/dev/null
echo "=D2="; awk '$3 !~ /[0-9]$/ && $3 !~ /^(dm-|md|loop|ram|sr|zram)/ {r+=$6; w+=$10} END {print (r+0)*512, (w+0)*512}' /proc/diskstats 2>/dev/null
echo "=L="; if command -v bash >/dev/null 2>&1; then s=$(date +%s%N); (exec 3<>/dev/tcp/127.0.0.1/22) 2>/dev/null && exec 3>&- 2>/dev/null; e=$(date +%s%N); echo $(( (e - s) / 1000000 )); else echo 0; fi"#;

/// 把 exec 探针的原始错误翻译成用户能照做的文案。
///
/// 两类失败必须分开，否则用户会按错的方向修：
/// - **`Session not found`**：`open_exec_channel` 里 `sessions.get(id)` 返回
///   `None`——前端持有的 session_id 已不在后端 map 里（`disconnect` 是唯一
///   移除点：标签被关、重连换了新 id、或连接彻底断开）。重连也无用
///   （`reconnect_session` 同样取不到 config），正确动作是重开终端。
/// - **通道打不开**：`exec_once` 在传输层已死时会重连一次，仍失败说明该账号
///   不允许额外会话通道（`MaxSessions=1` 之类）。这句提示原来也套在
///   `Session not found` 上，用户点了「重新连接」永远好不了。
///
/// 其余错误原样返回，不编造解释。
fn format_server_info_error(raw: &str) -> String {
    if raw.contains("Session not found") {
        return "该会话已关闭，服务器信息条已停止刷新。请关闭此标签页并重新连接；\
                若终端本身仍在正常使用，说明信息条拿到的会话 id 已失效，重新打开终端即可恢复。"
            .to_string();
    }
    if raw.contains("Open exec channel failed") || raw.contains("exec failed") {
        return format!(
            "无法读取服务器信息：当前 SSH 连接已失效，或该账号不允许额外会话通道。\n\
             请点击终端里的「重新连接」；若反复出现，说明该服务器限制单会话，服务器信息条将不可用。\n\
             （底层：{}）",
            raw
        );
    }
    raw.to_string()
}

#[tauri::command]
async fn ssh_get_server_info(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<ServerInfo, String> {
    let raw = match tokio::time::timeout(
        std::time::Duration::from_secs(8),
        ssh::exec_once(&state, &session_id, SERVER_INFO_SCRIPT),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => return Err(format_server_info_error(&e)),
        // On timeout, return a stale snapshot so the UI can grey it out
        // instead of erroring the whole panel.
        Err(_) => {
            return Ok(ServerInfo {
                os_pretty: "unknown".into(),
                kernel: "unknown".into(),
                hostname: String::new(),
                cpu_model: String::new(),
                cpu_cores: 0,
                mem_total_bytes: 0,
                mem_used_bytes: 0,
                cpu_usage_pct: 0.0,
                mem_usage_pct: 0.0,
                disk_total_bytes: 0,
                disk_used_bytes: 0,
                disk_total_pct: 0.0,
                disk_max_dev: String::new(),
                disk_max_mount: String::new(),
                disk_max_size: String::new(),
                disk_max_used: String::new(),
                disk_max_pct: 0.0,
                disk_read_bps: 0,
                disk_write_bps: 0,
                net_rx_bps: 0,
                net_tx_bps: 0,
                latency_ms: 0,
                loadavg_1: 0.0,
                loadavg_5: 0.0,
                loadavg_15: 0.0,
                swap_total_bytes: 0,
                swap_used_bytes: 0,
                uptime_secs: 0,
                processes: 0,
                stale: true,
            });
        }
    };

    Ok(parse_server_info(&raw))
}

/// Slice the raw output by `=TAG=` markers and parse each section. Tolerant —
/// missing or malformed sections produce zeros rather than errors so the UI
/// degrades gracefully on minimal systems (e.g. busybox without `nproc`).
fn parse_server_info(raw: &str) -> ServerInfo {
    /// Extract content between `=TAG=` and the next `\n=` (next tag's leading
    /// `=`). Tags are emitted by the shell as `echo "=OS="` etc., so the
    /// actual bytes are `=OS=\n...content...\n=K=\n...`. The trailing newline
    /// before the next tag is the section terminator.
    fn section<'a>(raw: &'a str, tag: &str) -> &'a str {
        let start = match raw.find(tag) {
            Some(i) => i + tag.len(),
            None => return "",
        };
        let rest = &raw[start..];
        // Skip a single leading newline so `=OS=\nLinux` → "Linux".
        let rest = rest.strip_prefix('\n').unwrap_or(rest);
        let end = rest.find("\n=").unwrap_or(rest.len());
        rest[..end].trim_end_matches('\r')
    }

    let os_pretty = section(raw, "=OS=")
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    let kernel = section(raw, "=K=").lines().next().unwrap_or("").to_string();
    let hostname = section(raw, "=HN=").trim().to_string();
    // CPU model: `model name` on x86, `Hardware` on ARM. Empty when neither
    // is exposed (some containers), never a fabricated string.
    let cpu_model = section(raw, "=CM=").trim().to_string();
    let cpu_cores = section(raw, "=C=")
        .lines()
        .next()
        .and_then(|l| l.trim().parse::<u32>().ok())
        .unwrap_or(0);

    // =M= carries /proc/meminfo lines (kernel-generated: keys always English,
    // unit always kB — immune to the server's locale and to procps presence).
    // Usage = MemTotal − MemAvailable, the kernel's own usable-memory estimate
    // (what htop 3.x / node_exporter / k8s report). Kernels predating
    // MemAvailable (< 3.14) estimate used as total − (MemFree + Buffers +
    // Cached + SReclaimable). When no meminfo key parsed (e.g. /proc hidden),
    // the section holds the `LC_ALL=C free -b` fallback output and is parsed
    // the legacy way below.
    let mem_section = section(raw, "=M=");
    let mut mi_total: u64 = 0;
    let mut mi_available: Option<u64> = None;
    let mut mi_free: u64 = 0;
    let mut mi_buffers: u64 = 0;
    let mut mi_cached: u64 = 0;
    let mut mi_sreclaimable: u64 = 0;
    let mut mi_swap_total: u64 = 0;
    let mut mi_swap_free: u64 = 0;
    for line in mem_section.lines() {
        let (key, val) = match line.split_once(':') {
            Some(kv) => kv,
            None => continue,
        };
        // "MemTotal:  15885113 kB" → first numeric token; meminfo is kB.
        let bytes = match val
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<u64>().ok())
        {
            Some(kb) => kb.saturating_mul(1024),
            None => continue,
        };
        match key.trim() {
            "MemTotal" => mi_total = bytes,
            "MemAvailable" => mi_available = Some(bytes),
            "MemFree" => mi_free = bytes,
            "Buffers" => mi_buffers = bytes,
            "Cached" => mi_cached = bytes,
            "SReclaimable" => mi_sreclaimable = bytes,
            "SwapTotal" => mi_swap_total = bytes,
            "SwapFree" => mi_swap_free = bytes,
            _ => {}
        }
    }
    let (mem_total, mem_used) = if mi_total > 0 {
        // Saturate against accounting weirdness (available > total).
        let used = match mi_available {
            Some(av) => mi_total.saturating_sub(av),
            None => mi_total.saturating_sub(
                mi_free
                    .saturating_add(mi_buffers)
                    .saturating_add(mi_cached)
                    .saturating_add(mi_sreclaimable),
            ),
        };
        (mi_total, used)
    } else {
        // free -b fallback (procps ≥ 3.3.10):
        // "Mem:  total  used  free  shared  buff/cache  available"
        // procps's derived `used` column overstates pressure on shmem/tmpfs-
        // heavy boxes, so prefer `total − available`. Old `free` output also
        // has 7 tokens on the Mem: line (… buffers cached), so the available
        // column must be detected from the header, not the token count.
        let has_available = mem_section
            .lines()
            .next()
            .map(|header| header.contains("available"))
            .unwrap_or(false);
        mem_section
            .lines()
            .find(|l| l.starts_with("Mem:"))
            .and_then(|l| {
                let v: Vec<&str> = l.split_whitespace().collect();
                let total = v.get(1)?.parse::<u64>().ok()?;
                let used = if has_available && v.len() >= 7 {
                    // Saturate against accounting weirdness (available > total).
                    total.saturating_sub(v.get(6)?.parse::<u64>().ok()?)
                } else {
                    // Legacy free (< procps 3.3.10): no available column, and
                    // the Mem: used there counts buffers/cache as consumed.
                    // Prefer the corrected "-/+ buffers/cache:" row.
                    mem_section
                        .lines()
                        .find(|l| l.starts_with("-/+ buffers/cache:"))
                        .and_then(|l| l.split_whitespace().nth(2))
                        .and_then(|s| s.parse::<u64>().ok())
                        .or_else(|| v.get(2).and_then(|s| s.parse::<u64>().ok()))?
                };
                Some((total, used))
            })
            .unwrap_or((0, 0))
    };

    // Swap: /proc/meminfo primary (`SwapTotal − SwapFree`), `free -b`'s
    // `Swap:` row (total used free) only when meminfo yielded nothing.
    let (swap_total, swap_used) = if mi_swap_total > 0 {
        (mi_swap_total, mi_swap_total.saturating_sub(mi_swap_free))
    } else if let Some(line) = mem_section.lines().find(|l| l.starts_with("Swap:")) {
        let v: Vec<&str> = line.split_whitespace().collect();
        (
            v.get(1).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
            v.get(2).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
        )
    } else {
        (0, 0)
    };

    // =DT= is two columns (total used) per partition in raw bytes; we sum
    // them for the aggregate disk usage number.
    let (disk_total, disk_used) =
        section(raw, "=DT=")
            .lines()
            .fold((0u64, 0u64), |(t, u), line| {
                let v: Vec<&str> = line.split_whitespace().collect();
                if v.len() >= 2 {
                    (
                        t.saturating_add(v[0].parse::<u64>().unwrap_or(0)),
                        u.saturating_add(v[1].parse::<u64>().unwrap_or(0)),
                    )
                } else {
                    (t, u)
                }
            });

    // =DM= is the per-partition `df -h` view: "dev size used use% mount".
    // Pick the busiest partition and keep its human-readable size/used.
    let mut disk_max_pct: f32 = 0.0;
    let mut disk_max_dev = String::new();
    let mut disk_max_mount = String::new();
    let mut disk_max_size = String::new();
    let mut disk_max_used = String::new();
    for line in section(raw, "=DM=").lines() {
        let v: Vec<&str> = line.split_whitespace().collect();
        if v.len() < 5 {
            continue;
        }
        let usage: f32 = v[3].parse().unwrap_or(0.0);
        if usage >= disk_max_pct {
            disk_max_pct = usage;
            disk_max_dev = v[0].to_string();
            disk_max_size = v[1].to_string();
            disk_max_used = v[2].to_string();
            // df -h's mount column is the last; paths with spaces are rare
            // but possible — join all trailing fields to recover the path.
            disk_max_mount = v[4..].join(" ");
        }
    }

    let cpu_usage = {
        let s1 = section(raw, "=S1=").lines().next().unwrap_or("");
        let s2 = section(raw, "=S2=").lines().next().unwrap_or("");
        cpu_busy_pct(s1, s2)
    };

    // =N1= / =N2= and =D1= / =D2= are "rx tx" / "read written" byte pairs
    // either side of the same 1s sleep the CPU samples straddle, so the
    // derived rates share one denominator and one window.
    let (net_rx_bps, net_tx_bps) = rate_pair(section(raw, "=N1="), section(raw, "=N2="));
    let (disk_read_bps, disk_write_bps) = rate_pair(section(raw, "=D1="), section(raw, "=D2="));

    let latency_ms = section(raw, "=L=")
        .lines()
        .next()
        .and_then(|l| l.trim().parse::<u32>().ok())
        .unwrap_or(0);

    // /proc/loadavg: "0.12 0.34 0.56 1/234 5678" — only the first three
    // tokens are load averages; missing tokens stay 0.
    let mut load = section(raw, "=LA=")
        .split_whitespace()
        .take(3)
        .map(|v| v.parse::<f32>().unwrap_or(0.0));
    let loadavg_1 = load.next().unwrap_or(0.0);
    let loadavg_5 = load.next().unwrap_or(0.0);
    let loadavg_15 = load.next().unwrap_or(0.0);

    let uptime_secs = section(raw, "=UP=").trim().parse::<u64>().unwrap_or(0);
    let processes = section(raw, "=PC=").trim().parse::<u32>().unwrap_or(0);

    ServerInfo {
        os_pretty,
        kernel,
        hostname,
        cpu_model,
        cpu_cores,
        mem_total_bytes: mem_total,
        mem_used_bytes: mem_used,
        cpu_usage_pct: cpu_usage,
        mem_usage_pct: pct(mem_used, mem_total),
        disk_total_bytes: disk_total,
        disk_used_bytes: disk_used,
        disk_total_pct: pct(disk_used, disk_total),
        disk_max_dev,
        disk_max_mount,
        disk_max_size,
        disk_max_used,
        disk_max_pct,
        disk_read_bps,
        disk_write_bps,
        net_rx_bps,
        net_tx_bps,
        latency_ms,
        loadavg_1,
        loadavg_5,
        loadavg_15,
        swap_total_bytes: swap_total,
        swap_used_bytes: swap_used,
        uptime_secs,
        processes,
        stale: false,
    }
}

/// Per-second delta between two "a b" counter lines.
///
/// The script's two samples are exactly 1s apart (`sleep 1`), so the delta
/// IS the rate. Counters are monotonic per boot; a reset (interface flap,
/// device hot-remove) makes the second sample smaller — `saturating_sub`
/// yields 0 rather than a u64 underflow, which would surface as an absurd
/// multi-exabyte rate.
fn rate_pair(s1: &str, s2: &str) -> (u64, u64) {
    let parse = |s: &str| -> Option<(u64, u64)> {
        let v: Vec<&str> = s.split_whitespace().collect();
        if v.len() < 2 {
            return None;
        }
        Some((v[0].parse().ok()?, v[1].parse().ok()?))
    };
    let Some((a1, b1)) = parse(s1) else {
        return (0, 0);
    };
    let Some((a2, b2)) = parse(s2) else {
        return (0, 0);
    };
    (a2.saturating_sub(a1), b2.saturating_sub(b1))
}

/// Compute CPU busy % between two /proc/stat `cpu` aggregate lines. The
/// "busy" set is user + nice + system + irq + softirq + steal + iowait.
/// Returns 0.0 if either sample is malformed.
fn cpu_busy_pct(s1: &str, s2: &str) -> f32 {
    let parse = |s: &str| -> Option<(u64, u64)> {
        let v: Vec<&str> = s.split_whitespace().collect();
        if v.len() < 5 || v[0] != "cpu" {
            return None;
        }
        let nums: Vec<u64> = v[1..]
            .iter()
            .filter_map(|x| x.parse::<u64>().ok())
            .collect();
        if nums.len() < 4 {
            return None;
        }
        let total: u64 = nums.iter().sum();
        // idle = idle + iowait (indices 3, 4)
        let idle = nums.get(3).copied().unwrap_or(0) + nums.get(4).copied().unwrap_or(0);
        Some((total, idle))
    };
    let (t1, i1) = parse(s1).unwrap_or((0, 0));
    let (t2, i2) = parse(s2).unwrap_or((0, 0));
    let dt = t2.saturating_sub(t1);
    let di = i2.saturating_sub(i1);
    if dt == 0 {
        return 0.0;
    }
    100.0 * (1.0 - (di as f32 / dt as f32))
}

fn pct(used: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        100.0 * used as f32 / total as f32
    }
}

#[cfg(test)]
mod server_info_tests {
    use super::*;

    /// 主机名 / CPU 型号 / 负载 / 运行时长 / 进程数逐字段锁定：
    /// `/proc/loadavg` 的 1/5/15 三个值不能串位，`=PC=` 与 `=UP=` 也不能
    /// 被相邻段吞掉（section 以 `\n=` 切分，尾部换行是段边界）。
    #[test]
    fn identity_and_health_sections_parse() {
        let raw = "=OS=\nUbuntu 24.04 LTS\n\
                   =K=\n6.8.0-31-generic\n\
                   =HN=\nprod-web-01\n\
                   =CM=\nIntel(R) Xeon(R) CPU E5-2680 v4 @ 2.40GHz\n\
                   =C=\n16\n\
                   =LA=\n0.52 0.41 0.33 2/345 6789\n\
                   =UP=\n93784\n\
                   =PC=\n   183\n";
        let info = parse_server_info(raw);
        assert_eq!(info.hostname, "prod-web-01");
        assert_eq!(info.cpu_model, "Intel(R) Xeon(R) CPU E5-2680 v4 @ 2.40GHz");
        assert!((info.loadavg_1 - 0.52).abs() < 0.001);
        assert!((info.loadavg_5 - 0.41).abs() < 0.001);
        assert!((info.loadavg_15 - 0.33).abs() < 0.001);
        assert_eq!(info.uptime_secs, 93784);
        assert_eq!(info.processes, 183);
    }

    /// Swap 走 meminfo 主路径：used = SwapTotal − SwapFree。
    #[test]
    fn swap_from_meminfo() {
        let raw = "=M=\nMemTotal:         8192000 kB\n\
                   MemFree:          1164000 kB\n\
                   MemAvailable:     6000000 kB\n\
                   SwapTotal:        2097152 kB\n\
                   SwapFree:         1048576 kB\n";
        let info = parse_server_info(raw);
        assert_eq!(info.swap_total_bytes, 2097152 * 1024);
        assert_eq!(info.swap_used_bytes, 1048576 * 1024);
    }

    /// /proc 不可读时 `free -b` 的 `Swap:` 行（total used free）兜底；
    /// 这里 used 直接取第三列，不能误用 total − free 去推（free 的 free
    /// 列与 Mem 的 available 语义不同）。
    #[test]
    fn swap_from_free_fallback() {
        let raw = "=M=\n               total        used        free      shared  buff/cache   available\n\
                   Mem:     16266356000  4194304000  2097152000   268435456  8589934592  11534336000\n\
                   Swap:     2147483648  1073741824  1073741824\n";
        let info = parse_server_info(raw);
        assert_eq!(info.swap_total_bytes, 2147483648);
        assert_eq!(info.swap_used_bytes, 1073741824);
    }

    /// 缺段 / 老版本服务器 → 新字段归零，不 panic。
    #[test]
    fn missing_health_sections_are_zero() {
        let info = parse_server_info("=OS=\nLinux\n");
        assert_eq!(info.hostname, "");
        assert_eq!(info.cpu_model, "");
        assert_eq!(info.loadavg_1, 0.0);
        assert_eq!(info.loadavg_5, 0.0);
        assert_eq!(info.loadavg_15, 0.0);
        assert_eq!(info.swap_total_bytes, 0);
        assert_eq!(info.swap_used_bytes, 0);
        assert_eq!(info.uptime_secs, 0);
        assert_eq!(info.processes, 0);
    }

    /// /proc/meminfo is the primary source: kernel-generated English keys in
    /// kB — immune to the server's locale (zh_CN `free` prints `内存：`,
    /// which broke the old parser → 0 B / 0%). used = total − available.
    #[test]
    fn mem_usage_from_proc_meminfo() {
        let raw = "=OS=\nUbuntu 26.04.1 LTS\n\
                   =K=\n6.17.0-061700-generic\n\
                   =C=\n24\n\
                   =M=\nMemTotal:       15885113 kB\n\
                   MemFree:         2047152 kB\n\
                   MemAvailable:   11264000 kB\n\
                   Buffers:          488000 kB\n\
                   Cached:          8388608 kB\n\
                   SReclaimable:     200000 kB\n\
                   =DT=\n1000202043392 412345678901\n\
                   =DM=\n/dev/sda1 916G 384G 45% /\n\
                   =S1=\ncpu  10000 0 5000 80000 1000 0 500 0 0 0\n\
                   =S2=\ncpu  10100 0 5100 80700 1010 0 510 0 0 0\n";
        let info = parse_server_info(raw);
        assert_eq!(info.mem_total_bytes, 15885113 * 1024);
        assert_eq!(info.mem_used_bytes, (15885113 - 11264000) * 1024);
        assert!((info.mem_usage_pct - 29.09).abs() < 0.1);
    }

    /// Kernel < 3.14: no MemAvailable line → used = total − (MemFree +
    /// Buffers + Cached + SReclaimable), the htop/node_exporter estimate.
    #[test]
    fn mem_usage_meminfo_without_available_estimates() {
        let raw = "=M=\nMemTotal:         8192000 kB\n\
                   MemFree:          1164000 kB\n\
                   Buffers:           488000 kB\n\
                   Cached:           3417000 kB\n\
                   SReclaimable:      200000 kB\n";
        let info = parse_server_info(raw);
        assert_eq!(info.mem_total_bytes, 8192000 * 1024);
        assert_eq!(
            info.mem_used_bytes,
            (8192000 - 1164000 - 488000 - 3417000 - 200000) * 1024
        );
        assert!((info.mem_usage_pct - 35.68).abs() < 0.1);
    }

    /// free -b fallback (only when /proc/meminfo yields nothing): modern
    /// procps (≥ 3.3.10) header has an `available` column, so used =
    /// total − available, NOT the procps-derived `used` column.
    #[test]
    fn mem_usage_free_fallback_prefers_total_minus_available() {
        let raw = "=OS=\nDebian GNU/Linux 12 (bookworm)\n\
                   =K=\n6.1.0-18-amd64\n\
                   =C=\n8\n\
                   =M=\n               total        used        free      shared  buff/cache   available\n\
                   Mem:     16266356000  4194304000  2097152000   268435456  8589934592  11534336000\n\
                   Swap:     2147483648           0  2147483648\n\
                   =DT=\n1000202043392 412345678901\n\
                   =DM=\n/dev/sda1 916G 384G 45% /\n\
                   =S1=\ncpu  10000 0 5000 80000 1000 0 500 0 0 0\n\
                   =S2=\ncpu  10100 0 5100 80700 1010 0 510 0 0 0\n";
        let info = parse_server_info(raw);
        assert_eq!(info.mem_total_bytes, 16266356000);
        // total − available, not the 4194304000 `used` column
        assert_eq!(info.mem_used_bytes, 16266356000 - 11534336000);
        assert!((info.mem_usage_pct - 29.09).abs() < 0.1);
    }

    /// Legacy procps (< 3.3.10): 7 tokens on the Mem: line too (last is
    /// `cached`), but no `available` in the header — fall back to the
    /// corrected "-/+ buffers/cache:" row, not Mem:'s inflated used.
    #[test]
    fn mem_usage_legacy_uses_buffers_cache_row() {
        let raw =
            "=M=\n             total       used       free     shared    buffers     cached\n\
                   Mem:       8192000000 7000000000 1192000000          0  500000000 3500000000\n\
                   -/+ buffers/cache: 3000000000 5192000000\n\
                   Swap:      4095996000          0 4095996000\n";
        let info = parse_server_info(raw);
        assert_eq!(info.mem_total_bytes, 8192000000);
        assert_eq!(info.mem_used_bytes, 3000000000);
        assert!((info.mem_usage_pct - 36.62).abs() < 0.1);
    }

    /// Missing/garbage sections degrade to zeros instead of panicking.
    #[test]
    fn mem_usage_missing_section_is_zero() {
        let info = parse_server_info("=OS=\nLinux\n=M=\ngarbage\n");
        assert_eq!(info.mem_total_bytes, 0);
        assert_eq!(info.mem_used_bytes, 0);
        assert_eq!(info.mem_usage_pct, 0.0);
    }

    /// 两个采样点相隔 1 秒，差值即速率。这里锁住「N1/N2、D1/D2 的
    /// rx/tx、read/write 列没有串位」——awk 里 $2/$10、$6/$10 的列号是
    /// /proc/net/dev 与 /proc/diskstats 的隐式契约，改错列号不会报错，
    /// 只会让速率变成另一个计数器的差值。
    #[test]
    fn rate_pairs_map_rx_tx_and_read_write() {
        // N: 第一列 rx、第二列 tx；D: 第一列 read、第二列 written。
        let raw = "=N1=\n1000 500\n=D1=\n2000 800\n=N2=\n3000 1200\n=D2=\n20000 8000\n";
        let info = parse_server_info(raw);
        assert_eq!(info.net_rx_bps, 2000, "rx 差值错位");
        assert_eq!(info.net_tx_bps, 700, "tx 差值错位");
        assert_eq!(info.disk_read_bps, 18000, "read 差值错位");
        assert_eq!(info.disk_write_bps, 7200, "write 差值错位");
    }

    /// 计数器归零（网卡重置 / 设备热拔）时第二个样本更小。saturating_sub
    /// 必须把它读成 0 而不是 u64 下溢 —— 下溢会渲染出每秒数百 EB 的
    /// 速率，比显示 0 难查得多。
    #[test]
    fn rate_pairs_saturate_on_counter_reset() {
        let raw = "=N1=\n5000 9000\n=N2=\n100 200\n";
        let info = parse_server_info(raw);
        assert_eq!(info.net_rx_bps, 0, "计数器回绕产生了下溢速率");
        assert_eq!(info.net_tx_bps, 0);
    }

    /// 缺段 / 垃圾段 → 0，不 panic。
    #[test]
    fn rate_pairs_missing_sections_are_zero() {
        let info = parse_server_info("=N1=\ngarbage\n=N2=\nnot numbers\n");
        assert_eq!(info.net_rx_bps, 0);
        assert_eq!(info.net_tx_bps, 0);
        assert_eq!(info.disk_read_bps, 0);
        assert_eq!(info.disk_write_bps, 0);
    }

    /// 延迟：正常毫秒数透传；非数字（受限 shell 输出了空行或报错）归零。
    #[test]
    fn latency_parses_and_degrades_to_zero() {
        let ok = parse_server_info("=L=\n3\n");
        assert_eq!(ok.latency_ms, 3);
        let bad = parse_server_info("=L=\n\n");
        assert_eq!(bad.latency_ms, 0);
        let garbage = parse_server_info("=L=\n/dev/tcp: not found\n");
        assert_eq!(garbage.latency_ms, 0);
    }

    /// `Session not found` 必须走「会话已关闭」分支，不能落到「通道打不开」
    /// 那句——后者会让用户去点「重新连接」，而这个错误重连永远好不了。
    /// 注意 exec_once 会给错误加 `Open exec channel failed: ` 前缀，所以
    /// 真实到达的字符串两者同时含，分流顺序（先判 Session not found）是
    /// 这条测试真正锁住的东西。
    #[test]
    fn session_not_found_takes_the_session_closed_branch() {
        let msg = format_server_info_error("Open exec channel failed: Session not found");
        assert!(
            msg.contains("会话已关闭"),
            "Session not found 应归为会话已关闭，实际: {msg}"
        );
        assert!(
            !msg.contains("不允许额外会话通道"),
            "不得误判为通道限制，实际: {msg}"
        );
    }

    /// 通道打不开（传输层已死 / MaxSessions=1）保留原文案与底层错误。
    #[test]
    fn channel_open_failure_keeps_the_channel_hint() {
        let msg = format_server_info_error("Open exec channel failed: Channel send error");
        assert!(msg.contains("不允许额外会话通道"), "实际: {msg}");
        assert!(msg.contains("Channel send error"), "应保留底层错误: {msg}");
    }

    /// 其他错误原样透出，不编造解释。
    #[test]
    fn unrelated_errors_pass_through_unchanged() {
        let raw = "some unexpected failure";
        assert_eq!(format_server_info_error(raw), raw);
    }
}

#[cfg(test)]
mod secret_path_tests {
    use super::*;

    /// The ZMODEM read/write commands must refuse the app's own secret area
    /// and ~/.ssh. `is_secret_path` is the shared gate; these tests pin the
    /// two cases a regression would break: a file that exists on disk inside
    /// the config dir, and one that doesn't exist yet (the walk-up path).
    #[test]
    fn rejects_existing_file_inside_config_myshell() {
        let dir = paths::config_dir().expect("config dir exists on CI/desktop");
        std::fs::create_dir_all(dir.join("myshell")).expect("create myshell dir");
        let f = dir.join("myshell").join("is_secret_path_test.probe");
        std::fs::write(&f, b"x").expect("write probe file");
        let target = std::fs::canonicalize(&f).expect("canonicalize probe");
        let hit = is_secret_path(&target);
        let _ = std::fs::remove_file(&f);
        assert!(hit, "existing file inside <config>/myshell must be denied");
    }

    #[test]
    fn rejects_not_yet_created_file_inside_config_myshell() {
        // Use a plausible config dir path with a suffix that cannot exist,
        // so canonicalize fails all the way up to the config root — this
        // exercises the walk-up branch without touching real secret files.
        let dir = paths::config_dir().expect("config dir");
        let f = dir.join("myshell").join("no_such_dir_9f2c").join("f.bin");
        assert!(
            is_secret_path(&f),
            "not-yet-created file inside <config>/myshell must be denied"
        );
    }

    #[test]
    fn allows_file_outside_secret_dirs() {
        let tmp = std::env::temp_dir().join("myshell_is_secret_path_ok_test");
        std::fs::create_dir_all(&tmp).expect("mk tmp");
        let f = tmp.join("probe.txt");
        std::fs::write(&f, b"x").expect("write probe");
        let target = std::fs::canonicalize(&f).expect("canonicalize");
        let ok = !is_secret_path(&target);
        let _ = std::fs::remove_file(&f);
        let _ = std::fs::remove_dir(&tmp);
        assert!(ok, "ordinary temp file must not be denied");
    }
}

#[cfg(test)]
mod port_file_tests {
    use super::*;

    /// 端口文件必须整体可见：读者要么看到旧内容、要么看到新内容，绝不能看到
    /// 写了一半的片段（非原子写的经典后果 —— 读方看到截断内容就可能把
    /// 「token 行缺失」误判成「文件损坏」进而删掉活实例的发现文件）。
    /// 本测试锁住「发布后读到的永远是完整的两行」这一不变量。
    #[test]
    fn port_file_is_published_atomically() {
        let dir = std::env::temp_dir().join("myshell_port_file_publish_test");
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("gui-ipc-port");

        publish_port_file(&f, 50815, "token-a").expect("publish");
        let content = std::fs::read_to_string(&f).expect("read back");
        assert_eq!(content, "50815\ntoken-a");

        // 再次发布必须整体替换，且不留任何临时文件。
        publish_port_file(&f, 40234, "token-b").expect("republish");
        let content = std::fs::read_to_string(&f).expect("read back");
        assert_eq!(content, "40234\ntoken-b");

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("gui-ipc-port.tmp-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "原子发布不得留下临时文件，实际残留: {:?}",
            leftovers
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ============ SFTP Commands ============

#[tauri::command]
async fn sftp_list_dir(
    session_id: String,
    path: String,
    state: State<'_, AppState>,
) -> Result<Vec<FileEntry>, String> {
    sftp::list_dir(&state, &session_id, &path).await
}

#[tauri::command]
async fn sftp_mkdir(
    session_id: String,
    path: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    sftp::create_dir(&state, &session_id, &path).await
}

#[tauri::command]
async fn sftp_remove(
    session_id: String,
    path: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    sftp::remove(&state, &session_id, &path).await
}

#[tauri::command]
async fn sftp_rename(
    session_id: String,
    old_path: String,
    new_path: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    sftp::rename(&state, &session_id, &old_path, &new_path).await
}

/// Batch-upload local files into the remote dir. Progress streams via
/// `sftp_transfer_progress`; completion (with per-file errors) via
/// `sftp_transfer_done`. See `sftp::upload`.
#[tauri::command]
async fn sftp_upload(
    session_id: String,
    local_paths: Vec<String>,
    remote_dest_dir: String,
    request_id: String,
    state: State<'_, AppState>,
    window: tauri::WebviewWindow,
    resume: Option<bool>,
    resume_fallback: Option<String>,
    speed_limit_kbps: Option<u64>,
) -> Result<(), String> {
    let sink = WindowSink(window);
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    state
        .transfer_cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(request_id.clone(), cancel.clone());
    let result = sftp::upload(
        &state,
        &session_id,
        local_paths,
        &remote_dest_dir,
        &request_id,
        &sink,
        cancel,
        resume.unwrap_or(false),
        sftp::ResumeFallback::from_str(resume_fallback.as_deref())?,
        speed_limit_kbps,
    )
    .await;
    state
        .transfer_cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&request_id);
    result
}

/// 拖拽上传前的只读预检：目标目录是否可用、批次内有无重名目录、远端有无
/// 同名目录。不做任何写入，也不登记取消表。见 `sftp::check_dir_conflicts`。
#[tauri::command]
async fn sftp_check_dir_conflicts(
    session_id: String,
    local_paths: Vec<String>,
    remote_dest_dir: String,
    state: State<'_, AppState>,
) -> Result<sftp::ConflictReport, String> {
    sftp::check_dir_conflicts(&state, &session_id, &local_paths, &remote_dest_dir).await
}

/// 探测服务端的上传能力（SFTP 子系统 / lrzsz / 包管理器），结果按 session 缓存。
/// 拖拽上传据此选择通道；两条路都不可用时返回带安装命令的提示。
/// 见 `ssh::probe_upload_capabilities`。
#[tauri::command]
async fn probe_upload_capabilities(
    session_id: String,
    state: State<'_, AppState>,
) -> Result<ssh::UploadCapabilities, String> {
    // 命中缓存直接返回：探测要开一次子系统 + 一次 exec 往返，不该每次拖拽都跑。
    if let Some(cached) = state
        .upload_caps
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session_id)
        .cloned()
    {
        return Ok(cached);
    }
    let caps = ssh::probe_upload_capabilities(&state, &session_id).await;
    state
        .upload_caps
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session_id, caps.clone());
    Ok(caps)
}

/// Batch-download remote files/folders into a local dir. Folders are expanded
/// recursively; files transfer on `concurrency` parallel workers (clamped
/// 1..=16). Same event contract as `sftp_upload`. See `sftp::download`.
#[tauri::command]
async fn sftp_download(
    session_id: String,
    remote_paths: Vec<String>,
    local_dest_dir: String,
    request_id: String,
    concurrency: Option<usize>,
    state: State<'_, AppState>,
    window: tauri::WebviewWindow,
    resume: Option<bool>,
    resume_fallback: Option<String>,
    speed_limit_kbps: Option<u64>,
) -> Result<(), String> {
    let sink = Arc::new(WindowSink(window));
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    state
        .transfer_cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(request_id.clone(), cancel.clone());
    let result = sftp::download(
        &state,
        &session_id,
        remote_paths,
        &local_dest_dir,
        &request_id,
        concurrency.unwrap_or(3),
        sink,
        cancel,
        resume.unwrap_or(false),
        sftp::ResumeFallback::from_str(resume_fallback.as_deref())?,
        speed_limit_kbps,
    )
    .await;
    state
        .transfer_cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&request_id);
    result
}

/// Cancel an in-flight SFTP transfer by request_id. Sets the atomic flag that
/// the download/upload chunk loop checks between 32 KB reads.
#[tauri::command]
async fn sftp_cancel_transfer(
    request_id: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    let cancels = state
        .transfer_cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match cancels.get(&request_id) {
        Some(flag) => {
            flag.store(true, Ordering::Relaxed);
            Ok(())
        }
        None => Err("传输不存在或已结束".to_string()),
    }
}

// ============ FTP Commands ============
//
// FTP sessions live in `AppState::ftp_sessions`, keyed by a fresh UUID that
// the frontend treats as a Tab ID. The frontend's SftpPanel reuses the same
// surface by passing `source: "ftp"`.

#[tauri::command]
async fn ftp_connect(
    mut config: ConnectionConfig,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let port = if config.port == 0 { 21 } else { config.port };
    log::info!(
        "[ftp] connect requested: {}@{}:{} (tls={}, passive={}, proxy={})",
        config.username,
        config.host,
        port,
        config.ftp_tls,
        config.ftp_passive,
        config.proxy_type
    );
    // Resolve password from keyring here (same pattern as ssh_connect).
    if config.password.is_none() {
        let key = require_dek(&state)?;
        config.password = secrets::get_password(&config.id, &key)?.map(|p| p.to_string());
    }
    if config.proxy_type != "none" && config.proxy_password.is_none() {
        let key = require_dek(&state)?;
        config.proxy_password =
            secrets::get_proxy_password(&config.id, &key)?.map(|p| p.to_string());
    }
    let target = format!(
        "{}@{}:{}",
        redact::user(&config.username),
        redact::host(&config.host),
        port
    );
    let result = ftp::connect(&config).await;
    match &result {
        Ok(_) => log::info!("[ftp] connected to {}", target),
        Err(e) => log::error!("[ftp] connect failed for {}: {}", target, e),
    }
    let session = result?;
    let id = uuid::Uuid::new_v4().to_string();
    {
        let mut sessions = state.ftp_sessions.lock().map_err(|e| e.to_string())?;
        sessions.insert(id.clone(), session);
    }
    Ok(id)
}

#[tauri::command]
async fn ftp_list_dir(
    session_id: String,
    path: String,
    state: State<'_, AppState>,
) -> Result<Vec<FileEntry>, String> {
    let mut session = take_ftp_session(&state, &session_id)?;
    let result = ftp::list_dir(&mut session, &path).await;
    return_ftp_session(&state, &session_id, session)?;
    result
}

#[tauri::command]
async fn ftp_mkdir(
    session_id: String,
    path: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut session = take_ftp_session(&state, &session_id)?;
    let result = ftp::mkdir(&mut session, &path).await;
    return_ftp_session(&state, &session_id, session)?;
    result
}

#[tauri::command]
async fn ftp_remove(
    session_id: String,
    path: String,
    is_dir: bool,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut session = take_ftp_session(&state, &session_id)?;
    let result = ftp::remove(&mut session, &path, is_dir).await;
    return_ftp_session(&state, &session_id, session)?;
    result
}

#[tauri::command]
async fn ftp_rename(
    session_id: String,
    old_path: String,
    new_path: String,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let mut session = take_ftp_session(&state, &session_id)?;
    let result = ftp::rename(&mut session, &old_path, &new_path).await;
    return_ftp_session(&state, &session_id, session)?;
    result
}

#[tauri::command]
async fn ftp_disconnect(session_id: String, state: State<'_, AppState>) -> Result<(), String> {
    let mut session = {
        let mut sessions = state.ftp_sessions.lock().map_err(|e| e.to_string())?;
        sessions
            .remove(&session_id)
            .ok_or_else(|| "FTP session not found".to_string())?
    };
    ftp::disconnect(&mut session).await
}

/// Batch-upload local files to the FTP/FTPS server. Emits the SAME
/// `sftp_transfer_progress` / `sftp_transfer_done` events as SFTP so the
/// frontend overlay works unchanged. Runs sequentially (FTP has one control
/// connection — parallel data commands are protocol-illegal).
#[tauri::command]
async fn ftp_upload(
    session_id: String,
    local_paths: Vec<String>,
    remote_dest_dir: String,
    request_id: String,
    state: State<'_, AppState>,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    let sink = Arc::new(WindowSink(window));
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    state
        .transfer_cancels
        .lock()
        .unwrap()
        .insert(request_id.clone(), cancel.clone());
    let result = ftp::upload(
        &state,
        &session_id,
        local_paths,
        &remote_dest_dir,
        &request_id,
        sink,
        cancel,
    )
    .await;
    state
        .transfer_cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&request_id);
    result
}

/// Batch-download remote files/folders from the FTP/FTPS server. Folders are
/// expanded recursively; local targets go through the same path-safety checks
/// as SFTP downloads. `concurrency` is accepted for API parity with SFTP but
/// ignored — FTP forbids parallel data connections.
#[tauri::command]
async fn ftp_download(
    session_id: String,
    remote_paths: Vec<String>,
    local_dest_dir: String,
    request_id: String,
    concurrency: Option<usize>,
    state: State<'_, AppState>,
    window: tauri::WebviewWindow,
) -> Result<(), String> {
    let sink = Arc::new(WindowSink(window));
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    state
        .transfer_cancels
        .lock()
        .unwrap()
        .insert(request_id.clone(), cancel.clone());
    let result = ftp::download(
        &state,
        &session_id,
        remote_paths,
        &local_dest_dir,
        &request_id,
        concurrency.unwrap_or(1),
        sink,
        cancel,
    )
    .await;
    state
        .transfer_cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&request_id);
    result
}

/// Cancel an in-flight FTP transfer — same cancel table as SFTP transfers.
#[tauri::command]
async fn ftp_cancel_transfer(request_id: String, state: State<'_, AppState>) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    let cancels = state
        .transfer_cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match cancels.get(&request_id) {
        Some(flag) => {
            flag.store(true, Ordering::Relaxed);
            Ok(())
        }
        None => Err("传输不存在或已结束".to_string()),
    }
}

/// Borrow the FTP session out of state for the duration of a single operation.
/// The session is moved back into the map when the operation completes —
/// `AsyncFtpStream` does not impl `Clone`, so we can't hold a shared ref.
fn take_ftp_session(
    state: &State<'_, AppState>,
    session_id: &str,
) -> Result<ftp::FtpSession, String> {
    let mut sessions = state.ftp_sessions.lock().map_err(|e| e.to_string())?;
    sessions
        .remove(session_id)
        .ok_or_else(|| "FTP session not found".to_string())
}

/// Put the session back. The transfer/op helpers ALWAYS return the session —
/// an earlier `contains_key` guard here made the re-insert unreachable (take
/// had already removed the slot), so every second FTP operation failed with
/// "FTP session not found". If the user disconnected concurrently, dropping
/// the returned session is fine — its Drop closes the control channel.
fn return_ftp_session(
    state: &State<'_, AppState>,
    session_id: &str,
    session: ftp::FtpSession,
) -> Result<(), String> {
    let mut sessions = state.ftp_sessions.lock().map_err(|e| e.to_string())?;
    sessions.insert(session_id.to_string(), session);
    Ok(())
}

// ============ ZMODEM File IO Commands ============
//
// The frontend drives the protocol via zmodem.js; Rust just provides
// streaming file IO so we don't pull GBs into the JS heap. Each transfer
// is tracked by a UUID; reads are random-access (zmodem.js requests by
// offset during resume), writes are sequential append (zmodem.js guarantees
// ordered ZDATA delivery).

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ZmodemReadOpenResult {
    id: String,
    size: u64,
    mtime: i64,
}

/// Open a local file for ZMODEM upload (rz). Returns a transfer ID + size
/// that the frontend feeds into zmodem.js's offer.
///
/// Security: errors are intentionally generic — we never echo the path or
/// the OS error string back to the frontend, so this command can't be used
/// as a file-existence oracle. Path must be NUL-free and ≤ 4096 bytes to
/// block PATH-truncation tricks.
#[tauri::command]
fn rz_open_read(path: String, state: State<'_, AppState>) -> Result<ZmodemReadOpenResult, String> {
    // (1) Vault must be unlocked — rz transfers are user-initiated, and this
    //     keeps the read primitive unavailable to a compromised webview while
    //     the vault is locked (same posture as `read_file_base64`).
    require_dek(&state)?;
    if path.bytes().any(|b| b == 0) || path.len() > 4096 {
        return Err("无效路径".to_string());
    }
    // (2) Never serve the app's own secrets (vault bundle, IPC token file,
    //     DB) or the user's ~/.ssh, whatever the caller names the file.
    //     Uniform error so this cannot double as an existence oracle.
    if let Ok(target) = std::fs::canonicalize(&path) {
        if is_secret_path(&target) {
            return Err("无法读取文件".to_string());
        }
    }
    let meta = std::fs::metadata(&path).map_err(|_| "无法读取文件".to_string())?;
    if !meta.is_file() {
        return Err("无法读取文件".to_string());
    }
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let file = std::fs::File::open(&path).map_err(|_| "无法读取文件".to_string())?;
    let id = uuid::Uuid::new_v4().to_string();
    {
        let mut files = state.zmodem_files.lock().map_err(|e| e.to_string())?;
        files.insert(
            id.clone(),
            ZmodemFileHandle {
                kind: ZmodemFileKind::Read,
                path,
                reader: Some(file),
                writer: None,
                size,
            },
        );
    }
    Ok(ZmodemReadOpenResult { id, size, mtime })
}

/// Read up to `len` bytes starting at `offset` from a previously opened
/// rz transfer. Returns an empty Vec at EOF.
#[tauri::command]
fn rz_read_chunk(
    id: String,
    offset: u64,
    len: u32,
    state: State<'_, AppState>,
) -> Result<Vec<u8>, String> {
    use std::io::{Read, Seek, SeekFrom};
    // Vault must still be unlocked — an open handle must not outlive the
    // locked state (a compromised webview could park a handle, lock never
    // happens, read at leisure). Same posture as `rz_open_read`.
    require_dek(&state)?;
    let mut files = state.zmodem_files.lock().map_err(|e| e.to_string())?;
    let handle = files
        .get_mut(&id)
        .ok_or_else(|| "Unknown zmodem transfer id".to_string())?;
    if handle.kind != ZmodemFileKind::Read {
        return Err("Not a read handle".to_string());
    }
    let file = handle.reader.as_mut().ok_or("File closed")?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("seek: {}", e))?;
    // Cap the caller-supplied length. This allocates (and then zero-fills) a
    // buffer of exactly `len` bytes BEFORE reading, and `len` is a u32 from
    // the webview — so a single invoke could ask for a 4 GiB allocation, on the
    // MAIN THREAD (this is a sync `#[tauri::command]`), and take the app down.
    // The symmetric write command already carries an explicit 16 MiB cap with
    // an "anything bigger is abuse" rationale; the read path simply lacked
    // one. The frontend currently asks for 64 KiB, so this only ever rejects
    // abuse.
    const MAX_READ_BYTES: usize = 16 * 1024 * 1024;
    if len as usize > MAX_READ_BYTES {
        return Err(format!(
            "单次读取长度过大（最大 {} MB）",
            MAX_READ_BYTES / (1024 * 1024)
        ));
    }
    let mut buf = vec![0u8; len as usize];
    let n = file.read(&mut buf).map_err(|e| format!("read: {}", e))?;
    buf.truncate(n);
    Ok(buf)
}

/// Close and drop a read handle. Safe to call multiple times.
#[tauri::command]
fn rz_close(id: String, state: State<'_, AppState>) -> Result<(), String> {
    let mut files = state.zmodem_files.lock().map_err(|e| e.to_string())?;
    files.remove(&id);
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ZmodemWriteOpenResult {
    id: String,
    existing_size: u64,
}

/// Open (or reuse) a file for ZMODEM download (sz). Returns the transfer
/// ID and the current file size (0 if new) so the frontend can negotiate
/// resume via ZRPOS if it wants.
///
/// Security: this is the highest-risk IPC primitive in the app — it can
/// create or overwrite files at arbitrary paths. Mitigations:
///   1. Reject NUL bytes and over-long paths (block PATH-truncation).
///   2. Reject paths inside system-critical locations (Windows boot/startup
///      dirs, `/etc`, `/usr`, `/boot` on Unix). The frontend is expected to
///      have called a save dialog, but defense-in-depth applies.
///   3. Refuse to follow symlinks at the leaf — the destination could
///      point anywhere, and a save dialog return is no guarantee against
///      pre-planted links.
///   4. Cap pre-existing size at 4 GiB; anything bigger is suspicious and
///      would let a malicious offer exhaust disk.
///   5. Uniform error strings — no path or OS-error echo, so this can't
///      serve as a write-target oracle.
#[tauri::command]
fn sz_open_write(
    path: String,
    state: State<'_, AppState>,
) -> Result<ZmodemWriteOpenResult, String> {
    // (0) Vault must be unlocked — same posture as the read side.
    require_dek(&state)?;
    if path.bytes().any(|b| b == 0) || path.len() > 4096 {
        return Err("无效路径".to_string());
    }
    // (0b) Never let a sz offer clobber the app's own secrets (vault bundle,
    //      IPC token file, DB) or ~/.ssh. Defense-in-depth on top of the
    //      system-dir blacklist; uniform error, no existence oracle.
    if let Ok(target) = std::fs::canonicalize(&path) {
        if is_secret_path(&target) {
            return Err("目标路径受保护".to_string());
        }
    } else if is_secret_path(&std::path::Path::new(&path)) {
        // Path doesn't exist yet (the common case for a new download):
        // is_secret_path walks up to the deepest existing ancestor, so a
        // not-yet-created file inside <config>/myshell or ~/.ssh is caught.
        return Err("目标路径受保护".to_string());
    }
    if is_protected_write_path(&path) {
        return Err("目标路径受保护".to_string());
    }
    // Reject if the leaf itself is a symlink. We can't fully prevent
    // directory-component symlinks without canonicalize (which itself
    // follows links), but the dialog flow normally lands on real paths.
    if std::fs::symlink_metadata(&path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err("目标路径受保护".to_string());
    }
    let existing_size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    const MAX_EXISTING_BYTES: u64 = 4 * 1024 * 1024 * 1024;
    if existing_size > MAX_EXISTING_BYTES {
        return Err("目标文件过大".to_string());
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(&path)
        .map_err(|_| "无法写入文件".to_string())?;
    let id = uuid::Uuid::new_v4().to_string();
    {
        let mut files = state.zmodem_files.lock().map_err(|e| e.to_string())?;
        files.insert(
            id.clone(),
            ZmodemFileHandle {
                kind: ZmodemFileKind::Write,
                path,
                reader: None,
                writer: Some(file),
                size: 0,
            },
        );
    }
    Ok(ZmodemWriteOpenResult { id, existing_size })
}

/// Write a chunk at `offset`. Supports resume — caller may pass a
/// non-zero offset to seek before writing, or pass the running append
/// offset for normal sequential transfers. The handle must have been
/// opened via `sz_open_write`.
///
/// Security: single-chunk cap is 16 MiB (ZMODEM frame payloads are
/// normally 1 KB; anything bigger is abuse). Cumulative size per handle
/// is capped at 8 GiB to prevent disk-exhaustion via a long-running
/// malicious transfer.
#[tauri::command]
fn sz_write_chunk(
    id: String,
    offset: u64,
    bytes: Vec<u8>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    use std::io::{Seek, SeekFrom, Write};
    const MAX_CHUNK_BYTES: usize = 16 * 1024 * 1024;
    const MAX_TOTAL_BYTES: u64 = 8 * 1024 * 1024 * 1024;
    // Vault must still be unlocked — mirrors `rz_read_chunk`. An open write
    // handle must not outlive the locked state.
    require_dek(&state)?;
    if bytes.len() > MAX_CHUNK_BYTES {
        return Err("数据块过大".to_string());
    }
    let end = offset
        .checked_add(bytes.len() as u64)
        .ok_or("offset 溢出")?;
    if end > MAX_TOTAL_BYTES {
        return Err("超过最大文件大小".to_string());
    }
    let mut files = state.zmodem_files.lock().map_err(|e| e.to_string())?;
    let handle = files
        .get_mut(&id)
        .ok_or_else(|| "Unknown zmodem transfer id".to_string())?;
    if handle.kind != ZmodemFileKind::Write {
        return Err("Not a write handle".to_string());
    }
    let file = handle.writer.as_mut().ok_or("File closed")?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|_| "写入失败".to_string())?;
    file.write_all(&bytes).map_err(|_| "写入失败".to_string())?;
    if end > handle.size {
        handle.size = end;
    }
    Ok(())
}

/// Close and flush a write handle.
#[tauri::command]
fn sz_close(id: String, state: State<'_, AppState>) -> Result<(), String> {
    let mut files = state.zmodem_files.lock().map_err(|e| e.to_string())?;
    files.remove(&id);
    Ok(())
}

// ============ MCP Server Management ============

/// Get the absolute path to myshell-mcp.exe.
#[tauri::command]
fn mcp_get_binary_path() -> Result<String, String> {
    mcp_tools::mcp_binary_path()
}

/// Detect installed AI tools and whether they have myshell configured.
#[tauri::command]
fn mcp_detect_tools() -> Vec<mcp_tools::AiToolInfo> {
    mcp_tools::mcp_detect_tools()
}

/// Write myshell MCP config to a specific tool. Returns true if written, false if already configured.
#[tauri::command]
fn mcp_write_config(tool_id: String) -> Result<bool, String> {
    let binary_path = mcp_tools::mcp_binary_path()?;
    mcp_tools::mcp_write_config(&tool_id, &binary_path)
}

/// Remove myshell from a tool's MCP config.
#[tauri::command]
fn mcp_remove_config(tool_id: String) -> Result<(), String> {
    mcp_tools::mcp_remove_config(&tool_id)
}

// ============ Main ============

#[cfg_attr(mobile, tauri::mobile_entry_point)]
/// In release builds, redirect CRT file descriptor 2 (stderr) to a daily
/// log file under `<config_dir>/myshell/logs/`. All `eprintln!` calls then
/// land on disk instead of disappearing into the void of the windows
/// subsystem. Old logs (>7 days) are pruned on each launch.
///
/// The CRT functions `_open_osfhandle` + `_dup2` are MSVC-specific; we
/// extern them under the "system" ABI (cdecl on x64). The OpenOptions
/// handle is `mem::forget`'d so the OS file descriptor stays alive for
/// the process lifetime.
#[cfg(all(not(debug_assertions), windows))]
fn setup_file_logging() {
    use std::mem;
    use std::os::windows::io::AsRawHandle;

    extern "system" {
        fn _open_osfhandle(osfhandle: isize, flags: i32) -> i32;
        fn _dup2(fd1: i32, fd2: i32) -> i32;
        fn _close(fd: i32) -> i32;
    }

    let mut log_dir = paths::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("myshell")
        .join("logs");
    if let Err(e) = std::fs::create_dir_all(&log_dir) {
        // Last-resort: fall back to a logs dir next to the exe.
        log_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.join("logs")))
            .unwrap_or_else(|| std::path::PathBuf::from("logs"));
        let _ = std::fs::create_dir_all(&log_dir);
        eprintln!("[startup] failed to create log dir, fallback: {}", e);
    }

    // Prune logs older than 7 days. Best-effort — ignore errors. Count is
    // surfaced in the startup banner below (emitted after dup2 so it lands
    // in the freshly opened daily file, not the pre-redirect stderr).
    let mut pruned = 0u32;
    if let Ok(entries) = std::fs::read_dir(&log_dir) {
        let cutoff =
            std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 60 * 24 * 7);
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if let Ok(mt) = meta.modified() {
                    if mt < cutoff
                        && entry.path().extension().and_then(|e| e.to_str()) == Some("log")
                    {
                        if std::fs::remove_file(entry.path()).is_ok() {
                            pruned += 1;
                        }
                    }
                }
            }
        }
    }

    // Daily file so a long-running session doesn't bloat a single file.
    let date = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / 86400)
        .unwrap_or(0);
    let log_path = log_dir.join(format!("myshell-{}.log", date));

    let file = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        Ok(f) => f,
        Err(_) => return,
    };

    let raw = file.as_raw_handle() as isize;
    // _O_APPEND = 0x4000 on Windows MSVC.
    let osf = unsafe { _open_osfhandle(raw, 0x4000) };
    if osf == -1 {
        return;
    }
    // dup2 onto fd 2 (stderr). Subsequent eprintln! writes go here.
    unsafe {
        if _dup2(osf, 2) == 0 {
            // Don't close `osf` — _dup2 makes fd 2 share the same handle.
            // The File wrapper would close on drop; leak it instead.
            mem::forget(file);
        } else {
            _close(osf);
        }
    }

    log::info!(
        "[startup] === MyShell starting === (log retention 7d, pruned {} old log file(s))",
        pruned
    );
}

/// Unix release builds: no stderr redirection. The Windows version uses
/// MSVC CRT symbols (`_open_osfhandle` / `_dup2` / `as_raw_handle`) that
/// don't exist on Linux, so on Unix we simply leave stderr attached to the
/// parent process (the desktop launcher / shell). The log-directory
/// creation and 7-day pruning logic from the Windows path are intentionally
/// NOT duplicated here yet — Linux logging support is deferred until a
/// later release; for now the priority is producing a working .deb.
#[cfg(all(not(debug_assertions), unix))]
fn setup_file_logging() {}

/// Debug builds don't redirect stderr (neither Windows nor Unix) — keep
/// `eprintln!` visible in the console for development.
#[cfg(debug_assertions)]
fn setup_file_logging() {}

/// Set a stable Windows AppUserModelID for the process. Without it the
/// taskbar groups the window by executable path, which — especially right
/// after an update or from a fresh install — surfaces the generic Windows
/// icon in the taskbar even though the .exe's own icon resource is correct
/// (so Explorer shows the right icon but the taskbar doesn't). Must be set
/// before any window is created. Best-effort: a failure just leaves the
/// default path-based identity (still works, may show a generic/cached icon).
#[cfg(windows)]
fn set_windows_app_user_model_id() {
    use std::os::windows::ffi::OsStrExt;

    // Inline FFI to shell32!SetCurrentProcessExplicitAppUserModelID. Declared
    // directly (not via the `winapi` crate) to avoid adding a feature gate;
    // shell32 is already linked transitively. HRESULT is a typed i32.
    #[link(name = "shell32")]
    extern "system" {
        fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
    }

    // Matches `identifier` in tauri.conf.json — a stable reverse-DNS id.
    let app_id: Vec<u16> = std::ffi::OsStr::new("com.myshell.client")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `app_id` is a valid NUL-terminated UTF-16 buffer owned by this
    // scope; the pointer does not outlive the call.
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(app_id.as_ptr());
    }
}

#[cfg(not(windows))]
fn set_windows_app_user_model_id() {}

// ============ Single-instance guard ============
//
// Set once the app starts exiting, so the IPC port-file watchdog stops
// re-publishing the file while ExitRequested deletes it. Otherwise the
// watchdog can win the race and leave a stale port behind that outlives the
// process.
static GUI_SHUTTING_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

//
// Detect a running MyShell GUI at startup, before any window/DB work. If one
// is found, pop a native dialog: [是] restart (kill the old instance, keep
// starting this one) / [否] quit (leave the old instance alone, exit now).
//
// Detection uses a Global named mutex (CreateMutexW). The OS releases it when
// the owning process dies — crash, TerminateProcess, anything — so there is
// no stale-lock problem (unlike the gui-ipc-port file, which survives
// crashes). The `Global\` prefix makes the check span all sessions/users on
// the machine, matching single-instance semantics.
//
// Non-Windows: no-op, startup always proceeds (same convention as
// confirm_dangerous_operation in myshell-mcp.rs).

/// Try to become the only MyShell GUI instance.
/// - Ok(true): we hold the mutex — proceed with startup.
/// - Ok(false): another instance exists and the user chose "quit" — return
///   from run() immediately.
/// - Err: the user chose "restart" but the old instance refused to die —
///   surfaced by the caller as a startup failure.
#[cfg(windows)]
fn acquire_single_instance_lock() -> Result<bool, String> {
    use std::os::windows::ffi::OsStrExt;
    use winapi::shared::winerror::ERROR_ALREADY_EXISTS;
    use winapi::um::errhandlingapi::GetLastError;
    use winapi::um::synchapi::{CreateMutexW, WaitForSingleObject};
    use winapi::um::winbase::{WAIT_ABANDONED, WAIT_OBJECT_0};
    use winapi::um::winuser::{MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_SYSTEMMODAL};

    const MUTEX_NAME: &str = "Global\\MyShellSingleInstanceMutex";

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    // Block on the mutex for up to `secs`, polling in 500ms slices so we can
    // log progress and respect the deadline. WAIT_ABANDONED counts as
    // acquired: it means the previous owner died without releasing — exactly
    // the "old instance exited" transition we are waiting for.
    unsafe fn wait_mutex_free(mutex: winapi::um::winnt::HANDLE, secs: u64) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        loop {
            let r = WaitForSingleObject(mutex, 500);
            if r == WAIT_OBJECT_0 || r == WAIT_ABANDONED {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
        }
    }

    unsafe {
        let name = wide(MUTEX_NAME);
        // bInitialOwner = TRUE, and then verify we actually got it.
        //
        // This used to create the mutex with bInitialOwner = FALSE and, on the
        // "first instance" path, return without ever calling
        // WaitForSingleObject. Nobody therefore ever HELD the mutex, and an
        // unheld mutex is signalled — so `wait_mutex_free` returned true on its
        // very first 500 ms wait, unconditionally. Consequences: the graceful
        // shutdown of the old instance was never actually verified before a
        // second GUI started against the same SQLite file / config dir / log;
        // the force-kill fallback below was dead code; and the one real
        // WaitForSingleObject that did succeed silently GRANTED ownership to
        // this process, whose handle was then leaked still holding it — so the
        // third launch blocked for the full 5 s and then force-killed every
        // myshell.exe.
        let mutex = CreateMutexW(std::ptr::null_mut(), 1, name.as_ptr());
        if mutex.is_null() || mutex == winapi::um::handleapi::INVALID_HANDLE_VALUE {
            return Err("无法创建单实例互斥体（CreateMutexW 失败）".into());
        }
        // Intentionally leak the handle — it must stay alive for the whole
        // process lifetime so other starters can detect us. The kernel cleans
        // it up on process exit. Because we now own it, that is the POINT:
        // other starters block in wait_mutex_free until this process dies.
        if GetLastError() != ERROR_ALREADY_EXISTS {
            // First instance: confirm we really acquired it (WAIT_OBJECT_0 =
            // 0). A timeout here would mean someone created it without owning
            // it, which is exactly the broken state this call path used to
            // leave behind.
            let acquired = WaitForSingleObject(mutex, 0);
            if acquired != winapi::um::winbase::WAIT_OBJECT_0 {
                return Err("单实例互斥体创建成功但未获得所有权".into());
            }
            return Ok(true); // we are the first instance, and we hold it
        }

        log::info!("[single-instance] 检测到已有实例，弹窗询问用户");

        if !ask_restart_or_quit() {
            log::info!("[single-instance] 用户选择退出，保持现有实例");
            return Ok(false);
        }
        log::info!("[single-instance] 用户选择重启，尝试结束旧实例");

        // Phase 1: graceful — ask the old instance to exit via the localhost
        // IPC bridge. Its shutdown handler calls app.exit(0), which flows
        // through RunEvent::ExitRequested (drains SSH/local-PTY sessions,
        // deletes the port file). This is the clean path.
        shutdown_existing_via_ipc();

        if wait_mutex_free(mutex, 5) {
            log::info!("[single-instance] 旧实例已优雅退出");
            return Ok(true);
        }

        // Phase 2: fallback — the old instance didn't exit in time (hung,
        // IPC port stale, older build without the shutdown action). Force-
        // terminate every myshell.exe that isn't us. This skips the old
        // instance's ExitRequested cleanup — local-PTY child shells may be
        // orphaned — but leaves the machine in a working state, which wins.
        log::warn!("[single-instance] 优雅退出超时，强杀旧实例进程");
        kill_other_myshell_processes();

        if wait_mutex_free(mutex, 5) {
            log::info!("[single-instance] 旧实例已被强制结束");
            return Ok(true);
        }

        // Both phases failed (e.g. the old instance runs elevated under
        // another session and we lack PROCESS_TERMINATE rights). Tell the
        // user and bail — starting anyway would corrupt the single-instance
        // invariant.
        let msg = wide(
            "无法结束已运行的 MyShell 实例（可能权限不足或进程无响应）。\n\
                       请手动在任务管理器中结束 myshell.exe 后重试。",
        );
        MessageBoxW(
            std::ptr::null_mut(),
            msg.as_ptr(),
            wide("MyShell 启动失败").as_ptr(),
            MB_OK | MB_ICONERROR | MB_SYSTEMMODAL | MB_SETFOREGROUND,
        );
        Err("无法结束已运行的 MyShell 实例".into())
    }
}

/// The "already running" dialog. true = user chose overwrite/restart, false
/// = user chose quit (or dismissed with X). Uses the Win32 TaskDialog API
/// so the buttons can carry our own labels ("覆盖启动" / "退出") instead of
/// the fixed MB_YESNO labels — gives the modern Windows 11 rounded-button
/// styling automatically.
#[cfg(windows)]
fn ask_restart_or_quit() -> bool {
    use std::os::raw::{c_int, c_void};
    use std::os::windows::ffi::OsStrExt;
    use winapi::um::winuser::{
        MessageBoxW, IDYES, MB_ICONQUESTION, MB_SETFOREGROUND, MB_SYSTEMMODAL, MB_YESNO,
    };

    const BTN_QUIT: c_int = 100;
    const BTN_OVERWRITE: c_int = 101;

    #[repr(C)]
    struct TASKDIALOG_BUTTON {
        nButtonID: c_int,
        pszButtonText: *const u16,
    }

    #[repr(C)]
    union TaskDialogIcon {
        hMainIcon: *mut c_void,
        pszMainIcon: *const u16,
    }

    #[repr(C)]
    union TaskDialogFooterIcon {
        hFooterIcon: *mut c_void,
        pszFooterIcon: *const u16,
    }

    #[repr(C)]
    struct TASKDIALOGCONFIG {
        cbSize: u32,
        hwndParent: *mut c_void,
        hInstance: *mut c_void,
        dwFlags: u32,
        dwCommonButtons: u32,
        pszWindowTitle: *const u16,
        mainIcon: TaskDialogIcon,
        pszMainInstruction: *const u16,
        pszContent: *const u16,
        cButtons: u32,
        pButtons: *const TASKDIALOG_BUTTON,
        nDefaultButton: c_int,
        cRadioButtons: u32,
        pRadioButtons: *const TASKDIALOG_BUTTON,
        nDefaultRadioButton: c_int,
        pszVerificationText: *const u16,
        pszExpandedInformation: *const u16,
        pszExpandedControlText: *const u16,
        pszCollapsedControlText: *const u16,
        footerIcon: TaskDialogFooterIcon,
        pszFooter: *const u16,
        pfCallback: *const c_void,
        lpCallbackData: *mut c_void,
        cxWidth: u32,
    }

    #[link(name = "comctl32")]
    extern "system" {
        fn TaskDialogIndirect(
            pTaskConfig: *const TASKDIALOGCONFIG,
            pnButton: *mut c_int,
            pnRadioButton: *mut c_int,
            pfVerificationFlagChecked: *mut c_int,
        ) -> c_int;
    }

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    // All wide() Vecs must outlive the call — TaskDialogIndirect only reads
    // them during the call itself, but Rust borrow checker can't see that,
    // so we bind them to locals and let them drop at function end.
    let title = wide("MyShell");
    let main_instruction = wide("应用已在运行");
    let content = wide(
        "检测到另一次启动。覆盖启动会结束当前实例并重新启动应用；\
         退出则保持当前实例继续运行（本次启动已自动结束）。",
    );
    let quit_label = wide("退出");
    let overwrite_label = wide("覆盖启动");

    // Buttons render left-to-right in array order. "退出" on the left
    // (less destructive, lighter visual weight), "覆盖启动" on the right
    // (primary action — nDefaultButton makes Enter trigger it and gives
    // it the accent colour).
    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: BTN_QUIT,
            pszButtonText: quit_label.as_ptr(),
        },
        TASKDIALOG_BUTTON {
            nButtonID: BTN_OVERWRITE,
            pszButtonText: overwrite_label.as_ptr(),
        },
    ];

    let cfg = TASKDIALOGCONFIG {
        cbSize: std::mem::size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: std::ptr::null_mut(),
        hInstance: std::ptr::null_mut(),
        dwFlags: 0,
        dwCommonButtons: 0,
        pszWindowTitle: title.as_ptr(),
        mainIcon: TaskDialogIcon {
            pszMainIcon: std::ptr::null(),
        },
        pszMainInstruction: main_instruction.as_ptr(),
        pszContent: content.as_ptr(),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: BTN_OVERWRITE,
        cRadioButtons: 0,
        pRadioButtons: std::ptr::null(),
        nDefaultRadioButton: 0,
        pszVerificationText: std::ptr::null(),
        pszExpandedInformation: std::ptr::null(),
        pszExpandedControlText: std::ptr::null(),
        pszCollapsedControlText: std::ptr::null(),
        footerIcon: TaskDialogFooterIcon {
            pszFooterIcon: std::ptr::null(),
        },
        pszFooter: std::ptr::null(),
        pfCallback: std::ptr::null(),
        lpCallbackData: std::ptr::null_mut(),
        cxWidth: 0,
    };

    let mut clicked: c_int = 0;
    log::info!(
        "[single-instance] TaskDialog cbSize={} (expect 176), buttons_ptr={:p}, n_buttons={}",
        std::mem::size_of::<TASKDIALOGCONFIG>(),
        buttons.as_ptr(),
        buttons.len()
    );
    let hr = unsafe {
        TaskDialogIndirect(
            &cfg,
            &mut clicked,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if hr < 0 {
        // TaskDialogIndirect is only reliable once comctl32 v6 is actually
        // loaded. On machines where it isn't (observed: always E_INVALIDARG,
        // and in a host without the v6 side-by-side even a missing entry
        // point), silently defaulting to "quit" makes the second instance
        // vanish without a word — the user double-clicks MyShell, sees
        // nothing happen, and the MCP server's auto-launch burns its full
        // 30s budget waiting for an instance that will never come.
        //
        // MessageBoxW needs no common-controls version, so fall back to it
        // rather than dropping the dialog entirely. Both answers still mean
        // what they meant before: 覆盖启动 (true) / 退出 (false).
        log::warn!(
            "[single-instance] TaskDialogIndirect 失败 hr={}，回退到 MessageBoxW 询问",
            hr
        );
        return unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                content.as_ptr(),
                title.as_ptr(),
                MB_YESNO | MB_ICONQUESTION | MB_SYSTEMMODAL | MB_SETFOREGROUND,
            ) == IDYES
        };
    }
    // Cancel (X button) → clicked == 0 → falls through to "false" = quit,
    // which is the safe choice: never overwrite on an ambiguous result.
    clicked == BTN_OVERWRITE
}

/// Constant-time string equality for secret comparison (IPC token check).
/// Length mismatch returns early — length isn't secret here, only the value.
fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.as_bytes()
        .iter()
        .zip(b.as_bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// Ask the running instance to exit gracefully through the localhost IPC
/// bridge (`{"action":"shutdown"}`). Best-effort: any failure just falls
/// through to the force-kill fallback — the caller re-checks the mutex.
#[cfg(windows)]
fn shutdown_existing_via_ipc() {
    let Some(dir) = paths::config_dir() else {
        return;
    };
    let port_file = dir.join("myshell").join("gui-ipc-port");
    let Ok(raw) = std::fs::read_to_string(&port_file) else {
        log::warn!("[single-instance] 无 gui-ipc-port 文件，跳过优雅退出");
        return;
    };
    // Format: "<port>\n<token>" (token line absent in pre-token versions).
    let mut parts = raw.split_whitespace();
    let (Some(port_str), token) = (parts.next(), parts.next()) else {
        log::warn!("[single-instance] gui-ipc-port 内容无效: {:?}", raw.trim());
        return;
    };
    let Ok(port) = port_str.parse::<u16>() else {
        log::warn!("[single-instance] gui-ipc-port 端口无效: {:?}", port_str);
        return;
    };
    let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        log::warn!(
            "[single-instance] IPC 端口 {} 连接失败（stale port file?）",
            port
        );
        return;
    };
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
    use std::io::{Read, Write};
    let cmd = match token {
        Some(t) => format!("{{\"action\":\"shutdown\",\"token\":\"{}\"}}\n", t),
        None => "{\"action\":\"shutdown\"}\n".to_string(),
    };
    if stream.write_all(cmd.as_bytes()).is_err() {
        log::warn!("[single-instance] 发送 shutdown 指令失败");
        return;
    }
    // Read the ack (best-effort — the old instance exits right after
    // writing it, so a reset here is normal).
    let mut buf = [0u8; 128];
    let _ = stream.read(&mut buf);
    log::info!("[single-instance] shutdown 指令已送达旧实例");
}

/// Terminate every myshell.exe process except ourselves. Fallback when the
/// graceful IPC shutdown doesn't complete in time.
#[cfg(windows)]
fn kill_other_myshell_processes() {
    use winapi::um::handleapi::{CloseHandle, INVALID_HANDLE_VALUE};
    use winapi::um::processthreadsapi::{OpenProcess, TerminateProcess};
    use winapi::um::tlhelp32::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use winapi::um::winnt::PROCESS_TERMINATE;

    let me = std::process::id();
    let mut killed = 0usize;
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            log::error!("[single-instance] CreateToolhelp32Snapshot 失败");
            return;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let name_len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..name_len]);
                if name.eq_ignore_ascii_case("myshell.exe") && entry.th32ProcessID != me {
                    let proc = OpenProcess(PROCESS_TERMINATE, 0, entry.th32ProcessID);
                    if !proc.is_null() && proc != INVALID_HANDLE_VALUE {
                        if TerminateProcess(proc, 1) != 0 {
                            killed += 1;
                            log::warn!(
                                "[single-instance] 已强制结束 myshell.exe (pid={})",
                                entry.th32ProcessID
                            );
                        }
                        CloseHandle(proc);
                    } else {
                        log::warn!(
                            "[single-instance] OpenProcess(pid={}) 失败（权限不足）",
                            entry.th32ProcessID
                        );
                    }
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    if killed == 0 {
        log::warn!("[single-instance] 未找到可结束的 myshell.exe 进程");
    }
}

/// Non-Windows: single-instance detection is Windows-only (the project's
/// convention — see confirm_dangerous_operation in myshell-mcp.rs). Startup
/// always proceeds.
#[cfg(not(windows))]
fn acquire_single_instance_lock() -> Result<bool, String> {
    Ok(true)
}

/// Publish the GUI's IPC port-discovery file ATOMICALLY: write a temp file
/// next to the target, then rename over it.
///
/// WHY atomic: `fs::write` truncates the destination first and streams the
/// bytes in, so a reader (the MCP server) that opens the file during that
/// window sees a HALF-WRITTEN file. The port alone still parses, but the
/// token line is missing — the MCP then treats the endpoint as tokenless and
/// its IPC commands get rejected as unauthorized, or it sees an unparsable
/// fragment, concludes the file is missing, and deletes a perfectly healthy
/// GUI's discovery file. Rename is atomic on NTFS within a volume, so a
/// reader sees either the old file or the complete new one — never a torn
/// one.
///
/// The temp name carries the PID so two GUI processes (upgrade overlap) can't
/// clobber each other's staging file.
fn publish_port_file(path: &std::path::Path, port: u16, token: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let tmp = dir.join(format!("gui-ipc-port.tmp-{}", std::process::id()));
    let content = format!("{}\n{}", port, token);
    std::fs::write(&tmp, &content)?;
    // Rename is atomic on NTFS within a volume, but it FAILS with
    // ACCESS_DENIED when the target is held open by a process that did not
    // share delete (an editor, a backup tool, an AV scanner). Publishing
    // nothing at all would be worse than publishing non-atomically, so fall
    // back to the direct write — the reader then sees the same torn-window
    // risk as before, but never a missing port file.
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            let _ = std::fs::remove_file(&tmp);
            std::fs::write(path, &content).map_err(|e| {
                log::warn!("[ipc] 原子发布失败（{}），已回退直接写入", rename_err);
                e
            })
        }
    }
}

/// 启动期的致命错误：日志 + 让用户看见原因，然后退出。
///
/// 之前 `db::init_db().expect(...)` 直接 panic：数据库损坏、配置目录只读、
/// 磁盘满都会在窗口出现前崩掉，用户只看到进程消失，也走不到后面的备份/
/// 回滚逻辑。这里把错误变成可读文案；Windows 用原生 MessageBox（不依赖
/// Tauri 窗口），其它平台走 stderr + 退出码。
#[cfg(windows)]
fn fatal_startup_error(message: &str) -> ! {
    use std::os::windows::ffi::OsStrExt;
    use winapi::um::winuser::{MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_SYSTEMMODAL};

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    log::error!("[startup] {}", message);
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            wide(message).as_ptr(),
            wide("MyShell 启动失败").as_ptr(),
            MB_OK | MB_ICONERROR | MB_SYSTEMMODAL | MB_SETFOREGROUND,
        );
    }
    std::process::exit(1);
}

#[cfg(not(windows))]
fn fatal_startup_error(message: &str) -> ! {
    eprintln!("[startup] {message}");
    log::error!("[startup] {}", message);
    std::process::exit(1);
}

pub fn run() {
    // GPU acceleration escape hatch — MUST run before any window is created.
    // WebView2 reads WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS once during its
    // environment creation (triggered by the first window), so seeding it here
    // at the very top of run() is what actually makes --disable-gpu take
    // effect. See apply_gpu_pref_if_disabled.
    apply_gpu_pref_if_disabled();

    // Default INFO so log::info!/warn!/error! surface in the daily log file
    // (release dup2's stderr → file) / console (debug). RUST_LOG still wins
    // for ad-hoc verbose debugging (e.g. RUST_LOG=myshell=debug).
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp_millis()
        .init();
    #[cfg(not(debug_assertions))]
    setup_file_logging();

    // Single-instance guard — MUST run before any window/DB/session work so
    // a "quit" decision doesn't leave half-initialized state behind, and a
    // "restart" decision doesn't race the old instance's teardown.
    match acquire_single_instance_lock() {
        Ok(true) => {}
        Ok(false) => {
            log::info!("[startup] another instance is running; user chose to quit");
            return;
        }
        Err(e) => {
            log::error!("[startup] single-instance guard failed: {}", e);
            return;
        }
    }

    // Set the Windows taskbar identity before any window is created, so the
    // taskbar shows the MyShell icon instead of a generic one.
    set_windows_app_user_model_id();

    // Check for version upgrade and backup if needed
    if let Err(e) = backup::check_and_backup() {
        log::warn!("[startup] backup check failed: {}", e);
    }

    // Apply a rollback the user scheduled while the app was running. This MUST
    // happen before the database is opened — it is the only point at which
    // replacing `connections.db` and the vault files is safe.
    if let Some(msg) = backup::apply_pending_rollback() {
        log::info!("[startup] {}", msg);
    }

    let conn = match db::init_db() {
        Ok(conn) => conn,
        Err(e) => fatal_startup_error(&format!(
            "无法打开数据库：{e}\n\n\
             可能原因：数据库损坏、配置目录不可写或磁盘已满。\n\
             可从备份目录恢复后重试：{}",
            backup::backup_root_display()
        )),
    };
    log::info!("[startup] database initialized");
    // v0.1 → v0.2 schema migration (group_name rename, conn_type/ftp_*
    // columns, drop plaintext password column). v0.2 → vault migration
    // happens later inside setup_vault, once the user provides a master
    // password and we have a derived key to encrypt with.
    if let Err(e) = db::migrate_legacy_schema(&conn) {
        log::warn!("[startup] legacy schema migration failed: {}", e);
    } else {
        log::info!("[startup] schema migration ok");
    }

    let state = AppState {
        db: Arc::new(Mutex::new(conn)),
        ssh_sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
        ftp_sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
        local_sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
        zmodem_files: Arc::new(Mutex::new(HashMap::new())),
        dek: Arc::new(Mutex::new(None)),
        transfer_cancels: Arc::new(Mutex::new(HashMap::new())),
        port_forwards: Arc::new(forward::ForwardManager::new()),
        upload_caps: Arc::new(Mutex::new(HashMap::new())),
        telnet_sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
        serial_sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
        audit: audit::AuditStore::open(&audit::db_path())
            .map_err(|e| {
                audit::log_write_failure(&e);
                e
            })
            .ok(),
    };

    let _ = MCP_TASKS.reconcile_kind("exec_gui", "GUI 已重启，无法确认此前任务是否仍在运行");

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(state)
        .manage(MCP_TASKS.clone())
        .manage(PendingConfirm {
            map: std::sync::Mutex::new(HashMap::new()),
            busy: std::sync::atomic::AtomicBool::new(false),
        })
        .invoke_handler(tauri::generate_handler![
            mcp_task_update,
            mcp_task_cancel,
            mcp_set_session_allowed,
            mcp_check_session_allowed,
            mcp_presence_state,
            audit_get_settings,
            audit_save_settings,
            audit_list_entries,
            audit_get_stats,
            audit_cleanup_expired,
            audit_export_entries,
            audit_record_command,
            plan_known_hosts_import,
            apply_known_hosts_import,
            list_known_hosts_for_export,
            export_known_hosts,
            vault_status,
            setup_vault,
            unlock_vault,
            lock_vault,
            verify_password,
            get_lockout_info,
            change_master_password,
            create_transfer_workspace,
            cleanup_transfer_workspace,
            read_transfer_text,
            write_transfer_text,
            remove_transfer_file,
            read_text_file,
            read_import_text_file,
            read_file_base64,
            reveal_connection_password,
            reveal_connection_proxy_password,
            list_backups,
            rollback_backup,
            get_app_version,
            get_whatsnew_ack,
            ack_whatsnew,
            get_previous_version,
            check_for_updates,
            open_external_url,
            download_update,
            install_update,
            get_gpu_acceleration_disabled,
            set_gpu_acceleration_disabled,
            get_attachment_dir,
            set_attachment_dir,
            save_screenshot,
            show_in_folder,
            nudge_mouse_cursor,
            get_command_rules,
            set_command_rules,
            check_command_confirmation,
            check_command_danger_reasons,
            get_app_settings,
            set_app_settings,
            mcp_exec_result,
            mcp_confirm_result,
            focus_main_window,
            write_frontend_log,
            write_export_file,
            get_connections,
            save_connection,
            delete_connection,
            reset_known_host,
            copy_connection,
            export_connections,
            import_connections,
            get_deleted_connections,
            restore_connection,
            purge_connection,
            purge_all_deleted_connections,
            list_folders,
            save_folder,
            delete_folder,
            rename_folder,
            rename_connection,
            move_connection,
            add_command_history,
            list_command_history,
            set_command_history_pinned,
            delete_command_history,
            clear_command_history,
            add_quick_command,
            list_quick_commands,
            list_quick_commands_for_connection,
            update_quick_command,
            update_quick_command_order,
            delete_quick_command,
            forward_list_rules,
            forward_save_rule,
            forward_delete_rule,
            forward_set_enabled,
            forward_start,
            forward_stop,
            wallpaper::import_wallpaper,
            wallpaper::import_wallpaper_data,
            wallpaper::current_wallpaper,
            ssh_connect,
            ssh_send,
            ssh_resize,
            ssh_ready,
            ssh_disconnect,
            ssh_send_zmodem,
            ssh_send_zmodem_abort,
            ssh_zmodem_finish,
            zmodem_accept_offer,
            zmodem_start_upload,
            local_connect,
            local_send,
            local_resize,
            local_disconnect,
            telnet_connect,
            telnet_ready,
            telnet_send,
            telnet_resize,
            telnet_disconnect,
            serial_connect,
            serial_ready,
            serial_send,
            serial_resize,
            serial_disconnect,
            list_system_fonts,
            is_elevated,
            restart_as_admin,
            ssh_get_server_info,
            sftp_list_dir,
            sftp_mkdir,
            sftp_remove,
            sftp_rename,
            sftp_upload,
            sftp_check_dir_conflicts,
            probe_upload_capabilities,
            sftp_download,
            sftp_cancel_transfer,
            ftp_connect,
            ftp_list_dir,
            ftp_mkdir,
            ftp_remove,
            ftp_rename,
            ftp_disconnect,
            ftp_upload,
            ftp_download,
            ftp_cancel_transfer,
            test_connection,
            rz_open_read,
            rz_read_chunk,
            rz_close,
            sz_open_write,
            sz_write_chunk,
            sz_close,
            ai_chat,
            ai_inspect_health_ssh,
            ai_inspect_health_local,
            get_ai_settings,
            save_ai_settings,
            get_ai_context_redaction,
            set_ai_context_redaction,
            ai_test_settings,
            list_ai_models,
            get_active_ai_model_id,
            get_active_ai_selection,
            save_ai_model,
            delete_ai_model,
            set_active_ai_model,
            list_supplier_models,
            add_supplier_model,
            remove_supplier_model,
            toggle_ai_model_enabled,
            init_ai_presets,
            fetch_provider_models,
            fetch_models_for_supplier,
            get_feedback_log,
            reveal_path,
            save_feedback_zip,
            clear_feedback_dir,
            mcp_get_binary_path,
            mcp_detect_tools,
            mcp_write_config,
            mcp_remove_config,
        ])
        .setup(|app| {
            // Seed built-in AI model presets on first launch (idempotent).
            {
                let state = app.state::<AppState>();
                if let Err(e) = ai::init_ai_presets_cmd(&state) {
                    log::warn!("[startup] init_ai_presets failed: {}", e);
                }
            }

            // Explicitly set the main window's icon so the title bar + taskbar
            // show the MyShell icon regardless of how tauri-build auto-embedded
            // the default window icon. Pairs with set_windows_app_user_model_id()
            // (called at the top of run()) to fully fix the Windows taskbar icon.
            #[cfg(windows)]
            {
                if let Some(window) = app.get_webview_window("main") {
                    match tauri::image::Image::from_bytes(include_bytes!("../icons/icon.ico")) {
                        Ok(icon) => {
                            if let Err(e) = window.set_icon(icon) {
                                log::warn!("[startup] set window icon failed: {}", e);
                            }
                        }
                        Err(e) => log::warn!("[startup] decode window icon failed: {}", e),
                    }
                }
            }

            // No-white-screen splash: the main window starts hidden
            // (`"visible": false` in tauri.conf.json). The frontend emits a
            // "dom-ready" event (see src/main.tsx) once React has painted its
            // first frame, so we reveal the window only after there's real
            // content to show — eliminating the brief blank flash before
            // login. Keep a 4s safety net in case the frontend never signals
            // (dev error, broken JS) so the app can't get stuck invisible.
            if let Some(window) = app.get_webview_window("main") {
                let win = window.clone();
                app.listen_any("dom-ready", move |_| {
                    let _ = win.show();
                    let _ = win.set_focus();
                });
                // Safety-net: force-show after 4s regardless, so a frontend
                // bug can never leave the user with an invisible window.
                let win_fallback = window.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
                    if win_fallback.is_visible().unwrap_or(false) {
                        return;
                    }
                    log::warn!("[startup] dom-ready not received within 4s; force-showing window");
                    let _ = win_fallback.show();
                    let _ = win_fallback.set_focus();
                });
            } else {
                log::warn!("[startup] main window not found; cannot register dom-ready reveal");
            }

            // ── MCP ↔ GUI IPC bridge ──────────────────────────────────────
            // The MCP server (myshell-mcp.exe) is a separate process that
            // cannot touch the GUI's DOM or window. To let AI agents open
            // connections in the GUI ("open prod-db in MyShell"), we expose
            // a localhost-only TCP listener. The MCP server discovers the
            // port via a file in the config dir, connects, and sends a
            // one-line JSON command. We emit a Tauri event that the frontend
            // listens for, which triggers handleConnect() — the same code
            // path as double-clicking a connection in the sidebar.
            //
            // Security: binds 127.0.0.1 only (no external access), and every
            // command must carry the per-session random token written to the
            // port file alongside the port. The port file lives in the user's
            // config dir (user-profile ACLs), while a localhost TCP listener
            // is reachable by ANY local process of ANY user account — the
            // token bridges that gap: without read access to the user's
            // profile, a connection is refused before any action (notably
            // get_connection_secrets) is dispatched.
            {
                let ipc_handle = app.handle().clone();
                std::thread::spawn(move || {
                    use std::io::{BufRead, BufReader, Write};
                    use std::net::TcpListener;

                    let listener = match TcpListener::bind("127.0.0.1:0") {
                        Ok(l) => l,
                        Err(e) => {
                            log::error!("[ipc] failed to bind TCP listener: {}", e);
                            return;
                        }
                    };
                    let port = match listener.local_addr() {
                        Ok(addr) => addr.port(),
                        Err(e) => {
                            log::error!("[ipc] failed to get local addr: {}", e);
                            return;
                        }
                    };

                    // Per-session auth token. Sent to legit clients (MCP
                    // server / single-instance restart) via the port file;
                    // never logged.
                    use base64::Engine as _;
                    let ipc_token = base64::engine::general_purpose::STANDARD
                        .encode(rand::random::<[u8; 32]>());

                    // Write the port file so the MCP server can discover us.
                    // Two lines: "<port>\n<token>". Single-line (port only)
                    // is the pre-token format — readers accept both.
                    //
                    // This is written ONCE and then re-asserted by the
                    // watchdog below: anything that deletes this file (the
                    // MCP's stale-file cleanup racing a fresh boot, a file
                    // cleaner, a sync client) otherwise makes a perfectly
                    // healthy GUI permanently undiscoverable — every later
                    // MCP call then spawns a doomed second instance and waits
                    // out its 30s budget.
                    let port_file = paths::config_dir().map(|d| d.join("myshell").join("gui-ipc-port"));
                    let published = match &port_file {
                        Some(p) => {
                            if let Some(dir) = p.parent() {
                                let _ = std::fs::create_dir_all(dir);
                            }
                            match publish_port_file(p, port, &ipc_token) {
                                Ok(()) => {
                                    log::info!("[ipc] GUI IPC listener on 127.0.0.1:{}", port);
                                    true
                                }
                                Err(e) => {
                                    log::error!("[ipc] failed to write port file: {}", e);
                                    false
                                }
                            }
                        }
                        None => {
                            log::error!("[ipc] 无法定位 config_dir，端口文件未发布");
                            false
                        }
                    };


                    if let (true, Some(path)) = (published, port_file.clone()) {
                        let token = ipc_token.clone();
                        std::thread::spawn(move || {
                            loop {
                                std::thread::sleep(std::time::Duration::from_secs(5));
                                // ExitRequested deletes this file; stop
                                // resurrecting it while the app is shutting
                                // down (the process exits seconds later, but
                                // a resurrected file would outlive us as a
                                // stale port and make the MCP relaunch).
                                if GUI_SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst) {
                                    return;
                                }
                                let still_ours = std::fs::read_to_string(&path)
                                    .map(|c| c.split_whitespace().nth(1) == Some(token.as_str()))
                                    .unwrap_or(false);
                                if !still_ours {
                                    match publish_port_file(&path, port, &token) {
                                        Ok(()) => log::warn!(
                                            "[ipc] gui-ipc-port 丢失或被覆盖，已重新发布（端口 {}）",
                                            port
                                        ),
                                        Err(e) => log::error!("[ipc] 重新发布端口文件失败: {}", e),
                                    }
                                }
                            }
                        });
                    }

                    // Accept loop — one command per connection (the MCP server
                    // opens a fresh TCP connection for each tool call).
                    //
                    // Each connection is handled on its own thread with a
                    // concurrency cap: a long exec_in_tab wait or a slow
                    // client can no longer stall the accept loop (the old
                    // inline handling let one request block every subsequent
                    // IPC call for up to timeout+10s).
                    const MAX_IPC_CONCURRENT: usize = 32;
                    let active_connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    // Bounded consecutive-failure backoff. `accept` used to log
                    // any error and `continue` immediately: a persistent failure
                    // (WSAEMFILE after a local connection flood — exactly what
                    // the cap below exists to absorb — or a dead listener socket)
                    // spun a core flat and appended a log line per iteration for
                    // the remaining lifetime of the process.
                    let mut accept_failures: u32 = 0;
                    for stream in listener.incoming() {
                        let stream = match stream {
                            Ok(s) => {
                                accept_failures = 0;
                                s
                            }
                            Err(e) => {
                                accept_failures = accept_failures.saturating_add(1);
                                if accept_failures > 20 {
                                    log::error!(
                                        "[ipc] accept 连续失败 {} 次，停止 IPC 监听（最后错误: {}）",
                                        accept_failures,
                                        e
                                    );
                                    break;
                                }
                                // 10ms → 200ms, capped.
                                let backoff = std::cmp::min(200, 10 * accept_failures as u64);
                                std::thread::sleep(std::time::Duration::from_millis(backoff));
                                log::warn!(
                                    "[ipc] accept error ({}), {}ms 后重试: {}",
                                    accept_failures,
                                    backoff,
                                    e
                                );
                                continue;
                            }
                        };
                        // Set a short timeout so a misbehaving client can't
                        // hang its handler thread forever.
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));

                        // Claim the slot with ONE atomic operation. The previous
                        // load-then-compare-then-increment-on-the-thread left a
                        // window in which any number of accept iterations could
                        // pass the check before the spawned thread bumped the
                        // counter — so a flood could start well over 32 handler
                        // threads, which is precisely what the cap is there to
                        // prevent.
                        let claimed = active_connections
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if claimed >= MAX_IPC_CONCURRENT {
                            active_connections
                                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                            let _ = writeln!(
                                &stream,
                                "{{\"ok\":false,\"error\":\"IPC busy, retry later\"}}"
                            );
                            continue;
                        }

                        let reader = match stream.try_clone() {
                            Ok(r) => BufReader::new(r),
                            Err(_) => {
                                // Slot was already claimed above; give it back.
                                active_connections
                                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                                continue;
                            }
                        };
                        let ipc_handle = ipc_handle.clone();
                        let ipc_token = ipc_token.clone();
                        let active = Arc::clone(&active_connections);
                        std::thread::spawn(move || {
                            // The slot was already claimed atomically before
                            // spawn, so it is NOT incremented here.
                            handle_ipc_connection(reader, &ipc_handle, &ipc_token);
                            active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                        });
                    }
                });
            }

fn ipc_connection_metadata(
    state: &AppState,
    key: &[u8; 32],
    action: &str,
    cmd: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let connections = db::get_all_connections(&db, &key).map_err(|e| e.to_string())?;
    let revision = CONNECTION_REVISION.load(std::sync::atomic::Ordering::SeqCst);
    let metadata = |c: &ConnectionConfig| {
        serde_json::json!({
            "connection_id": c.id,
            "name": c.name,
            "conn_type": c.conn_type,
            "group_path": c.group_path,
        })
    };

    if action == "connection_list" {
        return Ok(serde_json::json!({
            "ok": true,
            "connection_revision": revision,
            "connections": connections.iter().map(metadata).collect::<Vec<_>>(),
        }));
    }

    let query = cmd["query"].as_str().unwrap_or("").trim();
    if query.is_empty() {
        return Ok(serde_json::json!({"ok": false, "error": "missing query"}));
    }
    let expected_type = cmd["expected_type"].as_str().filter(|t| !t.is_empty());
    let type_ok = |c: &ConnectionConfig| expected_type.map_or(true, |t| c.conn_type == t);
    let path_matches = |c: &ConnectionConfig| {
        format!("{}/{}", c.group_path.trim_end_matches('/'), c.name) == query
    };

    // Name and group-path matches are exact; host matching is case-insensitive.
    for matches in [
        connections.iter().filter(|c| c.name == query && type_ok(c)).collect::<Vec<_>>(),
        connections.iter().filter(|c| path_matches(c) && type_ok(c)).collect(),
        connections.iter().filter(|c| c.host.eq_ignore_ascii_case(query) && type_ok(c)).collect(),
    ] {
        if matches.len() == 1 {
            let mut result = metadata(matches[0]);
            result["ok"] = serde_json::Value::Bool(true);
            result["connection_revision"] = serde_json::json!(revision);
            return Ok(result);
        }
        if matches.len() > 1 {
            return Ok(serde_json::json!({
                "ok": false,
                "error": "ambiguous connection query",
                "connection_revision": revision,
                "candidates": matches.iter().map(|c| metadata(c)).collect::<Vec<_>>(),
            }));
        }
    }
    Ok(serde_json::json!({
        "ok": false,
        "error": "connection not found",
        "connection_revision": revision,
    }))
}

/// Handle ONE localhost IPC connection end-to-end: bounded request read,
/// JSON parse, token auth, action dispatch. Runs on its own thread so a slow
/// client or a long exec_in_tab wait never stalls the accept loop.
fn handle_ipc_connection(
    mut reader: std::io::BufReader<std::net::TcpStream>,
    ipc_handle: &tauri::AppHandle,
    ipc_token: &str,
) {
    use std::io::Write;

    // SECURITY/ROBUSTNESS: the request line is read with a hard 1 MiB cap —
    // the old `read_line` grew its buffer unboundedly, so any local process
    // could balloon GUI memory (or drip-feed forever) BEFORE the token check.
    let line = match read_ipc_line(&mut reader) {
        IpcLine::Line(l) => l,
        IpcLine::Oversize => {
            let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"request too large\"}}");
            return;
        }
        IpcLine::Closed => return,
    };
    if line.trim().is_empty() {
        return;
    }

    // Parse the command JSON.
    let cmd: serde_json::Value = match serde_json::from_str(line.trim()) {
        Ok(v) => v,
        Err(e) => {
            // 错误文本可能含引号/换行，直接格式化会生成畸形 JSON；交给
            // serde_json 编码后再写，客户端始终能解析到 ok=false。
            let response = serde_json::json!({
                "ok": false,
                "error": format!("invalid JSON: {e}"),
            })
            .to_string();
            let _ = writeln!(reader.get_mut(), "{}", response);
            return;
        }
    };

    let action = cmd["action"].as_str().unwrap_or("");

    // Auth gate: reject before dispatching ANY action.
    // Only the action name is logged — never the token.
    if !constant_time_eq(cmd["token"].as_str().unwrap_or(""), ipc_token) {
        let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"unauthorized: IPC token 缺失或错误。请将 myshell-mcp.exe / myshell.exe 更新到同一版本后重试。\"}}");
        log::warn!("[ipc] rejected unauthorized command (action={})", action);
        return;
    }

    match action {
                                                "check_session_allowed" => {
                                let connection_id = mcp_resolve_connection_id(ipc_handle, cmd["connection_id"].as_str().unwrap_or(""));
                                let client_instance_id = cmd["client_instance_id"].as_str().unwrap_or("");
                                let allowed = connection_id.as_deref().is_some_and(|id| mcp_session_grant_live(id, client_instance_id));
                                let _ = writeln!(reader.get_mut(), "{{\"ok\":true,\"allowed\":{allowed}}}");
                            }
                            "health_info" => {
                                let response = serde_json::json!({
                                    "ok": true,
                                    "gui_version": env!("CARGO_PKG_VERSION"),
                                    "connection_revision": CONNECTION_REVISION.load(std::sync::atomic::Ordering::SeqCst),
                                    // `exec_in_tab` 是实际存在的能力：本进程会接收
                                    // exec 请求、在可见终端里运行并回传结果。漏报它
                                    // 会让调用方误以为 gui 通道不可用而改用 pipe。
                                    "capabilities": ["connection_list", "resolve_connection", "check_session_allowed", "exec_in_tab"],
                                });
                                let _ = writeln!(reader.get_mut(), "{}", response);
                            }
                            // MCP 服务器的心跳：更新时间戳 + 转发到前端（前端据此
                            // 维护实例存活表：心跳超时 = 进程已死）。只带 pid /
                            // instance_id，不含连接名、主机或凭据。
                            "mcp_presence" => {
                                let now = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as u64)
                                    .unwrap_or(0);
                                MCP_PRESENCE_MS
                                    .store(now, std::sync::atomic::Ordering::Relaxed);
                                let payload = serde_json::json!({
                                    "action": "mcp_presence",
                                    "client_pid": cmd["client_pid"].as_u64().unwrap_or(0),
                                    "client_instance_id": cmd["client_instance_id"].as_str().unwrap_or(""),
                                    // 版本号随心跳转发给前端；旧版 MCP 不发就是空串。
                                    "mcp_version": cmd["mcp_version"].as_str().unwrap_or(""),
                                });
                                let _ = ipc_handle.emit("mcp-gui-command", payload);
                                let _ = writeln!(reader.get_mut(), "{{\"ok\":true}}");
                            }
                            // MCP 进程正常退出（stdin EOF）：通知前端关闭它打开的
                            // 标签并断开 SSH。崩溃 / kill -9 不发这条，由前端的心跳
                            // 超时兜底。
                            "mcp_client_exit" => {
                                let payload = serde_json::json!({
                                    "action": "mcp_client_exit",
                                    "client_pid": cmd["client_pid"].as_u64().unwrap_or(0),
                                    "client_instance_id": cmd["client_instance_id"].as_str().unwrap_or(""),
                                });
                                let _ = ipc_handle.emit("mcp-gui-command", payload);
                                let _ = writeln!(reader.get_mut(), "{{\"ok\":true}}");
                            }
                            "connection_list" | "resolve_connection" => {
                                let state = ipc_handle.state::<AppState>();
                                let response = match require_dek(&state) {
                                    Err(error) => serde_json::json!({
                                        "ok": false,
                                        "error_kind": "vault_locked",
                                        "error": error,
                                    }),
                                    Ok(key) => match ipc_connection_metadata(&state, &key, action, &cmd) {
                                        Ok(value) => value,
                                        Err(error) => serde_json::json!({"ok": false, "error": error}),
                                    },
                                };
                                let _ = writeln!(reader.get_mut(), "{}", response);
                            }
                            "mcp_task_cancel" => {
                                let task_id = cmd["task_id"].as_str().unwrap_or("").to_string();
                                let store = ipc_handle.state::<mcp_tasks::TaskStore>();
                                match store.patch(&task_id, |r| r.cancel_requested = true) {
                                    Ok(record) => {
                                        if let Some(conn_id) = record.connection_id {
                                            // owner_pid = 创建该记录的 MCP 客户端进程，正是 GUI 侧
                                            // 执行锁的键（`连接:pid`）。带上它，GUI 才能在任务表
                                            // 已经没有这条任务时仍按进程释放残留锁。
                                            let _ = ipc_handle.emit("mcp-gui-command", serde_json::json!({"action": "cancel_task", "task_id": task_id, "connection_id": conn_id, "client_pid": record.owner_pid}));
                                        }
                                        let _ = writeln!(reader.get_mut(), "{{\"ok\":true,\"termination_requested\":true}}");
                                    }
                                    Err(e) => { let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":{}}}", serde_json::to_string(&e).unwrap()); }
                                }
                            }
                            // MyShell asks us to exit so it can take over.
                            // app.exit(0) flows through RunEvent::ExitRequested
                            // (drain_all_sessions + port-file cleanup). Ack
                            // before exiting — the starter may be gone by the
                            // time we write, which is fine (best-effort).
                            "shutdown" => {
                                let _ = writeln!(reader.get_mut(), "{{\"ok\":true,\"shutting_down\":true}}");
                                log::info!("[ipc] shutdown 收到退出指令（单实例重启）");
                                ipc_handle.exit(0);
                            }
                            "open_connection" => {
                                let conn_id = cmd["connection_id"].as_str().unwrap_or("").to_string();
                                if conn_id.is_empty() {
                                    let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"missing connection_id\"}}");
                                    return;
                                }
                                let tab_type = cmd["tab_type"].as_str().unwrap_or("auto").to_string();
                                let focus_existing = cmd["focus_existing"].as_bool().unwrap_or(true);
                                if let Some(window) = ipc_handle.get_webview_window("main") {
                                    let _ = window.show();
                                    let _ = window.set_focus();
                                }
                                let request_id = uuid::Uuid::new_v4().to_string();
                                let (tx, rx) = oneshot::channel::<serde_json::Value>();
                                {
                                    let mut pending = PENDING_EXEC.lock().unwrap_or_else(|e| e.into_inner());
                                    pending.insert(request_id.clone(), tx);
                                }
                                let payload = serde_json::json!({
                                    "action": "open_connection",
                                    "request_id": request_id,
                                    "connection_id": conn_id,
                                    "tab_type": tab_type,
                                    "focus_existing": focus_existing,
                                });
                                if let Err(e) = ipc_handle.emit("mcp-gui-command", payload) {
                                    PENDING_EXEC.lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id);
                                    let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"emit failed: {}\"}}", e);
                                    return;
                                }
                                let mut writer = match reader.get_ref().try_clone() {
                                    Ok(w) => w,
                                    Err(_) => {
                                        PENDING_EXEC.lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id);
                                        let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"cannot clone socket\"}}");
                                        return;
                                    }
                                };
                                std::thread::spawn(move || {
                                    let result = match tokio::runtime::Runtime::new() {
                                        Ok(rt) => rt.block_on(async move {
                                            tokio::time::timeout(std::time::Duration::from_secs(35), rx)
                                                .await.ok().and_then(|r| r.ok())
                                        }),
                                        Err(_) => None,
                                    };
                                    match result {
                                        Some(result) => { let _ = writeln!(&writer, "{}", result); }
                                        None => {
                                            PENDING_EXEC.lock().unwrap_or_else(|e| e.into_inner()).remove(&request_id);
                                            let _ = writeln!(&writer, "{{\"ok\":false,\"error\":\"open connection timeout\"}}");
                                        }
                                    }
                                });
                            }
                            "exec_in_tab" => {
                                // MCP wants to run a command in a visible GUI
                                // terminal tab and get the output back. Unlike
                                // open_connection (fire-and-forget), this blocks
                                // until the frontend reports the result.
                                let conn_id = cmd["connection_id"].as_str().unwrap_or("").to_string();
                                let command = cmd["command"].as_str().unwrap_or("").to_string();
                                let timeout_secs = cmd["timeout"].as_u64().unwrap_or(30);
                                if conn_id.is_empty() || command.is_empty() {
                                    let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"missing connection_id or command\"}}");
                                    return;
                                }

                                let task_id = cmd["task_id"].as_str().filter(|s| !s.is_empty());
                                if let Some(task_id) = task_id {
                                    // Acknowledged immediately: the frontend owns the
                                    // execution lifetime and streams task updates via
                                    // mcp_task_update, so IPC teardown cannot orphan it.
                                    if let Err(e) = ipc_handle.emit("mcp-gui-command", serde_json::json!({
                                        "action": "exec_in_tab", "request_id": format!("task-{}", uuid::Uuid::new_v4()),
                                        "connection_id": conn_id, "command": command,
                                        "timeout": timeout_secs, "task_id": task_id,
                                        "max_runtime_secs": cmd["max_runtime_secs"].as_u64().unwrap_or(86400),
                                        "idle_timeout_secs": cmd["idle_timeout_secs"].as_u64().unwrap_or(0),
                                        "hard_timeout_secs": cmd["timeout"].as_u64().unwrap_or(30),
                                        "session_allowed": cmd["session_allowed"].as_bool().unwrap_or(false),
                                        "client_pid": cmd["client_pid"].as_u64().unwrap_or(0),
                                        "client_instance_id": cmd["client_instance_id"].as_str().unwrap_or(""),
                                    })) {
                                        let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"emit failed\"}}");
                                        return;
                                    }
                                    let _ = writeln!(reader.get_mut(), "{{\"ok\":true,\"accepted\":true,\"task_id\":{}}}", serde_json::to_string(task_id).unwrap());
                                    return;
                                }
                                // Generate a unique request_id for this exec.
                                let request_id = uuid::Uuid::new_v4().to_string();

                                // Register a oneshot channel so the
                                // `mcp_exec_result` Tauri command can deliver
                                // the result back to this waiting thread.
                                let (tx, rx) = oneshot::channel::<serde_json::Value>();
                                {
                                    let mut pending = PENDING_EXEC.lock().unwrap_or_else(|e| e.into_inner());
                                    pending.insert(request_id.clone(), tx);
                                }

                                // Emit to the frontend. We deliberately do NOT
                                // call window.show()/set_focus() here: exec_in_tab
                                // usually reuses an already-connected tab, and
                                // forcing focus on every (often high-frequency)
                                // ssh_exec call yanks the window to the foreground
                                // while the user is interacting with it — the main
                                // cause of the "GUI freezes during MCP use" reports.
                                // open_connection still focuses the window (it is
                                // the action that actually opens a new tab).
                                let payload = serde_json::json!({
                                    "action": "exec_in_tab",
                                    "request_id": request_id,
                                    "connection_id": conn_id,
                                    "command": command,
                                    "timeout": timeout_secs,
                                    // Forwarded from the MCP server: the user already
                                    // granted "allow this session" — the frontend
                                    // skips its confirmation dialog.
                                    "session_allowed": cmd["session_allowed"].as_bool().unwrap_or(false),
                                    // Forwarded caller identity: the frontend keys
                                    // per-process terminal tabs by this (each MCP
                                    // client process gets its own persistent shell).
                                    "client_pid": cmd["client_pid"].as_u64().unwrap_or(0),
                                    "client_instance_id": cmd["client_instance_id"].as_str().unwrap_or(""),
                                });
                                if let Err(e) = ipc_handle.emit("mcp-gui-command", payload) {
                                    // Clean up the pending entry on emit failure.
                                    let mut pending = PENDING_EXEC.lock().unwrap_or_else(|e| e.into_inner());
                                    pending.remove(&request_id);
                                    let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"emit failed: {}\"}}", e);
                                    return;
                                }

                                // Detach the blocking wait into its own thread so
                                // this accept loop can immediately accept the next
                                // connection. Previously block_on() ran inline and
                                // a single long/hung exec froze every subsequent
                                // IPC request (open_connection, vault_status,
                                // other execs) behind it for up to timeout+10s.
                                let writer = match reader.get_ref().try_clone() {
                                    Ok(w) => w,
                                    Err(e) => {
                                        // Extremely rare (OS can't dup the socket).
                                        // Fall back to inline wait so the caller
                                        // still gets a response instead of a hang.
                                        log::warn!("[ipc] exec_in_tab cannot clone stream ({}); sync wait", e);
                                        let timeout = std::time::Duration::from_secs(timeout_secs + 10);
                                        let result = match tokio::runtime::Runtime::new() {
                                            Ok(rt) => rt.block_on(async move {
                                                match tokio::time::timeout(timeout, rx).await {
                                                    Ok(Ok(val)) => Some(val),
                                                    _ => None,
                                                }
                                            }),
                                            Err(e) => {
                                                log::error!("[ipc] exec_in_tab runtime: {e}");
                                                None
                                            }
                                        };
                                        match result {
                                            Some(result) => {
                                                let _ = writeln!(reader.get_mut(), "{}", result);
                                            }
                                            None => {
                                                let mut pending = PENDING_EXEC.lock().unwrap_or_else(|e| e.into_inner());
                                                pending.remove(&request_id);
                                                let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"exec timeout ({}s)\"}}", timeout_secs);
                                            }
                                        }
                                        return;
                                    }
                                };
                                std::thread::spawn(move || {
                                    let timeout = std::time::Duration::from_secs(timeout_secs + 10);
                                    let result = match tokio::runtime::Runtime::new() {
                                        Ok(rt) => rt.block_on(async move {
                                            match tokio::time::timeout(timeout, rx).await {
                                                Ok(Ok(val)) => Some(val),
                                                _ => None,
                                            }
                                        }),
                                        Err(e) => {
                                            log::error!("[ipc] exec_in_tab runtime: {e}");
                                            None
                                        }
                                    };
                                    match result {
                                        Some(result) => {
                                            let _ = writeln!(&writer, "{}", result);
                                        }
                                        None => {
                                            let mut pending = PENDING_EXEC.lock().unwrap_or_else(|e| e.into_inner());
                                            pending.remove(&request_id);
                                            let _ = writeln!(&writer, "{{\"ok\":false,\"error\":\"exec timeout ({}s)\"}}", timeout_secs);
                                        }
                                    }
                                });
                            }

                            // MCP detected a locked vault and is about to
                            // return a "请解锁" error to the AI. Bring the
                            // window to the front so the password gate is
                            // right in the user's face — without this the
                            // gate can sit in the background while the user
                            // wonders why the AI seems stuck.
                            // MCP needs a human decision for a DESTRUCTIVE
                            // file operation (upload overwrite / remove /
                            // rename / project transfer / zmodem upload).
                            //
                            // These used to confirm via a native
                            // MB_SYSTEMMODAL MessageBoxW raised from the MCP
                            // process. That dialog is invisible whenever the
                            // user is working inside MyShell — it grabs focus
                            // from behind the window they are looking at, and
                            // for irreversible operations (overwrite, delete)
                            // a missed dialog means a missed confirmation. So
                            // we render the same decision in the GUI, where it
                            // is already the established pattern for
                            // exec_in_tab commands, and keep the native box
                            // only as the headless fallback (handled by the
                            // MCP server when this action is unavailable).
                            //
                            // Returns {ok:true, decision:"allow"|"deny"|"session"}.
                            "mcp_confirm" => {
                                let operation = cmd["operation"].as_str().unwrap_or("").to_string();
                                let connection_name =
                                    cmd["connection_name"].as_str().unwrap_or("").to_string();
                                let detail = cmd["detail"].as_str().unwrap_or("").to_string();
                                if operation.is_empty() || connection_name.is_empty() || detail.is_empty() {
                                    let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"missing operation/connection_name/detail\"}}");
                                    return;
                                }
                                // A second prompt would replace the first and
                                // orphan its resolver in the frontend.
                                if ipc_handle
                                    .state::<PendingConfirm>()
                                    .busy
                                    .load(std::sync::atomic::Ordering::SeqCst)
                                {
                                    let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"another confirmation is already pending\"}}");
                                    return;
                                }
                                // The dialog is rendered by the frontend from
                                // the emitted event (same path as exec_in_tab);
                                // the reply comes back through the
                                // mcp_confirm_result Tauri command.
                                let client_instance_id = cmd["client_instance_id"].as_str().unwrap_or("").to_string();
                                if client_instance_id.is_empty() || client_instance_id.len() > 128 {
                                    let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"missing client_instance_id\"}}");
                                    return;
                                }
                                let scopes = cmd["scopes"].as_array().cloned().unwrap_or_default();
                                let mut resolved_scopes = Vec::new();
                                for scope in &scopes {
                                    let Some(connection_id) = mcp_resolve_connection_id(ipc_handle, scope.as_str().unwrap_or("")) else {
                                        let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"cannot resolve confirmation scope\"}}");
                                        return;
                                    };
                                    resolved_scopes.push(serde_json::Value::String(connection_id));
                                }
                                let request_id = uuid::Uuid::new_v4().to_string();
                                let (tx, rx) = tokio::sync::oneshot::channel::<String>();
                                {
                                    let state = ipc_handle.state::<PendingConfirm>();
                                    state.busy.store(true, std::sync::atomic::Ordering::SeqCst);
                                    let mut pending =
                                        state.map.lock().unwrap_or_else(|e| e.into_inner());
                                    pending.insert(request_id.clone(), tx);
                                }
                                if let Some(window) = ipc_handle.get_webview_window("main") {
                                    let _ = window.show();
                                    let _ = window.set_focus();
                                }
                                let payload = serde_json::json!({
                                    "action": "mcp_confirm",
                                    "request_id": request_id,
                                    "operation": operation,
                                    "connection_name": connection_name,
                                    "detail": detail,
                                    "scopes": resolved_scopes,
                                    "client_instance_id": client_instance_id,
                                });
                                if let Err(e) = ipc_handle.emit("mcp-gui-command", payload) {
                                    clear_pending_confirm(&ipc_handle, &request_id);
                                    let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"emit failed: {}\"}}", e);
                                    return;
                                }
                                // Wait on its own thread so the accept loop
                                // keeps serving other IPC traffic (a user may
                                // be watching several tabs while deciding).
                                let mut writer = match reader.get_ref().try_clone() {
                                    Ok(w) => w,
                                    Err(_) => {
                                        clear_pending_confirm(&ipc_handle, &request_id);
                                        let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"cannot clone socket\"}}");
                                        return;
                                    }
                                };
                                let confirm_app = ipc_handle.clone();
                                std::thread::spawn(move || {
                                    let decision = match tokio::runtime::Runtime::new() {
                                        Ok(rt) => rt.block_on(async move {
                                            tokio::time::timeout(
                                                std::time::Duration::from_secs(MCP_CONFIRM_TIMEOUT_SECS),
                                                rx,
                                            )
                                            .await
                                            .ok()
                                            .and_then(|r| r.ok())
                                        }),
                                        Err(_) => None,
                                    };
                                    clear_pending_confirm(&confirm_app, &request_id);
                                    match decision {
                                        Some(d) => {
                                            let _ = writeln!(writer, "{{\"ok\":true,\"decision\":\"{}\"}}", d);
                                        }
                                        None => {
                                            // No decision in time == DENY.
                                            // A timed-out confirmation must
                                            // never fall through to "allow":
                                            // for irreversible operations the
                                            // safe reading of "the user did
                                            // not say yes" is "no".
                                            let _ = writeln!(writer, "{{\"ok\":true,\"decision\":\"deny\"}}");
                                        }
                                    }
                                });
                            }

                            "focus_unlock" => {
                                if let Some(window) = ipc_handle.get_webview_window("main") {
                                    let _ = window.show();
                                    let _ = window.set_focus();
                                }
                                let _ = writeln!(reader.get_mut(), "{{\"ok\":true}}");
                            }

                            // MCP polls the GUI's vault state. Used by the
                            // MCP server's ensure_vault_ready gate: when a
                            // tool is called while the vault is still locked,
                            // the MCP server fails FAST (no silent waiting)
                            // after asking us to focus the unlock gate.
                            // Returns {ok, initialized, unlocked}.
                            "vault_status" => {
                                let app_state = ipc_handle.state::<AppState>();
                                let initialized = vault::is_initialized();
                                let unlocked = app_state
                                    .dek
                                    .lock()
                                    .map(|k| k.is_some())
                                    .unwrap_or(false);
                                let _ = writeln!(
                                    reader.get_mut(),
                                    "{{\"ok\":true,\"initialized\":{},\"unlocked\":{}}}",
                                    initialized, unlocked
                                );
                            }

                            // MCP asks the GUI to decrypt a connection's
                            // credentials (host, username, password, proxy,
                            // keys) using the vault DEK that the user has
                            // unlocked in the GUI. The MCP server itself no
                            // longer holds the DEK or a stored passphrase —
                            // this is the only way it can obtain credentials
                            // for headless SFTP operations. Returns the full
                            // decrypted ConnectionConfig as JSON.
                            "get_connection_secrets" => {
                                let conn_id = cmd["connection_id"].as_str().unwrap_or("").to_string();
                                if conn_id.is_empty() {
                                    let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"missing connection_id\"}}");
                                    return;
                                }
                                // Get AppState from the Tauri handle.
                                let app_state = ipc_handle.state::<AppState>();
                                // Decrypt using the GUI's DEK.
                                let dek_guard = match app_state.dek.lock() {
                                    Ok(g) => g,
                                    Err(e) => {
                                        let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"DEK 锁定: {}\"}}", e);
                                        return;
                                    }
                                };
                                let key = match dek_guard.as_ref() {
                                    Some(k) => k,
                                    None => {
                                        let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"保险库未解锁，请在 MyShell GUI 中输入主密码解锁\"}}");
                                        return;
                                    }
                                };
                                let db_guard = app_state.db.lock();
                                let db_conn = match db_guard {
                                    Ok(db) => db,
                                    Err(e) => {
                                        let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"数据库锁定: {}\"}}", e);
                                        return;
                                    }
                                };
                                match db::get_connection(&db_conn, key, &conn_id) {
                                    Ok(Some(mut config)) => {
                                        // Resolve credentials from the keyring. A read
                                        // failure must surface: collapsing it into
                                        // "password is None" is what made a missing
                                        // field look like a wrong password.
                                        if config.auth_method != "key" && config.password.is_none() {
                                            match secrets::get_password(&config.id, key) {
                                                Ok(pw) => config.password = pw.map(|s| s.to_string()),
                                                Err(e) => {
                                                    let err = serde_json::json!({
                                                        "ok": false,
                                                        "error": format!("读取密码失败: {e}"),
                                                    });
                                                    let _ = writeln!(reader.get_mut(), "{err}");
                                                    return;
                                                }
                                            }
                                        }
                                        if config.auth_method == "key"
                                            && !config.use_agent
                                            && config.key_passphrase.is_none()
                                        {
                                            match secrets::get_key_passphrase(&config.id, key) {
                                                Ok(pw) => {
                                                    config.key_passphrase = pw.map(|s| s.to_string())
                                                }
                                                Err(e) => {
                                                    let err = serde_json::json!({
                                                        "ok": false,
                                                        "error": format!("读取私钥口令失败: {e}"),
                                                    });
                                                    let _ = writeln!(reader.get_mut(), "{err}");
                                                    return;
                                                }
                                            }
                                        }
                                        if config.proxy_type != "none" && config.proxy_password.is_none() {
                                            match secrets::get_proxy_password(&config.id, key) {
                                                Ok(pw) => {
                                                    config.proxy_password = pw.map(|s| s.to_string())
                                                }
                                                Err(e) => {
                                                    let err = serde_json::json!({
                                                        "ok": false,
                                                        "error": format!("读取代理密码失败: {e}"),
                                                    });
                                                    let _ = writeln!(reader.get_mut(), "{err}");
                                                    return;
                                                }
                                            }
                                        }
                                        // `ConnectionConfig` marks every credential field
                                        // `skip_serializing` so it can never reach the
                                        // webview; `export_connection_json` re-adds them
                                        // explicitly. This response goes to the MCP server
                                        // over the authenticated local bridge (not to a
                                        // renderer), so a bare `to_value` here would
                                        // silently ship a password-less config.
                                        let private_key_pem = if config.auth_method == "key" {
                                            match db::get_private_key_pem(&db_conn, key, &config.id) {
                                                Ok(pem) => pem,
                                                Err(e) => {
                                                    let err = serde_json::json!({
                                                        "ok": false,
                                                        "error": format!("读取私钥失败: {e}"),
                                                    });
                                                    let _ = writeln!(reader.get_mut(), "{err}");
                                                    return;
                                                }
                                            }
                                        } else {
                                            None
                                        };
                                        let json_val = match export_connection_json(
                                            &config,
                                            private_key_pem.as_deref(),
                                        ) {
                                            Ok(v) => v,
                                            Err(e) => {
                                                let err = serde_json::json!({
                                                    "ok": false,
                                                    "error": format!("序列化连接配置失败: {e}"),
                                                });
                                                let _ = writeln!(reader.get_mut(), "{err}");
                                                return;
                                            }
                                        };
                                        let json = json_val.to_string();
                                        let _ = writeln!(reader.get_mut(), "{{\"ok\":true,\"config\":{}}}", json);
                                    }
                                    Ok(None) => {
                                        let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"未找到连接: {}\"}}", conn_id);
                                    }
                                    Err(e) => {
                                        let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"连接查找失败: {}\"}}", e);
                                    }
                                }
                            }

                            // MCP asks the GUI to capture a screenshot of a
                            // terminal tab. Emits an event to the frontend,
                            // which finds the terminal for this connection,
                            // captures the xterm buffer to a PNG data URL, saves
                            // it to the attachment directory, and calls
                            // mcp_exec_result with the file path. Blocks until
                            // the frontend responds (same pattern as
                            // exec_in_tab).
                            //
                            // Deliberately NO window.show()/set_focus(): a
                            // screenshot is a read-only capture of the tab's
                            // buffer, so it does not need the user's eyes on
                            // the window. exec_in_tab dropped the same focus
                            // call after users reported the window yanking
                            // itself to the foreground on every MCP call.
                            "screenshot_terminal" => {
                                let conn_id = cmd["connection_id"].as_str().unwrap_or("").to_string();
                                if conn_id.is_empty() {
                                    let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"missing connection_id\"}}");
                                    return;
                                }
                                let request_id = uuid::Uuid::new_v4().to_string();
                                let (tx, rx) = oneshot::channel::<serde_json::Value>();
                                {
                                    let mut pending = PENDING_EXEC.lock().unwrap_or_else(|e| e.into_inner());
                                    pending.insert(request_id.clone(), tx);
                                }
                                let payload = serde_json::json!({
                                    "action": "screenshot_terminal",
                                    "request_id": request_id,
                                    "connection_id": conn_id,
                                    // Optional filename tag from the MCP caller
                                    // (jump-host captures name the TARGET machine).
                                    "label": cmd["label"].as_str().unwrap_or(""),
                                });
                                if let Err(e) = ipc_handle.emit("mcp-gui-command", payload) {
                                    let mut pending = PENDING_EXEC.lock().unwrap_or_else(|e| e.into_inner());
                                    pending.remove(&request_id);
                                    let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"emit failed: {}\"}}", e);
                                    return;
                                }
                                // Detach the wait into its own thread, matching the
                                // exec_in_tab pattern, so a slow screenshot capture
                                // (e.g. a tab that's still connecting) doesn't stall
                                // the accept loop and block other IPC requests.
                                //
                                // 45s, NOT 20s: the frontend may have to open a NEW
                                // tab and wait for the SSH connection to finish
                                // before it can capture anything (up to 30s of
                                // polling), and the MCP client's read timeout is
                                // 50s — but a timeout here returns a STRUCTURED
                                // error, which is worse than a slightly longer
                                // wait. 45s covers the frontend's 30s budget plus
                                // capture + IPC round-trip with margin.
                                let timeout_secs_sc = 45u64;
                                let writer = match reader.get_ref().try_clone() {
                                    Ok(w) => w,
                                    Err(e) => {
                                        // Fall back to inline wait (rare).
                                        log::warn!("[ipc] screenshot cannot clone stream ({}); sync wait", e);
                                        let timeout = std::time::Duration::from_secs(timeout_secs_sc);
                                        let result = match tokio::runtime::Runtime::new() {
                                            Ok(rt) => rt.block_on(async move {
                                                match tokio::time::timeout(timeout, rx).await {
                                                    Ok(Ok(val)) => Some(val),
                                                    _ => None,
                                                }
                                            }),
                                            Err(e) => {
                                                log::error!("[ipc] screenshot runtime: {e}");
                                                None
                                            }
                                        };
                                        match result {
                                            Some(result) => {
                                                let _ = writeln!(reader.get_mut(), "{}", result);
                                            }
                                            None => {
                                                let mut pending = PENDING_EXEC.lock().unwrap_or_else(|e| e.into_inner());
                                                pending.remove(&request_id);
                                                let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"screenshot timeout ({}s)\"}}", timeout_secs_sc);
                                            }
                                        }
                                        return;
                                    }
                                };
                                std::thread::spawn(move || {
                                    let timeout = std::time::Duration::from_secs(timeout_secs_sc);
                                    let result = match tokio::runtime::Runtime::new() {
                                        Ok(rt) => rt.block_on(async move {
                                            match tokio::time::timeout(timeout, rx).await {
                                                Ok(Ok(val)) => Some(val),
                                                _ => None,
                                            }
                                        }),
                                        Err(e) => {
                                            log::error!("[ipc] screenshot runtime: {e}");
                                            None
                                        }
                                    };
                                    match result {
                                        Some(result) => {
                                            let _ = writeln!(&writer, "{}", result);
                                        }
                                        None => {
                                            let mut pending = PENDING_EXEC.lock().unwrap_or_else(|e| e.into_inner());
                                            pending.remove(&request_id);
                                            let _ = writeln!(&writer, "{{\"ok\":false,\"error\":\"screenshot timeout ({}s)\"}}", timeout_secs_sc);
                                        }
                                    }
                                });
                            }

                            // MCP reports a background `ssh_run` task's phase so
                            // the GUI can badge the connection's terminal tab.
                            // Fire-and-forget on the MCP side, so this just
                            // re-emits to the frontend and acks — a missing tab
                            // is not an error (the user may have closed it).
                            "mcp_activity" => {
                                // detail/result are truncated previews of a
                                // command and its output for the AI-activity
                                // panel. They are forwarded verbatim into the
                                // frontend's in-memory ring buffer; nothing is
                                // persisted here.
                                let mut payload = serde_json::json!({
                                    "action": "mcp_activity",
                                    "connection": cmd["connection"].as_str().unwrap_or(""),
                                    "connection_id": cmd["connection_id"].as_str().unwrap_or(""),
                                    "tool": cmd["tool"].as_str().unwrap_or(""),
                                    "channel": cmd["channel"].as_str().unwrap_or(""),
                                    "operation_id": cmd["operation_id"].as_str().unwrap_or(""),
                                    "status": cmd["status"].as_str().unwrap_or("running"),
                                    "client_pid": cmd["client_pid"].as_u64().unwrap_or(0),
                                    "client_instance_id": cmd["client_instance_id"].as_str().unwrap_or(""),
                                });
                                // Absent keys stay absent: the frontend merges
                                // the completion event onto the running one and
                                // must not have `undefined` fields replaced by
                                // null. `exit_code: null` is a real value
                                // (unknown) and is forwarded.
                                if let Some(obj) = payload.as_object_mut() {
                                    for key in [
                                        "detail",
                                        "result",
                                        "error",
                                        "exit_code",
                                        "duration_ms",
                                        "started_at",
                                    ] {
                                        let value = &cmd[key];
                                        if !value.is_null() {
                                            obj.insert(key.to_string(), value.clone());
                                        }
                                    }
                                }
                                match ipc_handle.emit("mcp-gui-command", payload) {
                                    Ok(_) => { let _ = writeln!(reader.get_mut(), "{{\"ok\":true}}"); }
                                    Err(e) => { let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"emit failed: {}\"}}", e); }
                                }
                            }
                            "exec_task_progress" => {
                                let payload = serde_json::json!({
                                    "action": "exec_task_progress",
                                    "connection_id": cmd["connection_id"].as_str().unwrap_or(""),
                                    // null = clear the badge; a short phase
                                    // string otherwise.
                                    "label": cmd["label"].clone(),
                                    "client_pid": cmd["client_pid"].as_u64().unwrap_or(0),
                                    "client_instance_id": cmd["client_instance_id"].as_str().unwrap_or(""),
                                });
                                match ipc_handle.emit("mcp-gui-command", payload) {
                                    Ok(_) => {
                                        let _ = writeln!(reader.get_mut(), "{{\"ok\":true}}");
                                    }
                                    Err(e) => {
                                        let _ = writeln!(
                                            reader.get_mut(),
                                            "{{\"ok\":false,\"error\":\"emit failed: {}\"}}",
                                            e
                                        );
                                    }
                                }
                            }

                            _ => {
                                let _ = writeln!(reader.get_mut(), "{{\"ok\":false,\"error\":\"unknown action: {}\"}}", action);
                            }
                        }
                }

/// Result of the bounded IPC line read.
enum IpcLine {
    Line(String),
    /// Line exceeded MAX_IPC_LINE_BYTES — respond 4xx-style and close.
    Oversize,
    /// Timeout / connection reset / clean EOF with no data.
    Closed,
}

/// Read one newline-terminated request without ever buffering more than
/// 1 MiB. Byte-at-a-time through the (already buffered) reader; a client
/// that never terminates its line hits the 5s socket timeout and is dropped.
fn read_ipc_line(reader: &mut std::io::BufReader<std::net::TcpStream>) -> IpcLine {
    use std::io::Read;

    const MAX_IPC_LINE_BYTES: usize = 1024 * 1024;
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => break, // EOF — process what we have (lenient)
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                buf.push(byte[0]);
                if buf.len() > MAX_IPC_LINE_BYTES {
                    return IpcLine::Oversize;
                }
            }
            Err(_) => return IpcLine::Closed, // timeout / reset
        }
    }
    if buf.is_empty() {
        return IpcLine::Closed;
    }
    match String::from_utf8(buf) {
        Ok(s) => IpcLine::Line(s),
        Err(_) => IpcLine::Closed,
    }
}

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|app_handle, event| {
        if let tauri::RunEvent::ExitRequested { .. } = event {
            GUI_SHUTTING_DOWN.store(true, std::sync::atomic::Ordering::SeqCst);
            drain_all_sessions(app_handle);
            // Clean up the IPC port file so a stale file doesn't mislead the
            // MCP server into thinking the GUI is still running.
            if let Some(dir) = paths::config_dir() {
                let port_file = dir.join("myshell").join("gui-ipc-port");
                let _ = std::fs::remove_file(port_file);
            }
        }
    });
}

/// Fire `Disconnect` on every live SSH session and drop all FTP sessions
/// so reader tasks can flush a graceful channel close before the process
/// dies. Called once on `ExitRequested`.
///
/// Why we no longer `thread::sleep` here: the previous implementation
/// blocked the Tauri main event loop for 500ms during exit, freezing the
/// window-close flow. Tauri's runtime will continue draining pending
/// async tasks (the channel reader coroutines) even after this callback
/// returns, and any still-open TCP sockets are reclaimed by the OS when
/// the process actually exits. The sleep traded UI responsiveness for a
/// marginal reduction in TIME_WAIT sockets that wasn't worth the freeze.
fn drain_all_sessions(app_handle: &tauri::AppHandle) {
    let Some(state) = app_handle.try_state::<AppState>() else {
        return;
    };
    let ssh_senders: Vec<_> = {
        let Ok(sessions) = state.ssh_sessions.lock() else {
            return;
        };
        sessions.values().map(|s| s.command_tx.clone()).collect()
    };
    let local_senders: Vec<_> = {
        let Ok(sessions) = state.local_sessions.lock() else {
            return;
        };
        sessions.values().map(|s| s.command_tx.clone()).collect()
    };
    let telnet_senders: Vec<_> = {
        let Ok(sessions) = state.telnet_sessions.lock() else {
            return;
        };
        sessions.values().map(|s| s.command_tx.clone()).collect()
    };
    let serial_senders: Vec<_> = {
        let Ok(sessions) = state.serial_sessions.lock() else {
            return;
        };
        sessions.values().map(|s| s.command_tx.clone()).collect()
    };
    let telnet_count = telnet_senders.len();
    let serial_count = serial_senders.len();
    let ftp_count = {
        let Ok(mut sessions) = state.ftp_sessions.lock() else {
            return;
        };
        let count = sessions.len();
        // Drop all FTP sockets synchronously — `AsyncFtpStream::quit` is
        // async and we can't await here. The drop closes the TCP socket;
        // the server's reader sees EOF and tears down.
        sessions.clear();
        count
    };
    if ftp_count == 0
        && ssh_senders.is_empty()
        && local_senders.is_empty()
        && telnet_count == 0
        && serial_count == 0
    {
        return;
    }
    eprintln!(
        "[exit] draining {} SSH + {} local + {} FTP + {} Telnet + {} serial session(s)",
        ssh_senders.len(), local_senders.len(), ftp_count, telnet_count, serial_count
    );
    for tx in &ssh_senders {
        let _ = tx.send(ssh::SessionCommand::Disconnect);
    }
    for tx in &local_senders {
        let _ = tx.send(local::LocalCommand::Disconnect);
    }
    for tx in &telnet_senders {
        let _ = tx.send(crate::telnet::TelnetCommand::Disconnect);
    }
    for tx in &serial_senders {
        let _ = tx.send(crate::serial::SerialCommand::Disconnect);
    }
}

#[cfg(test)]
mod export_dump_tests {
    use super::*;

    fn sample_connection() -> ConnectionConfig {
        serde_json::from_value(serde_json::json!({
            "id": "c1",
            "name": "prod",
            "host": "10.0.0.1",
            "port": 22,
            "username": "root",
            "auth_method": "key",
            "created_at": "0",
            "use_agent": false,
            "password": "pw",
            "key_passphrase": "kp",
            "proxy_password": "pp"
        }))
        .expect("sample connection")
    }

    /// 导出必须保留 ConnectionConfig 刻意跳过的四个字段；否则备份“成功”
    /// 但换机恢复时凭据全空。
    #[test]
    fn export_json_keeps_credentials_that_connection_config_skips() {
        let conn = sample_connection();
        // 前提：直接序列化 ConnectionConfig 确实丢掉这些字段。
        let plain = serde_json::to_value(&conn).expect("serialize");
        assert!(plain.get("password").is_none());
        assert!(plain.get("private_key_pem").is_none());

        let exported =
            export_connection_json(&conn, Some("-----BEGIN KEY-----")).expect("export");
        assert_eq!(exported["password"], "pw");
        assert_eq!(exported["key_passphrase"], "kp");
        assert_eq!(exported["proxy_password"], "pp");
        assert_eq!(exported["private_key_pem"], "-----BEGIN KEY-----");
        assert_eq!(exported["host"], "10.0.0.1");
    }

    /// 导出的 JSON 必须能被旧导入结构（ConnectionConfig）反序列化——备份格式
    /// 保持向后兼容，旧版本也能读新文件。
    #[test]
    fn export_json_still_imports_as_connection_config() {
        let conn = sample_connection();
        let exported = export_connection_json(&conn, Some("PEM")).expect("export");
        let back: ConnectionConfig = serde_json::from_value(exported).expect("import");
        assert_eq!(back.password.as_deref(), Some("pw"));
        assert_eq!(back.key_passphrase.as_deref(), Some("kp"));
        assert_eq!(back.private_key_pem.as_deref(), Some("PEM"));
        assert_eq!(back.proxy_password.as_deref(), Some("pp"));
        assert_eq!(back.id, "c1");
    }

    #[test]
    fn update_url_whitelist_allows_official_repos_only() {
        assert!(is_allowed_update_url(
            "https://gitee.com/argustang/myshell/releases/download/v2.27.2/MyShell_2.27.2_x64-setup.exe"
        ));
        assert!(is_allowed_update_url(
            "https://github.com/DearTang/myshell/releases/download/v2.27.2/MyShell_2.27.2_x64-setup.exe"
        ));
        assert!(!is_allowed_update_url(
            "http://gitee.com/argustang/myshell/releases/download/v2.27.2/MyShell.exe"
        ));
        assert!(!is_allowed_update_url(
            "https://evil.example.com/MyShell.exe"
        ));
        assert!(!is_allowed_update_url("file:///C:/Windows/System32/cmd.exe"));
    }

    #[test]
    fn update_install_path_rejects_arbitrary_or_missing_path() {
        assert!(validate_update_install_path("C:\\Windows\\notepad.exe", None).is_err());

        let tmp = std::env::temp_dir().join("myshell-update-test-dummy.exe");
        std::fs::write(&tmp, b"dummy").expect("write dummy");
        let tmp_str = tmp.to_string_lossy().to_string();

        assert!(validate_update_install_path("C:\\Windows\\notepad.exe", Some(&tmp)).is_err());
        assert_eq!(
            validate_update_install_path(&tmp_str, Some(&tmp)).expect("verified"),
            tmp
        );

        let _ = std::fs::remove_file(&tmp);
        assert!(validate_update_install_path(&tmp_str, Some(&tmp)).is_err());
    }
}

fn main() {
    run();
}
