use crate::crypto;
use crate::ConnectionConfig;
use rusqlite::{params, Connection, Result};
use std::path::PathBuf;

fn db_path() -> PathBuf {
    let mut path = crate::paths::config_dir().unwrap_or_else(|| PathBuf::from("."));
    path.push("myshell");
    std::fs::create_dir_all(&path).ok();
    path.push("connections.db");
    path
}

/// Open + initialize the on-disk SQLite DB. Fresh installs get the
/// encrypted-column schema directly; legacy installs are upgraded by
/// [`migrate_legacy_schema`] (v0.1 → v0.2) and [`migrate_to_vault`]
/// (v0.2 → vault) on subsequent launches.
pub fn init_db() -> Result<Connection> {
    init_db_at(&db_path())
}

/// Same as [`init_db`] but against an explicit path.
///
/// Exists so the pragmas and the schema can be exercised on a throwaway
/// database by the tests below — `init_db` hardcodes the user's real
/// `connections.db`, which a test must never touch.
pub fn init_db_at(path: &std::path::Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let conn = Connection::open(path)?;
    // PRAGMAs. These were never set, and SQLite's defaults are hostile to
    // this app's topology: THREE processes (GUI, CLI, MCP) hold the same file
    // open for the entire session — the MCP server is a long-lived stdio
    // server — while `init_db` itself WRITES on every start (CREATE TABLE IF
    // NOT EXISTS + the ALTER probes below).
    //
    //   * busy_timeout = 0 (the default) means an immediate SQLITE_BUSY with
    //     no retry. Saving a connection while the MCP server happened to be
    //     reading surfaced to the user as "database is locked", and an MCP
    //     server starting mid-write hit the same error and died at
    //     `std::process::exit(1)`, taking every agent tool offline.
    //   * WAL lets readers and one writer coexist instead of serialising, and
    //     survives the multi-process layout.
    //   * foreign_keys is OFF by default in SQLite, which meant the
    //     `ON DELETE CASCADE` declared on ai_supplier_models was a constraint
    //     that silently did not exist.
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    // IF NOT EXISTS: existing tables are left alone. The vault migration
    // (run after unlock) is responsible for transforming an existing
    // connections table from plaintext to encrypted columns.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS connections (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            host_enc TEXT,
            port INTEGER NOT NULL DEFAULT 22,
            username_enc TEXT,
            auth_method TEXT NOT NULL DEFAULT 'password',
            use_agent INTEGER NOT NULL DEFAULT 0,
            jump_connection_id TEXT,
            private_key_pem_enc TEXT,
            private_key_path_enc TEXT,
            conn_type TEXT NOT NULL DEFAULT 'ssh',
            group_path TEXT NOT NULL DEFAULT '/',
            ftp_tls TEXT NOT NULL DEFAULT 'none',
            ftp_passive INTEGER NOT NULL DEFAULT 1,
            proxy_type TEXT NOT NULL DEFAULT 'none',
            proxy_host_enc TEXT,
            proxy_port INTEGER,
            proxy_username TEXT,
            shell_path TEXT,
            shell_args TEXT,
            init_command TEXT,
            created_at TEXT NOT NULL,
            terminal_font TEXT,
            address_family TEXT NOT NULL DEFAULT 'auto',
            connect_timeout_secs INTEGER,
            keepalive_interval_secs INTEGER,
            app_keepalive_secs INTEGER,
            suppress_tmout INTEGER NOT NULL DEFAULT 0,
            serial_baud_rate INTEGER,
            serial_data_bits INTEGER,
            serial_parity TEXT,
            serial_stop_bits INTEGER,
            serial_flow_control TEXT
        );
        CREATE TABLE IF NOT EXISTS known_hosts (
            host TEXT NOT NULL,
            port INTEGER NOT NULL DEFAULT 22,
            fingerprint TEXT NOT NULL,
            key_type TEXT NOT NULL,
            first_seen TEXT NOT NULL,
            public_key TEXT NOT NULL DEFAULT '',
            PRIMARY KEY (host, port)
        );
        CREATE TABLE IF NOT EXISTS folders (
            path TEXT PRIMARY KEY,
            created_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS connection_options (
            connection_id  TEXT PRIMARY KEY REFERENCES connections(id) ON DELETE CASCADE,
            proxy_command  TEXT,
            forward_agent  INTEGER NOT NULL DEFAULT 0,
            otp_secret_enc TEXT,
            otp_kind       TEXT NOT NULL DEFAULT 'totp',
            cert_pub_enc   TEXT
        );
        CREATE TABLE IF NOT EXISTS command_history (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            connection_id TEXT    NOT NULL,
            command       TEXT    NOT NULL,
            pinned        INTEGER NOT NULL DEFAULT 0,
            created_at    TEXT    NOT NULL,
            pinned_at     TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_cmd_history_conn ON command_history(connection_id);
        CREATE INDEX IF NOT EXISTS idx_cmd_history_pinned ON command_history(connection_id, pinned, pinned_at DESC);
        CREATE TABLE IF NOT EXISTS quick_commands (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            connection_id TEXT,
            label         TEXT    NOT NULL,
            command       TEXT    NOT NULL,
            sort_order    INTEGER NOT NULL DEFAULT 0,
            created_at    TEXT    NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_qc_conn ON quick_commands(connection_id);
        CREATE INDEX IF NOT EXISTS idx_qc_sort ON quick_commands(connection_id, sort_order, id);
        -- Port forwarding rules (SSH tunnels). Deliberately PLAINTEXT: host
        -- names and ports expose internal topology, same sensitivity class as
        -- proxy_type — and the rule must be readable before the vault is
        -- unlocked so the settings panel can list them. Secrets never live
        -- here; the referenced connection's credentials stay in the keyring.
        -- direction: 'local' (-L, we listen, server connects to target) or
        -- 'remote' (-R, server listens, we connect to target).
        CREATE TABLE IF NOT EXISTS port_forwards (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            connection_id TEXT NOT NULL,
            direction TEXT NOT NULL DEFAULT 'local',
            bind_host TEXT NOT NULL DEFAULT '127.0.0.1',
            bind_port INTEGER NOT NULL,
            target_host TEXT NOT NULL,
            target_port INTEGER NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_fwd_conn ON port_forwards(connection_id);
        -- AI assistant: single-row config (CHECK id=1 forces it). api_key_enc
        -- holds a crypto::encrypt_with_key blob (AES-256-GCM, base64); never
        -- plaintext. Provider/model/baseUrl/temperature are non-secret.
        CREATE TABLE IF NOT EXISTS ai_settings (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            provider    TEXT NOT NULL DEFAULT 'claude',
            model       TEXT,
            base_url    TEXT,
            api_key_enc TEXT,
            proxy_url   TEXT,
            temperature REAL NOT NULL DEFAULT 0.7,
            context_redaction INTEGER NOT NULL DEFAULT 1
        );
        CREATE TABLE IF NOT EXISTS ai_conversations (
            id            TEXT PRIMARY KEY,
            connection_id TEXT,
            role          TEXT NOT NULL,
            content       TEXT NOT NULL,
            created_at    TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_ai_conv_conn ON ai_conversations(connection_id, created_at);

        -- Multi-model support: stores user-created + preset model configurations.
        CREATE TABLE IF NOT EXISTS ai_models (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            name         TEXT NOT NULL,
            provider     TEXT NOT NULL DEFAULT 'openai',
            model_id     TEXT NOT NULL,
            base_url     TEXT,
            api_key_enc  TEXT,
            proxy_url    TEXT,
            temperature  REAL NOT NULL DEFAULT 0.7,
            is_preset    INTEGER NOT NULL DEFAULT 0,
            is_enabled   INTEGER NOT NULL DEFAULT 1,
            sort_order   INTEGER NOT NULL DEFAULT 0,
            created_at   TEXT NOT NULL DEFAULT (datetime('now'))
        );
        -- Per-supplier model list: each ai_models row (supplier) can have N models.
        -- ai_models.model_id remains the primary/default model for backward compat;
        -- additional models live here.
        CREATE TABLE IF NOT EXISTS ai_supplier_models (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            supplier_id  INTEGER NOT NULL,
            model_id     TEXT NOT NULL,
            label        TEXT,
            sort_order   INTEGER NOT NULL DEFAULT 0,
            FOREIGN KEY (supplier_id) REFERENCES ai_models(id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_supplier_models_sid ON ai_supplier_models(supplier_id, sort_order);"
    )?;
    // AI proxy_url column — idempotent ALTER for installs that already
    // created ai_settings without it (CREATE IF NOT EXISTS won't add it).
    if !column_exists(&conn, "ai_settings", "proxy_url") {
        conn.execute("ALTER TABLE ai_settings ADD COLUMN proxy_url TEXT", [])?;
    }
    // active_model_id — points to ai_models.id; NULL means use legacy
    // ai_settings fields (backward compat with pre-multi-model installs).
    if !column_exists(&conn, "ai_settings", "active_model_id") {
        conn.execute(
            "ALTER TABLE ai_settings ADD COLUMN active_model_id INTEGER",
            [],
        )?;
    }
    // active_model_string — the specific model_id selected within the active
    // supplier. NULL/empty = fall back to ai_models.model_id.
    if !column_exists(&conn, "ai_settings", "context_redaction") {
        let _ = conn.execute(
            "ALTER TABLE ai_settings ADD COLUMN context_redaction INTEGER NOT NULL DEFAULT 1",
            [],
        );
    }
    if !column_exists(&conn, "ai_settings", "active_model_string") {
        conn.execute(
            "ALTER TABLE ai_settings ADD COLUMN active_model_string TEXT",
            [],
        )?;
    }
    // is_enabled — whether this supplier is selectable in the AI chat picker.
    // Default 1 (enabled) so pre-existing suppliers stay usable.
    if !column_exists(&conn, "ai_models", "is_enabled") {
        conn.execute(
            "ALTER TABLE ai_models ADD COLUMN is_enabled INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    // command_enc / content_enc — AES-GCM ciphertext columns for stored
    // command text. Terminal commands often embed tokens or inline secrets;
    // they now live encrypted under the vault DEK (migrated at unlock —
    // see `migrate_plaintext_history`). The plaintext `command` column stays
    // NOT NULL for schema compat but is written as ''.
    if !column_exists(&conn, "command_history", "command_enc") {
        conn.execute(
            "ALTER TABLE command_history ADD COLUMN command_enc TEXT",
            [],
        )?;
    }
    if !column_exists(&conn, "quick_commands", "command_enc") {
        conn.execute("ALTER TABLE quick_commands ADD COLUMN command_enc TEXT", [])?;
    }
    if !column_exists(&conn, "connection_options", "cert_pub_enc") {
        conn.execute("ALTER TABLE connection_options ADD COLUMN cert_pub_enc TEXT", [])?;
    }
    if !column_exists(&conn, "ai_settings", "context_redaction") {
        conn.execute(
            "ALTER TABLE ai_settings ADD COLUMN context_redaction INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    Ok(conn)
}

/// Returns true if `table.column` exists. SQLite has no
/// `ALTER TABLE ... ADD COLUMN IF NOT EXISTS`, so we probe PRAGMA.
fn column_exists(conn: &Connection, table: &str, column: &str) -> bool {
    let sql = format!("PRAGMA table_info({})", table);
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let names = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .ok()
        .map(|rows| rows.filter_map(|r| r.ok()).collect::<Vec<_>>())
        .unwrap_or_default();
    names.iter().any(|n| n == column)
}

/// v0.1 → v0.2 schema upgrade. Drops plaintext `password` column (already
/// migrated to keyring), renames `group_name` → `group_path` with leading
/// slash, adds conn_type/ftp_tls/ftp_passive. Idempotent. Wrapped in a
/// transaction so a mid-migration crash leaves the schema consistent.
pub fn migrate_legacy_schema(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    if column_exists(&tx, "connections", "password") {
        tx.execute("ALTER TABLE connections DROP COLUMN password", [])?;
        log::info!("[db] dropped legacy password column");
    }

    if column_exists(&tx, "connections", "group_name") {
        tx.execute(
            "ALTER TABLE connections ADD COLUMN group_path_new TEXT NOT NULL DEFAULT '/'",
            [],
        )?;
        tx.execute(
            "UPDATE connections SET group_path_new = \
             CASE WHEN group_name IS NULL OR group_name = '' THEN '/' \
             ELSE '/' || group_name END",
            [],
        )?;
        tx.execute("ALTER TABLE connections DROP COLUMN group_name", [])?;
        tx.execute(
            "ALTER TABLE connections RENAME COLUMN group_path_new TO group_path",
            [],
        )?;
        log::info!("[db] migrated group_name -> group_path");
    }

    if !column_exists(&tx, "connections", "conn_type") {
        tx.execute(
            "ALTER TABLE connections ADD COLUMN conn_type TEXT NOT NULL DEFAULT 'ssh'",
            [],
        )?;
    }
    if !column_exists(&tx, "connections", "ftp_tls") {
        tx.execute(
            "ALTER TABLE connections ADD COLUMN ftp_tls TEXT NOT NULL DEFAULT 'none'",
            [],
        )?;
    }
    if !column_exists(&tx, "connections", "ftp_passive") {
        tx.execute(
            "ALTER TABLE connections ADD COLUMN ftp_passive INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }

    // Proxy support columns (v0.2 → v0.3). Idempotent — existing installs
    // get the columns added with safe defaults; new installs have them via
    // init_db's CREATE TABLE.
    if !column_exists(&tx, "connections", "proxy_type") {
        tx.execute(
            "ALTER TABLE connections ADD COLUMN proxy_type TEXT NOT NULL DEFAULT 'none'",
            [],
        )?;
    }
    if !column_exists(&tx, "connections", "proxy_host_enc") {
        tx.execute("ALTER TABLE connections ADD COLUMN proxy_host_enc TEXT", [])?;
    }
    if !column_exists(&tx, "connections", "proxy_port") {
        tx.execute("ALTER TABLE connections ADD COLUMN proxy_port INTEGER", [])?;
    }
    if !column_exists(&tx, "connections", "proxy_username") {
        tx.execute("ALTER TABLE connections ADD COLUMN proxy_username TEXT", [])?;
    }

    // Local terminal shell config (added for conn_type='local'). Plain
    // columns — a shell executable path isn't a secret, same treatment as
    // conn_type/ftp_tls/proxy_type. Idempotent.
    if !column_exists(&tx, "connections", "shell_path") {
        tx.execute("ALTER TABLE connections ADD COLUMN shell_path TEXT", [])?;
    }
    if !column_exists(&tx, "connections", "shell_args") {
        tx.execute("ALTER TABLE connections ADD COLUMN shell_args TEXT", [])?;
    }
    if !column_exists(&tx, "connections", "init_command") {
        tx.execute("ALTER TABLE connections ADD COLUMN init_command TEXT", [])?;
    }
    // Per-connection terminal font override (nullable; NULL = use global).
    if !column_exists(&tx, "connections", "terminal_font") {
        tx.execute("ALTER TABLE connections ADD COLUMN terminal_font TEXT", [])?;
    }
    // Soft-delete timestamp (nullable; NULL = active, ISO timestamp = moved to
    // the recycle bin). A deleted connection stays in the table so it can be
    // restored; get_all_connections filters on `deleted_at IS NULL`.
    if !column_exists(&tx, "connections", "deleted_at") {
        tx.execute("ALTER TABLE connections ADD COLUMN deleted_at TEXT", [])?;
    }
    // Advanced connection options (SSH/SFTP). address_family defaults to 'auto'
    // (NOT NULL, mirrors proxy_type); the two timeouts are nullable (NULL = use
    // the built-in 10s connect / 15s keepalive defaults). Idempotent.
    if !column_exists(&tx, "connections", "address_family") {
        tx.execute(
            "ALTER TABLE connections ADD COLUMN address_family TEXT NOT NULL DEFAULT 'auto'",
            [],
        )?;
    }
    if !column_exists(&tx, "connections", "connect_timeout_secs") {
        tx.execute(
            "ALTER TABLE connections ADD COLUMN connect_timeout_secs INTEGER",
            [],
        )?;
    }
    if !column_exists(&tx, "connections", "keepalive_interval_secs") {
        tx.execute(
            "ALTER TABLE connections ADD COLUMN keepalive_interval_secs INTEGER",
            [],
        )?;
    }
    if !column_exists(&tx, "connections", "app_keepalive_secs") {
        tx.execute(
            "ALTER TABLE connections ADD COLUMN app_keepalive_secs INTEGER",
            [],
        )?;
    }
    if !column_exists(&tx, "connections", "suppress_tmout") {
        tx.execute(
            "ALTER TABLE connections ADD COLUMN suppress_tmout INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
        // Preserve pre-decoupling behavior: the TMOUT injection used to be
        // gated on app_keepalive_secs>0, so connections already using app
        // keepalive were getting it. Backfill suppress_tmout=1 for those so
        // decoupling doesn't silently drop their TMOUT suppression.
        tx.execute(
            "UPDATE connections SET suppress_tmout = 1 WHERE app_keepalive_secs > 0",
            [],
        )?;
    }

    if !column_exists(&tx, "known_hosts", "public_key") {
        tx.execute("ALTER TABLE known_hosts ADD COLUMN public_key TEXT NOT NULL DEFAULT ''", [])?;
    }

    tx.execute(
        "CREATE TABLE IF NOT EXISTS folders (path TEXT PRIMARY KEY, created_at TEXT NOT NULL)",
        [],
    )?;

    // known_hosts: the original schema used `host` as the sole primary key,
    // so the same hostname reachable on two different ports (e.g. 22 internal
    // + 2222 jump host) shared one fingerprint slot — swapping ports
    // silently invalidated the trusted entry, opening a MITM window. Rebuild
    // the table with a composite (host, port) PK when upgrading from the old
    // shape. Existing rows default to port 22.
    if !column_exists(&tx, "known_hosts", "port") {
        tx.execute_batch(
            "ALTER TABLE known_hosts RENAME TO known_hosts_old_v1;
             CREATE TABLE known_hosts (
                 host TEXT NOT NULL,
                 port INTEGER NOT NULL DEFAULT 22,
                 fingerprint TEXT NOT NULL,
                 key_type TEXT NOT NULL,
                 first_seen TEXT NOT NULL,
                 public_key TEXT NOT NULL DEFAULT '',
                 PRIMARY KEY (host, port)
             );
             INSERT INTO known_hosts (host, port, fingerprint, key_type, first_seen, public_key)
                 SELECT host, 22, fingerprint, key_type, first_seen, '' FROM known_hosts_old_v1;
             DROP TABLE known_hosts_old_v1;",
        )?;
        log::info!("[db] known_hosts: rebuilt with (host, port) primary key");
    }

    for (column, ddl) in [
        ("serial_baud_rate", "INTEGER"),
        ("serial_data_bits", "INTEGER"),
        ("serial_parity", "TEXT"),
        ("serial_stop_bits", "INTEGER"),
        ("serial_flow_control", "TEXT"),
    ] {
        if !column_exists(&tx, "connections", column) {
            tx.execute(&format!("ALTER TABLE connections ADD COLUMN {} {}", column, ddl), [])?;
        }
    }

    if !column_exists(&tx, "connections", "use_agent") {
        tx.execute("ALTER TABLE connections ADD COLUMN use_agent INTEGER NOT NULL DEFAULT 0", [])?;
    }
    if !column_exists(&tx, "connections", "jump_connection_id") {
        tx.execute("ALTER TABLE connections ADD COLUMN jump_connection_id TEXT", [])?;
    }

    tx.commit()?;
    Ok(())
}

/// v0.2 → vault schema upgrade: encrypt host/username/private_key_path in
/// place under the user's master key, then drop the plaintext columns.
/// Idempotent — if `host_enc` already exists, returns Ok(0). Wrapped in a
/// transaction so a mid-migration crash leaves the plaintext intact.
///
/// `key` is the already-derived master key from `setup_vault`. Caller
/// guarantees it's correct (verifier check happens before this runs).
pub fn migrate_to_vault(conn: &mut Connection, key: &[u8; 32]) -> Result<usize> {
    // Fresh install (init_db created host_enc directly) or already migrated.
    if column_exists(conn, "connections", "host_enc") {
        // But there's an edge case: an install that already had the legacy
        // `host` column from a v0.2 install pre-vault, then ran init_db on
        // a vault build for the first time — IF NOT EXISTS skips column
        // creation, so we still have plaintext `host` alongside a missing
        // `host_enc`. Detect that: if both `host` and `host_enc` are missing,
        // we're a fresh install. If `host` exists, we need to migrate.
        if !column_exists(conn, "connections", "host") {
            return Ok(0);
        }
    }

    // Ensure encrypted columns exist (idempotent — they may already be
    // present from init_db on a fresh install that nonetheless also has
    // legacy `host` from a previous binary version).
    if !column_exists(conn, "connections", "host_enc") {
        conn.execute("ALTER TABLE connections ADD COLUMN host_enc TEXT", [])?;
    }
    if !column_exists(conn, "connections", "username_enc") {
        conn.execute("ALTER TABLE connections ADD COLUMN username_enc TEXT", [])?;
    }
    if !column_exists(conn, "connections", "private_key_pem_enc") {
        conn.execute(
            "ALTER TABLE connections ADD COLUMN private_key_pem_enc TEXT",
            [],
        )?;
    }
    if !column_exists(conn, "connections", "private_key_path_enc") {
        conn.execute(
            "ALTER TABLE connections ADD COLUMN private_key_path_enc TEXT",
            [],
        )?;
    }

    // Read all plaintext rows in one pass, then write encrypted versions
    // in a single transaction. Doing it row-by-row with autocommit would
    // be O(n) fsyncs — bad for users with hundreds of connections.
    let tx = conn.transaction()?;
    let mut select = tx.prepare("SELECT id, host, username, private_key_path FROM connections")?;
    // Collect strictly: a row whose columns cannot be decoded (a BLOB host, a
    // non-UTF-8 path from a Linux-era v0.2 install, any FromSqlConversionFailure)
    // must ABORT the migration, not be skipped.
    //
    // This used to be `filter_map(|r| r.ok())`, which dropped such rows
    // silently — and the function then went on to DROP the plaintext columns for
    // the WHOLE table. The skipped row's host, username and key path were
    // therefore permanently destroyed, directly contradicting this function's
    // own doc comment ("wrapped in a transaction so a mid-migration crash leaves
    // the plaintext intact").
    let rows: Vec<(String, Option<String>, Option<String>, Option<String>)> = select
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(select);

    // Sanity check against the table itself: if we somehow read fewer rows than
    // exist, do NOT proceed to drop the plaintext columns.
    let total: i64 = tx.query_row("SELECT COUNT(*) FROM connections", [], |r| r.get(0))?;
    if rows.len() as i64 != total {
        return Err(rusqlite::Error::InvalidQuery);
    }

    let mut migrated = 0;
    for (id, host, username, key_path) in rows {
        let host_enc = host
            .as_ref()
            .map(|h| crypto::encrypt_with_key(key, h.as_bytes()))
            .transpose()
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
        let user_enc = username
            .as_ref()
            .map(|u| crypto::encrypt_with_key(key, u.as_bytes()))
            .transpose()
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;

        // Try to read the key file as PEM so we can store content (not just
        // path). If the file is gone or unreadable, fall back to encrypting
        // the path itself — connection will fail at SSH time with a clear
        // "missing key" error, but the row is preserved.
        let (pem_enc, path_enc) = match key_path.as_ref() {
            Some(p) if !p.is_empty() => match std::fs::read_to_string(p) {
                Ok(pem) => (
                    crypto::encrypt_with_key(key, pem.as_bytes())
                        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?
                        .into(),
                    None,
                ),
                Err(_) => (
                    None,
                    crypto::encrypt_with_key(key, p.as_bytes())
                        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?
                        .into(),
                ),
            },
            _ => (None, None),
        };

        tx.execute(
            "UPDATE connections SET host_enc = ?2, username_enc = ?3,
                private_key_pem_enc = ?4, private_key_path_enc = ?5
             WHERE id = ?1",
            params![id, host_enc, user_enc, pem_enc, path_enc],
        )?;
        migrated += 1;
    }

    // Drop plaintext columns now that every row has encrypted equivalents.
    // SQLite 3.35+ supports DROP COLUMN; rusqlite 0.32 bundled has 3.45+.
    if column_exists(&tx, "connections", "host") {
        tx.execute("ALTER TABLE connections DROP COLUMN host", [])?;
    }
    if column_exists(&tx, "connections", "username") {
        tx.execute("ALTER TABLE connections DROP COLUMN username", [])?;
    }
    if column_exists(&tx, "connections", "private_key_path") {
        tx.execute("ALTER TABLE connections DROP COLUMN private_key_path", [])?;
    }
    tx.commit()?;
    log::info!("[db] vault migration: {} rows encrypted", migrated);
    Ok(migrated)
}

// ============ known_hosts ============

pub fn get_known_host(
    conn: &Connection,
    host: &str,
    port: u16,
) -> Result<Option<(String, String)>> {
    let mut stmt = conn
        .prepare("SELECT fingerprint, key_type FROM known_hosts WHERE host = ?1 AND port = ?2")?;
    let mut rows = stmt.query_map(params![host, port], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    match rows.next() {
        Some(row) => Ok(Some(row?)),
        None => Ok(None),
    }
}

pub fn set_known_host(
    conn: &Connection,
    host: &str,
    port: u16,
    fingerprint: &str,
    key_type: &str,
    first_seen: &str,
) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO known_hosts (host, port, fingerprint, key_type, first_seen, public_key)
         VALUES (?1, ?2, ?3, ?4, ?5, '')",
        params![host, port, fingerprint, key_type, first_seen],
    )?;
    Ok(())
}

pub fn set_known_host_with_key(
    conn: &Connection,
    host: &str,
    port: u16,
    fingerprint: &str,
    key_type: &str,
    first_seen: &str,
    public_key: &str,
) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO known_hosts (host, port, fingerprint, key_type, first_seen, public_key)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![host, port, fingerprint, key_type, first_seen, public_key],
    )?;
    Ok(())
}

/// Full known_hosts export, including the actual OpenSSH public-key blob.
pub fn get_known_host_export(conn: &Connection) -> Result<Vec<crate::known_hosts::KnownHostExportRecord>> {
    let mut stmt = conn.prepare(
        "SELECT host, port, key_type, public_key, fingerprint, first_seen FROM known_hosts ORDER BY host, port",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(crate::known_hosts::KnownHostExportRecord {
            host: row.get(0)?,
            port: row.get(1)?,
            key_type: row.get(2)?,
            public_key: row.get(3)?,
            fingerprint: row.get(4)?,
            first_seen: row.get(5)?,
        })
    })?;
    rows.collect()
}

/// Forget the stored host key for (host, port). The next connect re-runs
/// trust-on-first-use and accepts whatever key the server then presents.
/// Used by the "重置主机密钥信任" action to recover after a legitimate
/// server-side host-key change (reinstall / regenerated host keys) that
/// would otherwise be rejected forever as a potential MITM.
pub fn delete_known_host(conn: &Connection, host: &str, port: u16) -> Result<()> {
    conn.execute(
        "DELETE FROM known_hosts WHERE host = ?1 AND port = ?2",
        params![host, port],
    )?;
    Ok(())
}

/// Whether AI outbound context redaction is enabled (default true, also when
/// no ai_settings row exists yet or the DB read fails).
pub fn ai_context_redaction_enabled(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT COALESCE(context_redaction, 1) FROM ai_settings WHERE id = 1",
        [],
        |r| r.get::<_, i64>(0),
    )
    .map(|v| v != 0)
    .unwrap_or(true)
}

pub fn set_ai_context_redaction(conn: &Connection, enabled: bool) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO ai_settings (id, context_redaction) VALUES (1, ?1)",
        params![if enabled { 1i64 } else { 0i64 }],
    )?;
    conn.execute(
        "UPDATE ai_settings SET context_redaction = ?1 WHERE id = 1",
        params![if enabled { 1i64 } else { 0i64 }],
    )?;
    Ok(())
}

// ============ Connections CRUD ============
//
// All read/write paths take `key: &[u8; 32]` and encrypt/decrypt at the
// column boundary. Callers in main.rs are responsible for surfacing
// "vault 未解锁" if master_key is None — these functions panic on a missing
// key (caller bug, not a user-facing condition).

pub fn get_all_connections(conn: &Connection, key: &[u8; 32]) -> Result<Vec<ConnectionConfig>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, host_enc, port, username_enc, auth_method, private_key_pem_enc,
                private_key_path_enc, conn_type, group_path, ftp_tls, ftp_passive,
                proxy_type, proxy_host_enc, proxy_port, proxy_username, shell_path, shell_args, init_command, created_at, terminal_font,
                address_family, connect_timeout_secs, keepalive_interval_secs, suppress_tmout, use_agent, jump_connection_id, serial_baud_rate, serial_data_bits, serial_parity, serial_stop_bits, serial_flow_control
         FROM connections WHERE deleted_at IS NULL ORDER BY group_path, name"
    )?;

    // Pull every column out of the Row inside the closure — we can't return
    // a `&Row` reference because rusqlite ties Row to the Statement lifetime.
    // Own all the values up front; decrypt outside the closure.
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,          // id
            row.get::<_, String>(1)?,          // name
            row.get::<_, Option<String>>(2)?,  // host_enc
            row.get::<_, i64>(3)?,             // port (read as i64 for u16 conversion)
            row.get::<_, Option<String>>(4)?,  // username_enc
            row.get::<_, String>(5)?,          // auth_method
            row.get::<_, Option<String>>(6)?,  // pem_enc
            row.get::<_, String>(8)?,          // conn_type
            row.get::<_, String>(9)?,          // group_path
            row.get::<_, String>(10)?,         // ftp_tls
            row.get::<_, i64>(11)?,            // ftp_passive
            row.get::<_, String>(12)?,         // proxy_type
            row.get::<_, Option<String>>(13)?, // proxy_host_enc
            row.get::<_, Option<i64>>(14)?,    // proxy_port
            row.get::<_, Option<String>>(15)?, // proxy_username
            row.get::<_, Option<String>>(16)?, // shell_path
            row.get::<_, Option<String>>(17)?, // shell_args
            row.get::<_, Option<String>>(18)?, // init_command
            row.get::<_, String>(19)?,         // created_at
            row.get::<_, Option<String>>(20)?, // terminal_font
            row.get::<_, String>(21)?,         // address_family
            row.get::<_, Option<i64>>(22)?,    // connect_timeout_secs
            row.get::<_, Option<i64>>(23)?,    // keepalive_interval_secs
            row.get::<_, i64>(24)?,            // suppress_tmout
            row.get::<_, i64>(25)?,            // use_agent
            row.get::<_, Option<String>>(26)?, // jump_connection_id
            row.get::<_, Option<i64>>(27)?,    // serial_baud_rate
            row.get::<_, Option<i64>>(28)?,    // serial_data_bits
            row.get::<_, Option<String>>(29)?, // serial_parity
            row.get::<_, Option<i64>>(30)?,    // serial_stop_bits
            row.get::<_, Option<String>>(31)?, // serial_flow_control
        ))
    })?;

    let mut configs = Vec::new();
    for row in rows {
        let (
            id,
            name,
            host_enc,
            port_i,
            user_enc,
            auth_method,
            pem_enc,
            conn_type,
            group_path,
            ftp_tls,
            ftp_passive,
            proxy_type,
            proxy_host_enc,
            proxy_port_i,
            proxy_username,
            shell_path,
            shell_args,
            init_command,
            created_at,
            terminal_font,
            address_family,
            connect_timeout_i,
            keepalive_interval_i,
            suppress_tmout_i,
            use_agent_i,
            jump_connection_id,
            serial_baud_rate_i,
            serial_data_bits_i,
            serial_parity,
            serial_stop_bits_i,
            serial_flow_control,
        ) = row?;
        let host = decrypt_field(key, host_enc)?.unwrap_or_default();
        let username = decrypt_field(key, user_enc)?.unwrap_or_default();
        // Deliberately NOT decrypted: this feeds `get_connections`, whose result
        // is serialized straight to the webview. Presence is all the UI needs —
        // the PEM itself is loaded at connect time (see `get_private_key_pem`).
        let has_private_key = pem_enc.is_some();
        let proxy_host = decrypt_field(key, proxy_host_enc)?;
        let port: u16 = port_i.try_into().map_err(|_| {
            rusqlite::Error::FromSqlConversionFailure(
                3,
                rusqlite::types::Type::Integer,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "端口号超出 0..=65535 范围",
                )),
            )
        })?;
        let proxy_port = proxy_port_i.and_then(|p| p.try_into().ok());
        let connect_timeout_secs = connect_timeout_i.and_then(|v| v.try_into().ok());
        let keepalive_interval_secs = keepalive_interval_i.and_then(|v| v.try_into().ok());
        let suppress_tmout = suppress_tmout_i != 0;
        configs.push(ConnectionConfig {
            id,
            name,
            host,
            port,
            username,
            auth_method,
            password: None,
            key_passphrase: None,
            private_key_pem: None,
            has_private_key,
            clear_private_key: false,
            conn_type,
            group_path,
            ftp_tls,
            ftp_passive: ftp_passive != 0,
            proxy_type,
            proxy_host,
            proxy_port,
            proxy_username,
            shell_path,
            shell_args,
            init_command,
            proxy_password: None, // resolved from keyring by caller
            created_at,
            terminal_font,
            address_family,
            connect_timeout_secs,
            keepalive_interval_secs,
            suppress_tmout,
            use_agent: use_agent_i != 0,
            jump_connection_id,
            proxy_command: None,
            forward_agent: false,
            otp_secret: None,
            clear_otp: false,
            has_otp: false,
            otp_kind: "totp".to_string(),
            certificate_pub: None,
            clear_certificate: false,
            has_certificate: false,
            jump_config: None,
            serial_baud_rate: serial_baud_rate_i.and_then(|v| u32::try_from(v).ok()),
            serial_data_bits: serial_data_bits_i.and_then(|v| u8::try_from(v).ok()),
            serial_parity,
            serial_stop_bits: serial_stop_bits_i.and_then(|v| u8::try_from(v).ok()),
            serial_flow_control,
        });
    }
    let options = load_connection_options(conn);
    for cfg in &mut configs {
        if let Some(o) = options.get(&cfg.id) {
            cfg.proxy_command = o.proxy_command.clone();
            cfg.forward_agent = o.forward_agent;
            cfg.has_otp = o.has_otp;
            cfg.otp_kind = o.otp_kind.clone();
            cfg.has_certificate = o.has_certificate;
        }
    }
    Ok(configs)
}

/// Like `get_all_connections` but returns only plaintext columns
/// (id, name, conn_type, group_path). Encrypted fields (host, username,
/// passwords, keys) are left empty. This lets the MCP server resolve a
/// connection name/IP → id WITHOUT needing the DEK — the security model is
/// that MCP never holds decryption capability; all credential use happens
/// inside the GUI process where the user has unlocked the vault.
///
/// `host` is also returned empty because it is encrypted (`host_enc`).
/// Name-based lookup still works (name is plaintext). IP-based lookup is
/// NOT possible with this function (IPs are in the encrypted host column).
pub fn get_all_connections_plaintext(conn: &Connection) -> Result<Vec<ConnectionConfig>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, conn_type, group_path FROM connections WHERE deleted_at IS NULL ORDER BY name",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?, // id
            row.get::<_, String>(1)?, // name
            row.get::<_, String>(2)?, // conn_type
            row.get::<_, String>(3)?, // group_path
        ))
    })?;
    let mut configs = Vec::new();
    for row in rows {
        let (id, name, conn_type, group_path) = row?;
        configs.push(ConnectionConfig {
            id,
            name,
            host: String::new(), // encrypted — not available without DEK
            port: 0,
            username: String::new(), // encrypted
            auth_method: String::new(),
            password: None,
            key_passphrase: None,
            private_key_pem: None,
            has_private_key: false,
            clear_private_key: false,
            conn_type,
            group_path,
            ftp_tls: String::new(),
            ftp_passive: false,
            proxy_type: String::new(),
            proxy_host: None,
            proxy_port: None,
            proxy_username: None,
            shell_path: None,
            shell_args: None,
            init_command: None,
            proxy_password: None,
            created_at: String::new(),
            terminal_font: None,
            address_family: String::new(),
            connect_timeout_secs: None,
            keepalive_interval_secs: None,
            suppress_tmout: false,
            use_agent: false,
            jump_connection_id: None,
            proxy_command: None,
            forward_agent: false,
            otp_secret: None,
            clear_otp: false,
            has_otp: false,
            otp_kind: "totp".to_string(),
            certificate_pub: None,
            clear_certificate: false,
            has_certificate: false,
            jump_config: None,
            serial_baud_rate: None,
            serial_data_bits: None,
            serial_parity: None,
            serial_stop_bits: None,
            serial_flow_control: None,
        });
    }
    Ok(configs)
}

#[derive(Clone, Debug, Default)]
pub struct ConnectionOptions {
    pub proxy_command: Option<String>,
    pub forward_agent: bool,
    pub has_otp: bool,
    pub otp_kind: String,
    pub has_certificate: bool,
}

pub fn load_connection_options(
    conn: &Connection,
) -> std::collections::HashMap<String, ConnectionOptions> {
    use std::collections::HashMap;
    let mut map = HashMap::new();
    let Ok(mut stmt) = conn.prepare(
        "SELECT connection_id, proxy_command, forward_agent, otp_secret_enc IS NOT NULL, otp_kind, cert_pub_enc IS NOT NULL FROM connection_options",
    ) else {
        return map;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, i64>(5)?,
        ))
    }) else {
        return map;
    };
    for row in rows.flatten() {
        map.insert(
            row.0,
            ConnectionOptions {
                proxy_command: row.1.filter(|s| !s.trim().is_empty()),
                forward_agent: row.2 != 0,
                has_otp: row.3 != 0,
                otp_kind: if row.4.is_empty() { "totp".into() } else { row.4 },
                has_certificate: row.5 != 0,
            },
        );
    }
    map
}

/// Decrypt the stored OTP seed for a connection, returning (secret, kind).
pub fn get_connection_otp(
    conn: &Connection,
    key: &[u8; 32],
    connection_id: &str,
) -> Result<Option<(String, String)>> {
    let row = conn.query_row(
        "SELECT otp_secret_enc, otp_kind FROM connection_options WHERE connection_id = ?1 AND otp_secret_enc IS NOT NULL",
        params![connection_id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    );
    match row {
        Ok((enc, kind)) => {
            let secret = decrypt_field(key, Some(enc))?
                .unwrap_or_default();
            if secret.is_empty() {
                Ok(None)
            } else {
                Ok(Some((secret, if kind.is_empty() { "totp".into() } else { kind })))
            }
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn save_connection_otp(
    conn: &Connection,
    key: &[u8; 32],
    connection_id: &str,
    secret: &str,
    kind: &str,
) -> Result<()> {
    let enc = crypto::encrypt_with_key(key, secret.as_bytes())
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
    conn.execute(
        "INSERT INTO connection_options (connection_id, otp_secret_enc, otp_kind) VALUES (?1, ?2, ?3)
         ON CONFLICT(connection_id) DO UPDATE SET otp_secret_enc = excluded.otp_secret_enc, otp_kind = excluded.otp_kind",
        params![connection_id, enc, if kind.is_empty() { "totp" } else { kind }],
    )?;
    Ok(())
}

/// Decrypt the stored OpenSSH certificate for a connection.
pub fn get_connection_certificate(
    conn: &Connection,
    key: &[u8; 32],
    connection_id: &str,
) -> Result<Option<String>> {
    let row = conn.query_row(
        "SELECT cert_pub_enc FROM connection_options WHERE connection_id = ?1 AND cert_pub_enc IS NOT NULL",
        params![connection_id],
        |r| r.get::<_, String>(0),
    );
    match row {
        Ok(enc) => {
            let cert = decrypt_field(key, Some(enc))?.unwrap_or_default();
            if cert.is_empty() {
                Ok(None)
            } else {
                Ok(Some(cert))
            }
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn save_connection_certificate(
    conn: &Connection,
    key: &[u8; 32],
    connection_id: &str,
    cert: &str,
) -> Result<()> {
    let enc = crypto::encrypt_with_key(key, cert.as_bytes())
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
    conn.execute(
        "INSERT INTO connection_options (connection_id, cert_pub_enc) VALUES (?1, ?2)
         ON CONFLICT(connection_id) DO UPDATE SET cert_pub_enc = excluded.cert_pub_enc",
        params![connection_id, enc],
    )?;
    Ok(())
}

pub fn delete_connection_certificate(conn: &Connection, connection_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE connection_options SET cert_pub_enc = NULL WHERE connection_id = ?1",
        params![connection_id],
    )?;
    Ok(())
}

pub fn delete_connection_otp(conn: &Connection, connection_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE connection_options SET otp_secret_enc = NULL WHERE connection_id = ?1",
        params![connection_id],
    )?;
    Ok(())
}

pub fn save_connection(conn: &Connection, key: &[u8; 32], config: &ConnectionConfig) -> Result<()> {
    let host_enc = crypto::encrypt_with_key(key, config.host.as_bytes())
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
    let user_enc = crypto::encrypt_with_key(key, config.username.as_bytes())
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
    // A missing PEM means "the caller didn't send one", NOT "delete the stored
    // key". The frontend no longer receives the PEM
    // (`ConnectionConfig::private_key_pem` is `skip_serializing`), so an
    // ordinary edit of a key-auth connection arrives with an empty PEM — the
    // previous mapping wrote NULL and silently destroyed the user's key on
    // every save. Keeping the existing blob is strictly the safe direction: a
    // leftover key stays encrypted at rest and unused, a deleted one is gone.
    let pem_enc = if config.clear_private_key {
        // Explicit ✕ in the dialog — the only path that deletes a key.
        None
    } else {
        match config.private_key_pem.as_ref() {
            Some(p) if !p.is_empty() => Some(
                crypto::encrypt_with_key(key, p.as_bytes())
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?,
            ),
            _ if !config.id.is_empty() => {
                let mut stmt =
                    conn.prepare("SELECT private_key_pem_enc FROM connections WHERE id = ?1")?;
                let existing: Option<String> = stmt
                    .query_row(params![config.id], |r| r.get(0))
                    .ok()
                    .flatten();
                existing
            }
            _ => None,
        }
    };
    // Proxy host encryption — same scheme as host. Empty proxy_host is stored
    // as NULL (proxy_type='none' case usually).
    let proxy_host_enc = match config.proxy_host.as_ref() {
        Some(h) if !h.is_empty() => Some(
            crypto::encrypt_with_key(key, h.as_bytes())
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?,
        ),
        _ => None,
    };

    conn.execute(
        "INSERT OR REPLACE INTO connections
            (id, name, host_enc, port, username_enc, auth_method, private_key_pem_enc,
             private_key_path_enc, conn_type, group_path, ftp_tls, ftp_passive,
             proxy_type, proxy_host_enc, proxy_port, proxy_username, shell_path, shell_args, init_command, created_at, terminal_font,
             address_family, connect_timeout_secs, keepalive_interval_secs, suppress_tmout, use_agent, jump_connection_id, serial_baud_rate, serial_data_bits, serial_parity, serial_stop_bits, serial_flow_control)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31)",
        params![
            config.id,
            config.name,
            host_enc,
            config.port,
            user_enc,
            config.auth_method,
            pem_enc,
            config.conn_type,
            config.group_path,
            config.ftp_tls,
            config.ftp_passive as i64,
            config.proxy_type,
            proxy_host_enc,
            config.proxy_port.map(|p| p as i64),
            config.proxy_username,
            config.shell_path,
            config.shell_args,
            config.init_command,
            config.created_at,
            config.terminal_font,
            config.address_family,
            config.connect_timeout_secs.map(|v| v as i64),
            config.keepalive_interval_secs.map(|v| v as i64),
            config.suppress_tmout as i64,
            config.use_agent as i64,
            config.jump_connection_id,
            config.serial_baud_rate.map(|v| v as i64),
            config.serial_data_bits.map(|v| v as i64),
            config.serial_parity,
            config.serial_stop_bits.map(|v| v as i64),
            config.serial_flow_control,
        ],
    )?;
    let proxy_cmd = config
        .proxy_command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    conn.execute(
        "INSERT INTO connection_options (connection_id, proxy_command, forward_agent) VALUES (?1, ?2, ?3)
         ON CONFLICT(connection_id) DO UPDATE SET proxy_command = excluded.proxy_command, forward_agent = excluded.forward_agent",
        params![config.id, proxy_cmd, config.forward_agent as i64],
    )?;
    Ok(())
}

pub fn get_connection(
    conn: &Connection,
    key: &[u8; 32],
    id: &str,
) -> Result<Option<ConnectionConfig>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, host_enc, port, username_enc, auth_method, private_key_pem_enc,
                private_key_path_enc, conn_type, group_path, ftp_tls, ftp_passive,
                proxy_type, proxy_host_enc, proxy_port, proxy_username, shell_path, shell_args, init_command, created_at, terminal_font,
                address_family, connect_timeout_secs, keepalive_interval_secs, suppress_tmout, use_agent, jump_connection_id, serial_baud_rate, serial_data_bits, serial_parity, serial_stop_bits, serial_flow_control
         FROM connections WHERE id = ?1 AND deleted_at IS NULL"
    )?;
    let mut rows = stmt.query_map(params![id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, String>(8)?,
            row.get::<_, String>(9)?,
            row.get::<_, String>(10)?,
            row.get::<_, i64>(11)?,
            row.get::<_, String>(12)?,         // proxy_type
            row.get::<_, Option<String>>(13)?, // proxy_host_enc
            row.get::<_, Option<i64>>(14)?,    // proxy_port
            row.get::<_, Option<String>>(15)?, // proxy_username
            row.get::<_, Option<String>>(16)?, // shell_path
            row.get::<_, Option<String>>(17)?, // shell_args
            row.get::<_, Option<String>>(18)?, // init_command
            row.get::<_, String>(19)?,         // created_at
            row.get::<_, Option<String>>(20)?, // terminal_font
            row.get::<_, String>(21)?,         // address_family
            row.get::<_, Option<i64>>(22)?,    // connect_timeout_secs
            row.get::<_, Option<i64>>(23)?,    // keepalive_interval_secs
            row.get::<_, i64>(24)?,            // suppress_tmout
            row.get::<_, i64>(25)?,            // use_agent
            row.get::<_, Option<String>>(26)?, // jump_connection_id
            row.get::<_, Option<i64>>(27)?,    // serial_baud_rate
            row.get::<_, Option<i64>>(28)?,    // serial_data_bits
            row.get::<_, Option<String>>(29)?, // serial_parity
            row.get::<_, Option<i64>>(30)?,    // serial_stop_bits
            row.get::<_, Option<String>>(31)?, // serial_flow_control
        ))
    })?;
    match rows.next() {
        Some(Ok((
            id,
            name,
            host_enc,
            port_i,
            user_enc,
            auth_method,
            pem_enc,
            conn_type,
            group_path,
            ftp_tls,
            ftp_passive,
            proxy_type,
            proxy_host_enc,
            proxy_port_i,
            proxy_username,
            shell_path,
            shell_args,
            init_command,
            created_at,
            terminal_font,
            address_family,
            connect_timeout_i,
            keepalive_interval_i,
            suppress_tmout_i,
            use_agent_i,
            jump_connection_id,
            serial_baud_rate_i,
            serial_data_bits_i,
            serial_parity,
            serial_stop_bits_i,
            serial_flow_control,
        ))) => {
            let host = decrypt_field(key, host_enc)?.unwrap_or_default();
            let username = decrypt_field(key, user_enc)?.unwrap_or_default();
            // Same as get_all_connections: a read path that can reach the
            // frontend must not decrypt the key.
            let has_private_key = pem_enc.is_some();
            let proxy_host = decrypt_field(key, proxy_host_enc)?;
            let port: u16 = port_i.try_into().map_err(|_| {
                rusqlite::Error::FromSqlConversionFailure(
                    3,
                    rusqlite::types::Type::Integer,
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "端口号超出 0..=65535 范围",
                    )),
                )
            })?;
            let proxy_port = proxy_port_i.and_then(|p| p.try_into().ok());
            let connect_timeout_secs = connect_timeout_i.and_then(|v| v.try_into().ok());
            let keepalive_interval_secs = keepalive_interval_i.and_then(|v| v.try_into().ok());
            let suppress_tmout = suppress_tmout_i != 0;
            let opts = load_connection_options(conn).remove(&id);
            Ok(Some(ConnectionConfig {
                id: id.clone(),
                name,
                host,
                port,
                username,
                auth_method,
                password: None,
                key_passphrase: None,
                private_key_pem: None,
                has_private_key,
                clear_private_key: false,
                conn_type,
                group_path,
                ftp_tls,
                ftp_passive: ftp_passive != 0,
                proxy_type,
                proxy_host,
                proxy_port,
                proxy_username,
                shell_path,
                shell_args,
                init_command,
                proxy_password: None,
                created_at,
                terminal_font,
                address_family,
                connect_timeout_secs,
                keepalive_interval_secs,
                suppress_tmout,
                use_agent: use_agent_i != 0,
                jump_connection_id,
                proxy_command: opts.as_ref().and_then(|o| o.proxy_command.clone()),
                forward_agent: opts.as_ref().is_some_and(|o| o.forward_agent),
                otp_secret: None,
                clear_otp: false,
                has_otp: opts.as_ref().is_some_and(|o| o.has_otp),
                otp_kind: opts
                    .as_ref()
                    .map(|o| o.otp_kind.clone())
                    .unwrap_or_else(|| "totp".to_string()),
                certificate_pub: None,
                clear_certificate: false,
                has_certificate: opts.as_ref().is_some_and(|o| o.has_certificate),
                jump_config: None,
                serial_baud_rate: serial_baud_rate_i.and_then(|v| u32::try_from(v).ok()),
                serial_data_bits: serial_data_bits_i.and_then(|v| u8::try_from(v).ok()),
                serial_parity,
                serial_stop_bits: serial_stop_bits_i.and_then(|v| u8::try_from(v).ok()),
                serial_flow_control,
            }))
        }
        Some(Err(e)) => Err(e),
        None => Ok(None),
    }
}

pub fn connection_name_exists(conn: &Connection, name: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM connections WHERE name = ?1",
        params![name],
        |row| row.get(0),
    )?;
    Ok(n > 0)
}

/// Soft-delete a connection: stamp `deleted_at` instead of removing the row,
/// so it can be restored from the recycle bin. quick_commands and command_history
/// are intentionally left intact (restore needs them). Returns the ids of any
/// previously-soft-deleted connections that were auto-purged to respect the
/// 30-row cap — the caller must clean their keyring entries.
pub fn delete_connection(conn: &Connection, id: &str) -> Result<Vec<String>> {
    let tx = conn.unchecked_transaction()?;
    let now = now_iso();
    tx.execute(
        "UPDATE connections SET deleted_at = ?1 WHERE id = ?2 AND deleted_at IS NULL",
        params![now, id],
    )?;
    // Enforce the recycle-bin cap: keep at most 30 soft-deleted rows. The 30th
    // newest by deleted_at is the cutoff; anything older is hard-deleted. We
    // collect their ids first so the caller can purge their keyring entries.
    let purge_ids = collect_overflow_deleted(&tx, 30)?;
    for pid in &purge_ids {
        tx.execute("DELETE FROM connections WHERE id = ?1", params![pid])?;
        tx.execute(
            "DELETE FROM quick_commands WHERE connection_id = ?1",
            params![pid],
        )?;
    }
    tx.commit()?;
    Ok(purge_ids)
}

/// Hard-delete a single connection by id (used by purge_connection). Also drops
/// its per-server quick_commands and command history. Does NOT touch the
/// keyring — the caller owns that cleanup (it needs the keyring crate, not the
/// db module).
///
/// command_history is included deliberately: the history is encrypted exactly
/// because it commonly embeds tokens and passwords, and a hard-deleted
/// connection left its rows unreachable (the clear-history action requires a
/// live connection) yet never reclaimed.
pub fn hard_delete_connection(conn: &Connection, id: &str) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM command_history WHERE connection_id = ?1",
        params![id],
    )?;
    tx.execute(
        "DELETE FROM quick_commands WHERE connection_id = ?1",
        params![id],
    )?;
    tx.execute("DELETE FROM connections WHERE id = ?1", params![id])?;
    tx.commit()?;
    Ok(())
}

/// Hard-delete every soft-deleted connection. Returns their ids so the caller
/// can purge keyring entries (the db module has no keyring dependency).
pub fn purge_all_deleted(conn: &Connection) -> Result<Vec<String>> {
    let tx = conn.unchecked_transaction()?;
    let ids: Vec<String> = tx
        .prepare("SELECT id FROM connections WHERE deleted_at IS NOT NULL")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for id in &ids {
        // command_history too. These rows are encrypted precisely because the
        // history often embeds tokens and passwords; leaving them behind after
        // a hard delete made them unreachable (the per-connection clear action
        // needs a live connection) yet never reclaimed — retained forever with
        // no way to erase them.
        tx.execute(
            "DELETE FROM command_history WHERE connection_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM quick_commands WHERE connection_id = ?1",
            params![id],
        )?;
    }
    tx.execute("DELETE FROM connections WHERE deleted_at IS NOT NULL", [])?;
    tx.commit()?;
    Ok(ids)
}

/// Restore a soft-deleted connection: clear its `deleted_at`. Its group_path is
/// left as-is, but since the folder it lived under may have been deleted, the
/// frontend's buildTree will surface it under its (possibly orphaned) path or
/// root — either way it's visible and usable again.
pub fn restore_connection(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "UPDATE connections SET deleted_at = NULL WHERE id = ?1",
        params![id],
    )?;
    Ok(())
}

/// All soft-deleted connections, newest-deleted first, with their deleted_at
/// timestamp. Returns (config, deleted_at) tuples; main.rs pairs these into the
/// serde `DeletedConnection` the frontend consumes.
pub fn get_deleted_connections(
    conn: &Connection,
    key: &[u8; 32],
) -> Result<Vec<(ConnectionConfig, String)>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, host_enc, port, username_enc, auth_method, private_key_pem_enc,
                private_key_path_enc, conn_type, group_path, ftp_tls, ftp_passive,
                proxy_type, proxy_host_enc, proxy_port, proxy_username, shell_path, shell_args, init_command, created_at, terminal_font,
                address_family, connect_timeout_secs, keepalive_interval_secs, suppress_tmout, use_agent, jump_connection_id, serial_baud_rate, serial_data_bits, serial_parity, serial_stop_bits, serial_flow_control, deleted_at
         FROM connections WHERE deleted_at IS NOT NULL ORDER BY deleted_at DESC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, String>(8)?,
            row.get::<_, String>(9)?,
            row.get::<_, String>(10)?,
            row.get::<_, i64>(11)?,
            row.get::<_, String>(12)?,
            row.get::<_, Option<String>>(13)?,
            row.get::<_, Option<i64>>(14)?,
            row.get::<_, Option<String>>(15)?,
            row.get::<_, Option<String>>(16)?,
            row.get::<_, Option<String>>(17)?,
            row.get::<_, Option<String>>(18)?,
            row.get::<_, String>(19)?,
            row.get::<_, Option<String>>(20)?,
            row.get::<_, String>(21)?,      // address_family
            row.get::<_, Option<i64>>(22)?, // connect_timeout_secs
            row.get::<_, Option<i64>>(23)?, // keepalive_interval_secs
            row.get::<_, i64>(24)?,         // suppress_tmout
            row.get::<_, i64>(25)?,         // use_agent
            row.get::<_, Option<String>>(26)?, // jump_connection_id
            row.get::<_, Option<i64>>(27)?,    // serial_baud_rate
            row.get::<_, Option<i64>>(28)?,    // serial_data_bits
            row.get::<_, Option<String>>(29)?, // serial_parity
            row.get::<_, Option<i64>>(30)?,    // serial_stop_bits
            row.get::<_, Option<String>>(31)?, // serial_flow_control
            row.get::<_, String>(32)?,      // deleted_at
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (
            id,
            name,
            host_enc,
            port_i,
            user_enc,
            auth_method,
            pem_enc,
            conn_type,
            group_path,
            ftp_tls,
            ftp_passive,
            proxy_type,
            proxy_host_enc,
            proxy_port_i,
            proxy_username,
            shell_path,
            shell_args,
            init_command,
            created_at,
            terminal_font,
            address_family,
            connect_timeout_i,
            keepalive_interval_i,
            suppress_tmout_i,
            use_agent_i,
            jump_connection_id,
            serial_baud_rate_i,
            serial_data_bits_i,
            serial_parity,
            serial_stop_bits_i,
            serial_flow_control,
            deleted_at,
        ) = row?;
        let host = decrypt_field(key, host_enc)?.unwrap_or_default();
        let username = decrypt_field(key, user_enc)?.unwrap_or_default();
        let has_private_key = pem_enc.is_some();
        let proxy_host = decrypt_field(key, proxy_host_enc)?;
        let port: u16 = port_i.try_into().map_err(|_| {
            rusqlite::Error::FromSqlConversionFailure(
                3,
                rusqlite::types::Type::Integer,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "端口号超出 0..=65535 范围",
                )),
            )
        })?;
        let proxy_port = proxy_port_i.and_then(|p| p.try_into().ok());
        let connect_timeout_secs = connect_timeout_i.and_then(|v| v.try_into().ok());
        let keepalive_interval_secs = keepalive_interval_i.and_then(|v| v.try_into().ok());
        let suppress_tmout = suppress_tmout_i != 0;
        let config = ConnectionConfig {
            id,
            name,
            host,
            port,
            username,
            auth_method,
            password: None,
            key_passphrase: None,
            private_key_pem: None,
            has_private_key,
            clear_private_key: false,
            conn_type,
            group_path,
            ftp_tls,
            ftp_passive: ftp_passive != 0,
            proxy_type,
            proxy_host,
            proxy_port,
            proxy_username,
            shell_path,
            shell_args,
            init_command,
            proxy_password: None,
            created_at,
            terminal_font,
            address_family,
            connect_timeout_secs,
            keepalive_interval_secs,
            suppress_tmout,
            use_agent: use_agent_i != 0,
            jump_connection_id,
            proxy_command: None,
            forward_agent: false,
            otp_secret: None,
            clear_otp: false,
            has_otp: false,
            otp_kind: "totp".to_string(),
            certificate_pub: None,
            clear_certificate: false,
            has_certificate: false,
            jump_config: None,
            serial_baud_rate: serial_baud_rate_i.and_then(|v| u32::try_from(v).ok()),
            serial_data_bits: serial_data_bits_i.and_then(|v| u8::try_from(v).ok()),
            serial_parity,
            serial_stop_bits: serial_stop_bits_i.and_then(|v| u8::try_from(v).ok()),
            serial_flow_control,
        };
        out.push((config, deleted_at));
    }
    Ok(out)
}

/// Return the ids of soft-deleted connections beyond the cap (the oldest
/// `cap`-excess rows by deleted_at), ready to be hard-deleted. Helper for the
/// 30-row cap enforcement.
fn collect_overflow_deleted(tx: &Connection, cap: usize) -> Result<Vec<String>> {
    // Count first; skip the subquery work when under cap.
    let total: i64 = tx.query_row(
        "SELECT COUNT(*) FROM connections WHERE deleted_at IS NOT NULL",
        [],
        |row| row.get(0),
    )?;
    if (total as usize) <= cap {
        return Ok(Vec::new());
    }
    // Order ASC so the oldest come first; skip the newest `cap`, hard-delete
    // the rest.
    let mut stmt = tx.prepare(
        "SELECT id FROM connections WHERE deleted_at IS NOT NULL ORDER BY deleted_at ASC",
    )?;
    // Collect strictly: a silently-skipped id here would let the caller
    // hard-delete that connection's DB row without ever purging its keyring
    // entry, leaving an orphaned credential behind forever.
    let all: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(all.into_iter().skip(cap).collect())
}

fn now_iso() -> String {
    // RFC3339/ISO8601 UTC, lexicographically sortable (older < newer), which
    // makes ORDER BY deleted_at a simple string sort.
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Build a fixed-width UTC timestamp without pulling in chrono just for
    // this. Days-since-epoch → Y/M/D via the civil-from-days algorithm.
    let days = (secs / 86400) as i64;
    let (y, m, d) = civil_from_days(days);
    let s = secs % 86400;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        s / 3600,
        (s / 60) % 60,
        s % 60
    )
}

/// Howard Hinnant's civil-from-days: days since 1970-01-01 → (year, month, day).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ============ Folders ============

pub fn list_folders(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT path FROM folders ORDER BY path")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub fn save_folder(conn: &Connection, path: &str, created_at: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO folders (path, created_at) VALUES (?1, ?2)",
        params![path, created_at],
    )?;
    Ok(())
}

/// Outcome of a folder cascade-delete: what was soft-deleted (connections,
/// available for restore) and what had to be hard-purged to respect the
/// recycle-bin cap (ids whose keyring entries the caller must now clean).
pub struct FolderDeleteOutcome {
    /// Connections soft-deleted into the recycle bin (restoreable).
    pub soft_deleted_conn_ids: Vec<String>,
    /// Connections hard-purged (beyond the 30-row cap) — caller cleans keyring.
    pub purged_conn_ids: Vec<String>,
    /// Folder rows physically deleted (this folder + descendants).
    pub folders_deleted: i64,
}

/// Cascade-delete a folder AND everything under it in one transaction-safe
/// pass. Connections whose group_path is `path` or beneath it are SOFT-deleted
/// (stamped deleted_at) so they land in the recycle bin and can be restored —
/// per the requirement that folder deletion must include its connections.
/// Every folder at/under `path` is physically dropped from the folders table.
/// The 30-row recycle-bin cap is enforced here too: overflow connections are
/// hard-deleted and their ids returned for keyring cleanup.
pub fn delete_folder_recursive(conn: &Connection, path: &str) -> Result<FolderDeleteOutcome> {
    let pattern = like_prefix_pattern(path);
    let tx = conn.unchecked_transaction()?;
    let now = now_iso();

    // Collect the connection ids we're about to soft-delete (for the outcome),
    // then stamp them deleted_at. Only currently-active rows are touched.
    let conn_ids: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM connections
             WHERE (group_path = ?1 OR group_path LIKE ?2 ESCAPE '\\') AND deleted_at IS NULL",
        )?;
        let mapped = stmt.query_map(params![path, pattern], |row| row.get::<_, String>(0))?;
        let mut v = Vec::new();
        for r in mapped {
            v.push(r?);
        }
        v
    };
    tx.execute(
        "UPDATE connections SET deleted_at = ?1
         WHERE (group_path = ?2 OR group_path LIKE ?3 ESCAPE '\\') AND deleted_at IS NULL",
        params![now, path, pattern],
    )?;

    // Enforce the recycle-bin cap (same as delete_connection).
    let purged_conn_ids = collect_overflow_deleted(&tx, 30)?;
    for pid in &purged_conn_ids {
        tx.execute("DELETE FROM connections WHERE id = ?1", params![pid])?;
        tx.execute(
            "DELETE FROM quick_commands WHERE connection_id = ?1",
            params![pid],
        )?;
    }

    // Drop this folder + all descendants physically.
    let folders_deleted = tx.execute(
        "DELETE FROM folders WHERE path = ?1 OR path LIKE ?2 ESCAPE '\\'",
        params![path, pattern],
    )? as i64;

    tx.commit()?;
    Ok(FolderDeleteOutcome {
        soft_deleted_conn_ids: conn_ids,
        purged_conn_ids,
        folders_deleted,
    })
}

/// Rename a connection by id. `name` is a plaintext column (unlike host/user
/// which are encrypted), so this is a single UPDATE with no key needed — safe
/// to expose as a lightweight rename without re-saving the whole encrypted row.
pub fn rename_connection(conn: &Connection, id: &str, new_name: &str) -> Result<()> {
    conn.execute(
        "UPDATE connections SET name = ?1 WHERE id = ?2",
        params![new_name, id],
    )?;
    Ok(())
}

pub fn rename_folder(conn: &Connection, old_path: &str, new_path: &str) -> Result<()> {
    // Escape LIKE wildcards so a folder literally named e.g. "a_b" or "100%"
    // matches only itself — without this, the LIKE branch would also match
    // "axb/sub" / "100x/sub" and corrupt those rows' group_path. ?2 stays the
    // raw old_path for the equality test and the substr length calculation.
    let pattern = like_prefix_pattern(old_path);
    conn.execute(
        "UPDATE connections SET group_path = ?1 || substr(group_path, length(?2) + 1)
         WHERE group_path = ?2 OR group_path LIKE ?3 ESCAPE '\\'",
        params![new_path, old_path, pattern],
    )?;
    conn.execute(
        "UPDATE folders SET path = ?1 || substr(path, length(?2) + 1)
         WHERE path = ?2 OR path LIKE ?3 ESCAPE '\\'",
        params![new_path, old_path, pattern],
    )?;
    Ok(())
}

/// Move a single connection into another folder by rewriting only its
/// `group_path` column. Parameterized equality on `id` (no LIKE needed),
/// so the new path is bound as a plain literal — SQL-injection-safe by
/// construction. Unlike `save_connection`, this does NOT touch the keyring
/// or re-encrypt host/user/key fields; it's a pure folder reassignment.
pub fn move_connection(conn: &Connection, conn_id: &str, new_group_path: &str) -> Result<()> {
    conn.execute(
        "UPDATE connections SET group_path = ?1 WHERE id = ?2",
        params![new_group_path, conn_id],
    )?;
    Ok(())
}

/// Build a LIKE pattern matching `prefix` itself plus everything under it
/// (`prefix/%`), with LIKE wildcards (`%`, `_`) and the escape char (`\`)
/// in `prefix` escaped so they match literally.
fn like_prefix_pattern(prefix: &str) -> String {
    let escaped = prefix
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("{}/%", escaped)
}

// ============ Command History ============
//
// Per-connection shell command history with pin support. Pinned entries
// survive the 50-row trim and surface at the top of list_command_history.
// Created_at is an epoch-seconds string (same scheme as `folders`); we
// additionally order by `id DESC` as a stable tiebreaker for sub-second
// bursts (rapid-fire pastes, scripted `ssh_send` from broadcast).
//
// SECURITY: `command` text is stored ONLY as AES-GCM ciphertext in
// `command_enc` (the plaintext column stays for schema compat, always '').
// Every add/list takes the vault DEK — locked vault means fail-closed.

pub fn add_command_history(
    conn: &Connection,
    key: &[u8; 32],
    connection_id: &str,
    command: &str,
    created_at: &str,
) -> Result<i64> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }

    let tx = conn.unchecked_transaction()?;

    // Dedup across recent history: delete any existing UNPINNED entry with
    // the same command. Ciphertexts use a random nonce, so equality must be
    // decided by DECRYPTING candidates — can't be done in SQL.
    {
        let mut stmt = tx.prepare(
            "SELECT id, command_enc FROM command_history WHERE connection_id = ?1 AND pinned = 0",
        )?;
        let candidates: Vec<(i64, Option<String>)> = stmt
            .query_map(params![connection_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (id, enc) in candidates {
            let matches = decrypt_field(key, enc)
                .map(|pt| pt.as_deref() == Some(trimmed))
                .unwrap_or(false);
            if matches {
                tx.execute("DELETE FROM command_history WHERE id = ?1", params![id])?;
            }
        }
    }

    tx.execute(
        "INSERT INTO command_history (connection_id, command, command_enc, pinned, created_at, pinned_at)
         VALUES (?1, '', ?2, 0, ?3, NULL)",
        params![connection_id, encrypt_field(key, trimmed)?, created_at],
    )?;
    let new_id = tx.last_insert_rowid();

    // Trim unpinned entries beyond the most recent 50.
    tx.execute(
        "DELETE FROM command_history
         WHERE connection_id = ?1
           AND pinned = 0
           AND id NOT IN (
             SELECT id FROM command_history
             WHERE connection_id = ?1 AND pinned = 0
             ORDER BY created_at DESC, id DESC
             LIMIT 50
           )",
        params![connection_id],
    )?;
    tx.commit()?;
    Ok(new_id)
}

pub fn list_command_history(
    conn: &Connection,
    key: &[u8; 32],
    connection_id: &str,
) -> Result<Vec<(i64, String, bool, String)>> {
    // Pinned first (by pinned_at DESC — most recently pinned wins top spot,
    // falling back to id DESC when pinned_at ties or is null), then up to 50
    // most-recent unpinned. We select all columns needed for sorting and let
    // the outer ORDER BY reference them.
    let mut stmt = conn.prepare(
        "SELECT id, command_enc, pinned, created_at, pinned_at FROM (
            SELECT id, command_enc, pinned, created_at, pinned_at FROM command_history
             WHERE connection_id = ?1 AND pinned = 1
             ORDER BY pinned_at DESC, id DESC
         )
         UNION ALL
         SELECT id, command_enc, pinned, created_at, pinned_at FROM (
            SELECT id, command_enc, pinned, created_at, pinned_at FROM command_history
             WHERE connection_id = ?1 AND pinned = 0
             ORDER BY created_at DESC, id DESC
             LIMIT 50
         )
         ORDER BY pinned DESC, pinned_at DESC NULLS LAST, created_at DESC, id DESC",
    )?;
    let rows = stmt.query_map(params![connection_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, i64>(2)? != 0,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for r in rows {
        let (id, enc, pinned, created_at) = r?;
        let command = decrypt_field(key, enc)?.unwrap_or_default();
        out.push((id, command, pinned, created_at));
    }
    Ok(out)
}

pub fn set_command_history_pinned(
    conn: &Connection,
    id: i64,
    pinned: bool,
    pinned_at: Option<&str>,
) -> Result<()> {
    match pinned {
        true => conn.execute(
            "UPDATE command_history SET pinned = 1, pinned_at = ?2 WHERE id = ?1",
            params![id, pinned_at],
        )?,
        false => conn.execute(
            "UPDATE command_history SET pinned = 0, pinned_at = NULL WHERE id = ?1",
            params![id],
        )?,
    };
    Ok(())
}

pub fn delete_command_history(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM command_history WHERE id = ?1", params![id])?;
    Ok(())
}

pub fn clear_command_history(
    conn: &Connection,
    connection_id: &str,
    include_pinned: bool,
) -> Result<()> {
    match include_pinned {
        true => conn.execute(
            "DELETE FROM command_history WHERE connection_id = ?1",
            params![connection_id],
        )?,
        false => conn.execute(
            "DELETE FROM command_history WHERE connection_id = ?1 AND pinned = 0",
            params![connection_id],
        )?,
    };
    Ok(())
}

// ============ Quick Commands ============
//
// User-defined reusable command snippets. `connection_id` is NULL for global
// scope (available on every server) or a `ConnectionConfig.id` for per-server
// scope. Multi-line commands are stored verbatim (with `\n`); line splitting
// for ordered execution happens in the frontend before `sshSend`.
//
// SECURITY: same encrypted-at-rest scheme as command history — the command
// body lives only in `command_enc`; the plaintext column stays ''.

/// `(id, connection_id, label, command, sort_order)` — raw column tuple for
/// the management listing, unwrapped into a struct in main.rs.
type QuickCommandTuple = (i64, Option<String>, String, String, i64);

/// Read a quick_commands row, decrypting `command_enc` with the vault DEK.
fn read_quick_command_row(
    key: &[u8; 32],
    row: &rusqlite::Row,
) -> rusqlite::Result<QuickCommandTuple> {
    let enc: Option<String> = row.get(3)?;
    let command = decrypt_field(key, enc)?.unwrap_or_default();
    Ok((
        row.get::<_, i64>(0)?,
        row.get::<_, Option<String>>(1)?,
        row.get::<_, String>(2)?,
        command,
        row.get::<_, i64>(4)?,
    ))
}

pub fn add_quick_command(
    conn: &Connection,
    key: &[u8; 32],
    connection_id: Option<&str>,
    label: &str,
    command: &str,
    created_at: &str,
) -> Result<i64> {
    let tx = conn.unchecked_transaction()?;
    // Append at the end of the current scope's ordering. Branch on scope to
    // match NULL (global) rows correctly — `MAX(sort_order) ... WHERE id = ?`
    // would never match a global row.
    let next_order: i64 = if connection_id.is_some() {
        tx.query_row(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM quick_commands WHERE connection_id = ?1",
            params![connection_id],
            |row| row.get(0),
        )?
    } else {
        tx.query_row(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM quick_commands WHERE connection_id IS NULL",
            [],
            |row| row.get(0),
        )?
    };
    tx.execute(
        "INSERT INTO quick_commands (connection_id, label, command, command_enc, sort_order, created_at)
         VALUES (?1, ?2, '', ?3, ?4, ?5)",
        params![connection_id, label, encrypt_field(key, command)?, next_order, created_at],
    )?;
    let new_id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(new_id)
}

pub fn list_quick_commands(
    conn: &Connection,
    key: &[u8; 32],
    connection_id: Option<&str>,
) -> Result<Vec<QuickCommandTuple>> {
    // Branch on scope to avoid relying on `connection_id IS ?1` NULL semantics
    // (whose behavior with a bound NULL can vary across SQLite versions).
    let (sql, scoped): (&str, bool) = if connection_id.is_some() {
        (
            "SELECT id, connection_id, label, command_enc, sort_order FROM quick_commands
             WHERE connection_id = ?1 ORDER BY sort_order ASC, id ASC",
            true,
        )
    } else {
        (
            "SELECT id, connection_id, label, command_enc, sort_order FROM quick_commands
             WHERE connection_id IS NULL ORDER BY sort_order ASC, id ASC",
            false,
        )
    };
    let mut stmt = conn.prepare(sql)?;
    let mut out: Vec<QuickCommandTuple> = Vec::new();
    // The two branches produce distinct closure types — collect separately.
    if scoped {
        let rows = stmt.query_map(params![connection_id], |row| {
            read_quick_command_row(key, row)
        })?;
        for r in rows {
            out.push(r?);
        }
    } else {
        let rows = stmt.query_map([], |row| read_quick_command_row(key, row))?;
        for r in rows {
            out.push(r?);
        }
    }
    Ok(out)
}

pub fn list_quick_commands_for_connection(
    conn: &Connection,
    key: &[u8; 32],
    connection_id: &str,
) -> Result<Vec<(i64, bool, String, String)>> {
    // Union of global + this connection's per-server commands. Global first
    // (is_global DESC) so shared commands surface above server-specific ones.
    let mut stmt = conn.prepare(
        "SELECT id, (connection_id IS NULL) AS is_global, label, command_enc
         FROM quick_commands
         WHERE connection_id IS NULL OR connection_id = ?1
         ORDER BY is_global DESC, sort_order ASC, id ASC",
    )?;
    let rows = stmt.query_map(params![connection_id], |row| {
        let enc: Option<String> = row.get(3)?;
        let command = decrypt_field(key, enc)?.unwrap_or_default();
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)? != 0,
            row.get::<_, String>(2)?,
            command,
        ))
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub fn update_quick_command(
    conn: &Connection,
    key: &[u8; 32],
    id: i64,
    label: &str,
    command: &str,
) -> Result<()> {
    // Scope is immutable — changing scope equals delete + re-add.
    conn.execute(
        "UPDATE quick_commands SET label = ?2, command = '', command_enc = ?3 WHERE id = ?1",
        params![id, label, encrypt_field(key, command)?],
    )?;
    Ok(())
}

pub fn update_quick_command_order(conn: &Connection, id: i64, sort_order: i64) -> Result<()> {
    conn.execute(
        "UPDATE quick_commands SET sort_order = ?2 WHERE id = ?1",
        params![id, sort_order],
    )?;
    Ok(())
}

pub fn delete_quick_command(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM quick_commands WHERE id = ?1", params![id])?;
    Ok(())
}

// ============ Port Forwarding Rules ============
//
// Plaintext storage: host names and ports reveal internal topology, which is
// the same sensitivity class as `connections.host_enc`'s *existence* and the
// plaintext `proxy_type` — and the settings panel must list rules while the
// vault is still locked (there is no unlocked-vault-only settings page). No
// credential ever lives here; the referenced connection's password/key stay
// in the keyring.

/// A rule as stored. `direction` is "local" | "remote".
#[derive(Debug, Clone)]
pub struct PortForwardRow {
    pub id: String,
    pub name: String,
    pub connection_id: String,
    pub direction: String,
    pub bind_host: String,
    pub bind_port: u16,
    pub target_host: String,
    pub target_port: u16,
    pub enabled: bool,
    pub created_at: String,
}

fn read_forward_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PortForwardRow> {
    Ok(PortForwardRow {
        id: row.get(0)?,
        name: row.get(1)?,
        connection_id: row.get(2)?,
        direction: row.get(3)?,
        bind_host: row.get(4)?,
        // Ports are u16 in the Rust type but SQLite stores them as INTEGER.
        // An out-of-range value means a hand-edited / corrupted row: surface
        // it as an error rather than silently clamping to 0 (which would
        // become "bind an ephemeral port" — a confusing failure mode).
        bind_port: u16::try_from(row.get::<_, i64>(5)?).map_err(|_| {
            rusqlite::Error::InvalidColumnType(
                5,
                "bind_port".into(),
                rusqlite::types::Type::Integer,
            )
        })?,
        target_host: row.get(6)?,
        target_port: u16::try_from(row.get::<_, i64>(7)?).map_err(|_| {
            rusqlite::Error::InvalidColumnType(
                7,
                "target_port".into(),
                rusqlite::types::Type::Integer,
            )
        })?,
        enabled: row.get::<_, i64>(8)? != 0,
        created_at: row.get(9)?,
    })
}

const FORWARD_COLUMNS: &str = "id, name, connection_id, direction, bind_host, bind_port, \
                               target_host, target_port, enabled, created_at";

pub fn list_port_forwards(conn: &Connection) -> Result<Vec<PortForwardRow>> {
    let sql =
        format!("SELECT {FORWARD_COLUMNS} FROM port_forwards ORDER BY created_at ASC, id ASC");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], read_forward_row)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub fn get_port_forward(conn: &Connection, id: &str) -> Result<Option<PortForwardRow>> {
    let sql = format!("SELECT {FORWARD_COLUMNS} FROM port_forwards WHERE id = ?1");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query_map(params![id], read_forward_row)?;
    match rows.next() {
        Some(r) => Ok(Some(r?)),
        None => Ok(None),
    }
}

/// Insert or replace a rule. `id` is generated by the caller (UUID) so the
/// same function serves create and update.
pub fn save_port_forward(
    conn: &Connection,
    id: &str,
    name: &str,
    connection_id: &str,
    direction: &str,
    bind_host: &str,
    bind_port: u16,
    target_host: &str,
    target_port: u16,
    enabled: bool,
    created_at: &str,
) -> Result<(), String> {
    if !matches!(direction, "local" | "remote" | "dynamic" | "http") {
        return Err(format!(
            "未知的转发方向: {direction}（应为 local / remote / dynamic / http）"
        ));
    }
    if bind_port == 0 && direction == "remote" {
        // Local rules may ask for an ephemeral port (the OS picks, and the UI
        // shows the result). A remote rule cannot: the server would pick a
        // port we can never learn, because `tcpip_forward`'s reply is the only
        // way to discover it and nothing reads it back into the rule.
        return Err("远程转发必须指定服务器端口（不能为 0）".to_string());
    }
    conn.execute(
        "INSERT INTO port_forwards
            (id, name, connection_id, direction, bind_host, bind_port, target_host, target_port, enabled, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            connection_id = excluded.connection_id,
            direction = excluded.direction,
            bind_host = excluded.bind_host,
            bind_port = excluded.bind_port,
            target_host = excluded.target_host,
            target_port = excluded.target_port,
            enabled = excluded.enabled",
        params![
            id,
            name,
            connection_id,
            direction,
            bind_host,
            bind_port as i64,
            target_host,
            target_port as i64,
            enabled as i64,
            created_at,
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn delete_port_forward(conn: &Connection, id: &str) -> Result<(), String> {
    conn.execute("DELETE FROM port_forwards WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Toggle only the `enabled` flag. `enabled` is a *stored preference*: an app
/// restart leaves every rule stopped even when set, so a listener is never
/// silently re-opened by a launch the user didn't ask for.
pub fn set_port_forward_enabled(conn: &Connection, id: &str, enabled: bool) -> Result<(), String> {
    conn.execute(
        "UPDATE port_forwards SET enabled = ?2 WHERE id = ?1",
        params![id, enabled as i64],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Rules referencing a connection that no longer exists. Returned so the UI
/// can mark them instead of silently dropping them — a rule whose connection
/// vanished still documents intent the user may want to re-point.
pub fn orphaned_port_forwards(
    conn: &Connection,
    live_connection_ids: &[String],
) -> Result<Vec<PortForwardRow>, String> {
    let all = list_port_forwards(conn).map_err(|e| e.to_string())?;
    Ok(all
        .into_iter()
        .filter(|r| !live_connection_ids.iter().any(|c| c == &r.connection_id))
        .collect())
}

// ============ Helpers ============

/// Encrypt a value into a storable ciphertext blob. Errors surface as
/// rusqlite failures so the caller's `?` propagates cleanly.
fn encrypt_field(key: &[u8; 32], plaintext: &str) -> Result<String> {
    crypto::encrypt_with_key(key, plaintext.as_bytes()).map_err(|e| {
        rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            e,
        )))
    })
}

/// Migrate pre-encryption plaintext rows to ciphertext. Idempotent: only
/// rows with `command_enc IS NULL AND command <> ''` are touched, and the
/// plaintext column is blanked after a successful encrypt. Called from the
/// GUI right after the DEK becomes available (setup + unlock).
pub fn migrate_plaintext_history(conn: &mut Connection, key: &[u8; 32]) -> Result<usize> {
    let mut migrated = 0usize;
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt = tx.prepare(
            "SELECT id, command FROM command_history WHERE command_enc IS NULL AND command <> ''",
        )?;
        let rows: Vec<(i64, String)> = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (id, command) in rows {
            tx.execute(
                "UPDATE command_history SET command_enc = ?2, command = '' WHERE id = ?1",
                params![id, encrypt_field(key, &command)?],
            )?;
            migrated += 1;
        }
    }
    {
        let mut stmt = tx.prepare(
            "SELECT id, command FROM quick_commands WHERE command_enc IS NULL AND command <> ''",
        )?;
        let rows: Vec<(i64, String)> = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (id, command) in rows {
            tx.execute(
                "UPDATE quick_commands SET command_enc = ?2, command = '' WHERE id = ?1",
                params![id, encrypt_field(key, &command)?],
            )?;
            migrated += 1;
        }
    }
    tx.commit()?;
    Ok(migrated)
}

/// Decrypt the stored private key for one connection.
///
/// Connect-time only. The list/get queries deliberately return
/// `private_key_pem: None` so the PEM never crosses into the webview; this is
/// the one place that materializes it, and callers must already have gone
/// through `require_dek`.
pub fn get_private_key_pem(conn: &Connection, key: &[u8; 32], id: &str) -> Result<Option<String>> {
    let mut stmt = conn.prepare("SELECT private_key_pem_enc FROM connections WHERE id = ?1")?;
    let blob: Option<String> = stmt.query_row(params![id], |r| r.get(0)).ok().flatten();
    decrypt_field(key, blob)
}

/// Decrypt an encrypted column value. None → None (NULL column or fresh row
/// not yet populated). Error surfaces as a rusqlite failure so the caller's
/// `?` propagates it cleanly.
fn decrypt_field(key: &[u8; 32], blob: Option<String>) -> Result<Option<String>> {
    match blob {
        None => Ok(None),
        Some(b) => {
            let pt = crypto::decrypt_with_key(key, &b).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
                )
            })?;
            // 借 `pt` 的切片直接建 String：不为同一份明文多留一个
            // 裸 Vec，原始解密缓冲在离开作用域时被擦除。
            std::str::from_utf8(&pt)
                .map(|s| Some(s.to_string()))
                .map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
                    )
                })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway database file under the OS temp dir, removed on drop.
    struct TempDb(PathBuf);
    impl TempDb {
        fn new(tag: &str) -> Self {
            let mut p = std::env::temp_dir();
            p.push(format!("myshell-dbt-{}-{}", tag, rand::random::<u64>()));
            TempDb(p)
        }
    }
    impl Drop for TempDb {
        fn drop(&mut self) {
            // `init_db_at` opens `self.0` as a **file** (its `create_dir_all`
            // only makes the parent), so `remove_dir_all` was the wrong call:
            // it returns NotADirectory, `let _ =` swallowed that, and every
            // single test run leaked a ~92 KB database into %TEMP% — 78 of
            // them had piled up (~7 MB) before this was noticed. WAL mode
            // also leaves `-wal` / `-shm` sidecars next to it.
            for suffix in ["", "-wal", "-shm"] {
                let mut name = self.0.clone().into_os_string();
                name.push(suffix);
                let _ = std::fs::remove_file(std::path::PathBuf::from(name));
            }
            // Be forgiving if a future change turns the path into a directory.
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // The three pragmas added in阶段 138 were asserted from documentation, not
    // observed. These tests are what actually proves they take effect.

    #[test]
    fn pragmas_are_actually_applied() {
        let tmp = TempDb::new("pragmas");
        let conn = init_db_at(&tmp.0).expect("init");

        let journal: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .expect("journal_mode");
        assert_eq!(
            journal.to_lowercase(),
            "wal",
            "WAL not enabled — GUI/CLI/MCP readers will still block each other"
        );

        let fk: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .expect("foreign_keys");
        assert_eq!(fk, 1, "foreign_keys OFF: declared cascades do nothing");

        // `PRAGMA busy_timeout` echoes the value back, in milliseconds.
        let busy: i64 = conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .expect("busy_timeout pragma");
        assert!(
            busy >= 1000,
            "busy_timeout too low ({}ms): a concurrent writer still surfaces \
             'database is locked' immediately",
            busy
        );
    }

    #[test]
    fn foreign_key_cascade_actually_fires() {
        let tmp = TempDb::new("fk");
        let conn = init_db_at(&tmp.0).expect("init");
        conn.execute(
            "INSERT INTO ai_models (id, name, provider, model_id, created_at)
             VALUES (1, 'p', 'openai', 'gpt', 'now')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ai_supplier_models (supplier_id, model_id, label)
             VALUES (1, 'gpt-4', 'gpt-4')",
            [],
        )
        .unwrap();

        // Without PRAGMA foreign_keys=ON this is a no-op and the child row is
        // orphaned forever — which is exactly what the audit found.
        conn.execute("DELETE FROM ai_models WHERE id = 1", [])
            .unwrap();
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM ai_supplier_models WHERE supplier_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "ON DELETE CASCADE did not fire");
    }

    #[test]
    fn hard_delete_also_removes_command_history() {
        let tmp = TempDb::new("hist");
        let conn = init_db_at(&tmp.0).expect("init");
        conn.execute(
            "INSERT INTO connections (id, name, auth_method, created_at)
             VALUES ('c1', 'n', 'password', 'now')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO command_history (connection_id, command, created_at)
             VALUES ('c1', 'whoami', 'now')",
            [],
        )
        .unwrap();

        hard_delete_connection(&conn, "c1").unwrap();

        let hist: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM command_history WHERE connection_id = 'c1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hist, 0, "encrypted command history survived a hard delete");
    }

    #[test]
    fn out_of_range_port_is_an_error_not_port_zero() {
        let tmp = TempDb::new("port");
        let conn = init_db_at(&tmp.0).expect("init");
        // Bypass save_connection's typing by writing the column directly —
        // this is the corrupt-row case the conversion now has to reject.
        conn.execute(
            "INSERT INTO connections (id, name, auth_method, port, created_at)
             VALUES ('c1', 'n', 'password', 99999, 'now')",
            [],
        )
        .unwrap();

        let key = [7u8; 32];
        let res = get_connection(&conn, &key, "c1");
        assert!(
            res.is_err(),
            "out-of-range port silently became 0 → a confusing connection error"
        );
    }

    /// 端口转发规则：方向非法必须被拒绝，否则一条拼错的规则会带着
    /// "remote" 的语义跑在 local 代码路径上（或反过来），行为与 UI 显示不符。
    #[test]
    fn port_forward_rejects_unknown_direction() {
        let tmp = TempDb::new("fwd_dir");
        let conn = init_db_at(&tmp.0).expect("init");
        let res = save_port_forward(
            &conn,
            "r1",
            "n",
            "c1",
            "sideways",
            "127.0.0.1",
            8080,
            "10.0.0.1",
            80,
            false,
            "now",
        );
        assert!(res.is_err(), "非法方向被静默接受");
    }

    /// 远程转发的 bind_port 为 0 必须被拒绝：服务器会自己挑一个端口，
    /// 而 tcpip_forward 的返回值没有任何地方回写，规则从此永远不知道
    /// 该停哪个端口 —— stop 只能靠 remote_index 里记下的生效端口，而
    /// 那条记录来自同一次调用，等于把「能不能停」押在运气上。
    #[test]
    fn port_forward_remote_rejects_port_zero() {
        let tmp = TempDb::new("fwd_zero");
        let conn = init_db_at(&tmp.0).expect("init");
        let res = save_port_forward(
            &conn,
            "r1",
            "n",
            "c1",
            "remote",
            "127.0.0.1",
            0,
            "10.0.0.1",
            80,
            false,
            "now",
        );
        assert!(res.is_err(), "远程转发 bind_port=0 被接受");
        // 本地转发允许 0（让系统挑端口，UI 显示生效端口）。
        save_port_forward(
            &conn,
            "r2",
            "n",
            "c1",
            "local",
            "127.0.0.1",
            0,
            "10.0.0.1",
            80,
            false,
            "now",
        )
        .expect("本地转发 bind_port=0 应被允许");
    }

    /// 端口越界必须报错而不是钳成 0。SQLite 里存的是 INTEGER，一行被手工
    /// 改坏的记录读回来时，u16::try_from 失败要 surfaced 出来 —— 钳成 0
    /// 会把「本地转发」变成「绑一个随机端口」，与用户配置完全不是一回事。
    #[test]
    fn port_forward_out_of_range_port_is_an_error() {
        let tmp = TempDb::new("fwd_range");
        let conn = init_db_at(&tmp.0).expect("init");
        conn.execute(
            "INSERT INTO port_forwards (id, name, connection_id, direction, bind_host, bind_port, target_host, target_port, enabled, created_at)
             VALUES ('r1','n','c1','local','127.0.0.1',70000,'10.0.0.1',80,0,'now')",
            [],
        )
        .unwrap();
        assert!(list_port_forwards(&conn).is_err(), "越界端口被静默钳位");
    }

    /// 引用的连接被删掉后，规则要能被识别出来。设置面板靠它把失效规则
    /// 标红，而不是让用户看到一个永远启动不了的隧道。
    #[test]
    fn orphaned_port_forwards_lists_broken_references() {
        let tmp = TempDb::new("fwd_orphan");
        let conn = init_db_at(&tmp.0).expect("init");
        for (id, cid) in [("r1", "live"), ("r2", "gone"), ("r3", "live")] {
            save_port_forward(
                &conn,
                id,
                "n",
                cid,
                "local",
                "127.0.0.1",
                8080,
                "10.0.0.1",
                80,
                false,
                "now",
            )
            .unwrap();
        }
        let orphans = orphaned_port_forwards(&conn, &["live".to_string()]).unwrap();
        assert_eq!(
            orphans.len(),
            1,
            "期望只有 r2，得到 {:?}",
            orphans.iter().map(|r| &r.id).collect::<Vec<_>>()
        );
        assert_eq!(orphans[0].id, "r2");
    }

    /// enabled 只是「存储的偏好」：改它不能顺便启动隧道，删除时才停。
    /// 这条锁住 set_port_forward_enabled 只碰那一个字段。
    #[test]
    fn set_enabled_only_touches_the_flag() {
        let tmp = TempDb::new("fwd_en");
        let conn = init_db_at(&tmp.0).expect("init");
        save_port_forward(
            &conn, "r1", "名字", "c1", "local", "0.0.0.0", 9090, "10.0.0.1", 5432, false, "now",
        )
        .unwrap();

        set_port_forward_enabled(&conn, "r1", true).unwrap();

        let row = get_port_forward(&conn, "r1").unwrap().expect("row");
        assert!(row.enabled);
        // 其余字段必须原样——update 写成整行覆盖会把 bind_host 之类抹掉。
        assert_eq!(row.name, "名字");
        assert_eq!(row.bind_host, "0.0.0.0");
        assert_eq!(row.bind_port, 9090);
        assert_eq!(row.target_port, 5432);
    }

    /// 回归守卫：`TempDb` 必须真的删掉自己。
    /// 这条测试存在的原因很具体——`Drop` 里写的是 `remove_dir_all`，而
    /// `init_db_at` 建的是**文件**。`remove_dir_all` 对文件返回
    /// NotADirectory，又被 `let _ =` 吞掉，于是**每一次跑测试都往 %TEMP%
    /// 里漏一个 ~92 KB 的库**。攒到 78 个（约 7 MB）才被发现。
    /// 那个 `let _ =` 意味着它失败得毫无声响——看起来是"有清理的"。
    #[test]
    fn temp_db_actually_removes_itself() {
        let path;
        {
            let tmp = TempDb::new("cleanup");
            path = tmp.0.clone();
            let conn = init_db_at(&tmp.0).expect("init");
            conn.execute_batch("SELECT 1;").expect("use the db");
            assert!(path.exists(), "测试库本应先被建出来");
        } // ← conn 在这里析构，TempDb 随后析构并清理
        assert!(
            !path.exists(),
            "TempDb 析构后文件仍在：Drop 的清理是无效的（%TEMP% 会持续堆积）"
        );
        // WAL 模式的 -wal / -shm 边车文件也不该留下。
        for suffix in ["-wal", "-shm"] {
            let mut name = path.clone().into_os_string();
            name.push(suffix);
            assert!(
                !std::path::PathBuf::from(name).exists(),
                "WAL 边车文件未清理"
            );
        }
    }
}
