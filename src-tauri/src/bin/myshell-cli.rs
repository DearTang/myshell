// MyShell CLI — command-line access to saved SSH/SFTP connections for AI
// agents and power users. Shares the same database, vault, and keyring as
// the GUI application.
//
// Usage examples:
//   myshell-cli list --json
//   myshell-cli exec myserver "uname -a" --json
//   myshell-cli sftp ls myserver /var/log --json
//   myshell-cli sftp get myserver /etc/hosts ./hosts
//   myshell-cli test myserver
//   myshell-cli ssh myserver

use clap::{Parser, Subcommand};
use myshell_core::*;
use std::sync::{Arc, Mutex};
use zeroize::Zeroizing;

#[derive(Parser)]
#[command(
    name = "myshell-cli",
    version,
    about = "MyShell CLI — SSH/SFTP from the command line"
)]
struct Cli {
    /// Master password for vault unlock (prefer MYSHELL_PASSPHRASE env var)
    #[arg(long, global = true)]
    passphrase: Option<String>,

    /// Output as JSON (machine-readable, AI-friendly)
    #[arg(long, global = true)]
    json: bool,

    /// Acknowledge a dangerous operation and run it anyway.
    ///
    /// `exec`, `sftp rm`, `sftp put` and `sftp rename` are checked against the
    /// same command-confirmation rules the GUI and MCP server use. A hit is
    /// REFUSED without this flag — there is no dialog on a terminal, so the
    /// opt-in has to be explicit and greppable.
    #[arg(long, global = true, short = 'y')]
    yes: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// List all saved connections
    List,

    /// Test a connection's reachability
    Test {
        /// Connection name (or group/name path)
        connection: String,
    },

    /// Execute a command on a remote server (one-shot, no interactive PTY)
    Exec {
        /// Connection name
        connection: String,
        /// Command to execute
        command: String,
        /// Timeout in seconds (default: 60, max 3600=1h). Raise for long jobs
        /// (apt upgrade, git clone, big rsync). For tasks >5min, prefer
        /// running with `nohup ... &` on the remote and tailing a log file
        /// — this tool is synchronous and blocks until the command exits.
        #[arg(long, default_value = "60", value_parser = clap::value_parser!(u64).range(1..=3600))]
        timeout: u64,
    },

    /// Interactive SSH terminal session
    Ssh {
        /// Connection name
        connection: String,
    },

    /// SFTP file operations
    Sftp {
        #[command(subcommand)]
        action: SftpAction,
    },

    /// Vault management
    Vault {
        #[command(subcommand)]
        action: VaultAction,
    },

    /// SSH port forwarding (tunnel) management
    Forward {
        #[command(subcommand)]
        action: ForwardAction,
    },
}

#[derive(Subcommand)]
enum ForwardAction {
    /// List stored forwarding rules and their live state
    List,
    /// Start a tunnel by rule id (runs until this process exits)
    Start {
        /// Rule id (see `forward list`)
        id: String,
    },
    /// Stop a tunnel by rule id
    Stop {
        /// Rule id
        id: String,
    },
}

#[derive(Subcommand)]
enum SftpAction {
    /// List remote directory
    Ls {
        /// Connection name
        connection: String,
        /// Remote path (default: home directory "~")
        #[arg(default_value = "~")]
        path: String,
    },
    /// Download file(s) from remote
    Get {
        /// Connection name
        connection: String,
        /// Remote file path
        remote: String,
        /// Local destination path
        local: String,
    },
    /// Upload file(s) to remote
    Put {
        /// Connection name
        connection: String,
        /// Local file path
        local: String,
        /// Remote destination directory
        remote: String,
    },
    /// Create remote directory
    Mkdir {
        /// Connection name
        connection: String,
        /// Remote directory path
        path: String,
    },
    /// Remove remote file or directory
    Rm {
        /// Connection name
        connection: String,
        /// Remote path to remove
        path: String,
    },
    /// Rename/move remote file
    Rename {
        /// Connection name
        connection: String,
        /// Old path
        old: String,
        /// New path
        new: String,
    },
}

#[derive(Subcommand)]
enum VaultAction {
    /// Show vault status (initialized / unlocked)
    Status,
}

// ============ Event sink for CLI ============

struct CliSink;

impl EventSink for CliSink {
    fn emit_raw(&self, event: &str, payload: serde_json::Value) {
        // For interactive SSH, ssh_output data goes to stdout raw.
        // Other events are logged to stderr so they don't pollute JSON output.
        match event {
            "ssh_output" => {
                use base64::Engine as _;
                if let Some(encoded) = payload.get("dataB64").and_then(|v| v.as_str()) {
                    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded) {
                        use std::io::Write;
                        let _ = std::io::stdout().write_all(&bytes);
                        let _ = std::io::stdout().flush();
                    }
                }
            }
            _ => {
                eprintln!("[{}]", event);
            }
        }
    }
}

// ============ Vault unlock ============

/// Resolve the master password. Returns `Zeroizing` so the copy the CLI
/// holds between here and `unlock` is scrubbed when the command ends —
/// including the one read straight out of `MYSHELL_PASSPHRASE`, which an
/// agent's environment may keep around long after the process exits.
fn resolve_passphrase(cli_passphrase: Option<&str>) -> Result<Zeroizing<String>, String> {
    // Priority: --passphrase flag > MYSHELL_PASSPHRASE env > interactive prompt
    if let Some(p) = cli_passphrase {
        return Ok(Zeroizing::new(p.to_string()));
    }
    if let Ok(p) = std::env::var("MYSHELL_PASSPHRASE") {
        if !p.is_empty() {
            return Ok(Zeroizing::new(p));
        }
    }
    // 非交互环境必须立刻失败。rpassword 在没有终端时不会报错，而是一直等到
    // 对端关闭 stdin：AI 代理调用 CLI 时表现为静默挂死，直到外层超时才失败，
    // 期间没有任何提示（阶段 303 实测卡满 45 秒的工具预算）。
    // 判据取「stdin 与 stdout 都不是终端」：只看 stdin 会误伤「stdin 接管道、
    // 但控制台还在」的半交互用法。
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() && !std::io::stdout().is_terminal() {
        return Err(
            "保险库已锁定，且当前不是交互终端：请用 --passphrase 或环境变量 MYSHELL_PASSPHRASE 提供主密码"
                .to_string(),
        );
    }
    // Interactive prompt (no echo)
    eprint!("MyShell 主密码: ");
    rpassword::read_password()
        .map(Zeroizing::new)
        .map_err(|e| format!("读取密码失败: {}", e))
}

fn unlock(state: &AppState, passphrase: &str) -> Result<(), String> {
    // Mirrors the GUI's unlock_vault logic without Tauri State.
    let mut lockout = vault::LockoutState::load();
    if let Some(remaining) = lockout.check_lockout() {
        return Err(format!("密码错误次数过多，请等待 {} 秒后重试", remaining));
    }

    let salt = vault::read_salt().ok_or("Vault 未初始化")?;
    let verifier = vault::read_verifier().ok_or("Vault 未初始化")?;
    let encrypted_dek_opt = vault::read_encrypted_dek();

    let (iterations, _kdf_meta_present) = match vault::read_kdf_meta() {
        Some(meta) => (meta.iterations, true),
        None => (crypto::LEGACY_PBKDF2_ITERATIONS, false),
    };
    let master_key = crypto::derive_master_key_with_iterations(passphrase, &salt, iterations);
    if !crypto::check_verifier(&master_key, &verifier) {
        lockout.record_failure()?;
        return Err("密码错误".to_string());
    }

    let dek: Zeroizing<[u8; 32]> = match encrypted_dek_opt {
        Some(blob) => {
            let bytes = crypto::decrypt_with_key(&master_key, &blob)?;
            Zeroizing::new(bytes.as_slice().try_into().map_err(|_| "DEK 长度错误")?)
        }
        None => master_key,
    };

    lockout.record_success();

    let mut slot = state.dek.lock().map_err(|e| e.to_string())?;
    *slot = Some(dek);
    Ok(())
}

// ============ Connection lookup ============

fn find_connection(state: &AppState, name: &str) -> Result<ConnectionConfig, String> {
    let key = require_dek(state)?;
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let connections = db::get_all_connections(&db, &key).map_err(|e| e.to_string())?;

    // Match by name, or by group_path/name (e.g. "/prod/myserver")
    connections
        .into_iter()
        .find(|c| {
            c.name == name || format!("{}/{}", c.group_path.trim_end_matches('/'), c.name) == name
        })
        .ok_or_else(|| format!("未找到连接: {}（使用 myshell-cli list 查看可用连接）", name))
}

/// Resolve credentials for SSH/SFTP, including keyboard-interactive and jumps.
fn resolve_secrets(state: &AppState, config: &mut ConnectionConfig) -> Result<(), String> {
    if matches!(config.auth_method.as_str(), "password" | "keyboard-interactive") && config.password.is_none() {
        let key = require_dek(state)?;
        config.password = secrets::get_password(&config.id, &key)?.map(|p| p.to_string());
    }
    if matches!(config.auth_method.as_str(), "password" | "keyboard-interactive")
        && config
            .password
            .as_deref()
            .map(str::is_empty)
            .unwrap_or(true)
    {
        return Err("未找到保存的密码，请在 GUI 中重新编辑该连接并输入密码".to_string());
    }
    if config.proxy_type != "none" && config.proxy_password.is_none() {
        let key = require_dek(state)?;
        config.proxy_password =
            secrets::get_proxy_password(&config.id, &key)?.map(|p| p.to_string());
    }
    // Key auth: `get_all_connections` deliberately never returns the PEM (see
    // `ConnectionConfig::private_key_pem` — it must not reach a UI), so the CLI
    // resolves it from the vault here, exactly like the GUI's `ssh_connect`.
    // Without this, key-auth connections would fail with "未导入私钥".
    if config.auth_method == "key" && config.key_passphrase.is_none() {
        let key = require_dek(state)?;
        config.key_passphrase =
            secrets::get_key_passphrase(&config.id, &key)?.map(|p| p.to_string());
    }
    if config.auth_method == "key" && !config.use_agent && config.private_key_pem.is_none() {
        let key = require_dek(state)?;
        let db = state.db.lock().map_err(|e| e.to_string())?;
        config.private_key_pem =
            db::get_private_key_pem(&db, &key, &config.id).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Load the user's command-confirmation rules. Mirrors the GUI/MCP loader: a
/// missing file means built-in defaults, a corrupt file is an ERROR — never a
/// silent downgrade to the weaker defaults (`confirm_unknown: false`).
fn load_command_rules() -> Result<command_rules::CommandRules, String> {
    let mut path = dirs::config_dir().ok_or_else(|| "无法定位配置目录".to_string())?;
    path.push("myshell");
    path.push("mcp-command-rules.json");
    match std::fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw).map_err(|e| format!("解析命令规则失败: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(command_rules::CommandRules::default())
        }
        Err(e) => Err(format!("读取命令规则失败: {e}")),
    }
}

/// Gate a remote command (or a destructive file op) behind the same rule engine
/// the GUI and MCP server use.
///
/// The CLI used to run `exec`, `sftp rm` and `sftp put` with NO policy check at
/// all, so the entire confirmation layer was bypassable by shelling out to
/// `myshell-cli` instead of calling the sanctioned MCP tool — a real hole the
/// moment `MYSHELL_PASSPHRASE` is exported into an agent's environment (the
/// documented unlock mechanism).
///
/// There is no dialog on a terminal, so a hit is REFUSED unless the caller
/// passes `--yes`: an explicit, greppable opt-in rather than a silent allow.
fn ensure_allowed(op: &str, detail: &str, yes: bool) -> Result<(), String> {
    if yes {
        return Ok(());
    }
    // A rules file we cannot read is an error, not a pass — fail closed.
    let rules = load_command_rules()?;
    if !command_rules::command_needs_confirmation(detail, &rules) {
        return Ok(());
    }
    let reasons = command_rules::command_danger_reasons(detail, &rules);
    let why = if reasons.is_empty() {
        String::new()
    } else {
        format!(
            "\n命中规则：\n{}",
            reasons
                .iter()
                .map(|s| format!("  - {s}"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    Err(format!(
        "⛔ {op} 命中危险命令规则，已拒绝执行：{detail}{why}\n\
         确认要执行请显式加 --yes 重试（该参数会被记入 shell history，请自行评估）。"
    ))
}

// ============ Main ============
#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    // Initialize database (same path as GUI: <config_dir>/myshell/connections.db)
    let conn = match db::init_db() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("数据库初始化失败: {}", e);
            std::process::exit(1);
        }
    };
    let _ = db::migrate_legacy_schema(&conn);

    let state = AppState {
        db: Arc::new(Mutex::new(conn)),
        ssh_sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
        ftp_sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
        local_sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
        zmodem_files: Arc::new(Mutex::new(std::collections::HashMap::new())),
        dek: Arc::new(Mutex::new(None)),
        transfer_cancels: Arc::new(Mutex::new(std::collections::HashMap::new())),
        port_forwards: Arc::new(forward::ForwardManager::new()),
        upload_caps: Arc::new(Mutex::new(std::collections::HashMap::new())),
        telnet_sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
        serial_sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
        audit: audit::AuditStore::open(&audit::db_path())
            .map_err(|e| audit::log_write_failure(&e))
            .ok(),
    };

    // Unlock the vault for every command that actually needs credentials.
    //
    // `vault status` only reports `{"initialized": bool}` and never touches the
    // DEK, but it used to go through the full unlock anyway. Headless (stdin at
    // EOF) `read_password()` returns an empty string, `unlock()` fails against
    // the verifier, and the failure was persisted via `lockout.record_failure()`
    // — so three innocuous status probes locked the user out of their own
    // vault for the backoff window (MAX_FAILED_ATTEMPTS = 3).
    let needs_unlock = !matches!(
        cli.command,
        Commands::Vault {
            action: VaultAction::Status
        }
    );
    if needs_unlock && vault::is_initialized() {
        let passphrase = match resolve_passphrase(cli.passphrase.as_deref()) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("{}", e);
                std::process::exit(1);
            }
        };
        if let Err(e) = unlock(&state, &passphrase) {
            eprintln!("Vault 解锁失败: {}", e);
            std::process::exit(1);
        }
    }

    let result = match cli.command {
        Commands::List => cmd_list(&state, cli.json).await,
        Commands::Test { connection } => cmd_test(&state, &connection, cli.json).await,
        Commands::Exec {
            connection,
            command,
            timeout,
        } => cmd_exec(&state, &connection, &command, timeout, cli.json, cli.yes).await,
        Commands::Ssh { connection } => cmd_ssh(&state, &connection).await,
        Commands::Sftp { action } => cmd_sftp(&state, action, cli.json, cli.yes).await,
        Commands::Vault { action } => match action {
            VaultAction::Status => {
                let initialized = vault::is_initialized();
                if cli.json {
                    println!("{}", serde_json::json!({ "initialized": initialized }));
                } else {
                    println!("Vault 已初始化: {}", if initialized { "是" } else { "否" });
                }
                Ok(())
            }
        },
        Commands::Forward { action } => cmd_forward(&state, action, cli.json).await,
    };

    if let Err(e) = result {
        eprintln!("错误: {}", e);
        std::process::exit(1);
    }
}

// ============ Command implementations ============

/// Port-forwarding subcommands. `list` is read-only; `start` blocks until the
/// process is interrupted (a CLI tunnel has no other lifetime — there is no
/// daemon to hand it to); `stop` releases both the local listener and the
/// server-side forward request.
async fn cmd_forward(state: &AppState, action: ForwardAction, json: bool) -> Result<(), String> {
    match action {
        ForwardAction::List => {
            let db = state.db.lock().map_err(|e| e.to_string())?;
            let rows = db::list_port_forwards(&db).map_err(|e| e.to_string())?;
            if json {
                let items: Vec<serde_json::Value> = rows
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "id": r.id,
                            "name": r.name,
                            "connection_id": r.connection_id,
                            "direction": r.direction,
                            "bind_host": r.bind_host,
                            "bind_port": r.bind_port,
                            "target_host": r.target_host,
                            "target_port": r.target_port,
                            "enabled": r.enabled,
                            "active": state.port_forwards.is_active(&r.id),
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&items).map_err(|e| e.to_string())?
                );
            } else {
                if rows.is_empty() {
                    println!("（无端口转发规则，请在 MyShell 设置中创建）");
                    return Ok(());
                }
                println!("{:<36} {:<12} {:<22} {}", "ID", "方向", "监听", "目标");
                println!("{}", "─".repeat(90));
                for r in &rows {
                    let active = state.port_forwards.is_active(&r.id);
                    println!(
                        "{:<36} {:<12} {:<22} {}:{}",
                        r.id,
                        r.direction,
                        format!("{}:{}", r.bind_host, r.bind_port),
                        r.target_host,
                        r.target_port,
                    );
                    if active {
                        println!("{:<36} └─ 运行中", "");
                    }
                }
            }
            Ok(())
        }
        ForwardAction::Start { id } => {
            let row = {
                let db = state.db.lock().map_err(|e| e.to_string())?;
                db::get_port_forward(&db, &id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("规则不存在: {id}"))?
            };
            let key = require_dek(state)?;
            let mut config = {
                let db = state.db.lock().map_err(|e| e.to_string())?;
                db::get_connection(&db, &key, &row.connection_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "该规则引用的连接已不存在".to_string())?
            };
            if matches!(config.auth_method.as_str(), "password" | "keyboard-interactive")
                && config.conn_type != "local"
                && config.password.is_none()
            {
                config.password = secrets::get_password(&config.id, &key)?.map(|p| p.to_string());
            }
            if config.conn_type != "local" && config.auth_method == "key" {
                if config.key_passphrase.is_none() {
                    config.key_passphrase = secrets::get_key_passphrase(&config.id, &key)?
                        .map(|p| p.to_string());
                }
                if !config.use_agent && config.private_key_pem.is_none() {
                    let db = state.db.lock().map_err(|e| e.to_string())?;
                    config.private_key_pem = db::get_private_key_pem(&db, &key, &config.id)
                        .map_err(|e| e.to_string())?;
                }
            }
            if config.conn_type != "local"
                && config.proxy_type != "none"
                && config.proxy_password.is_none()
            {
                config.proxy_password =
                    secrets::get_proxy_password(&config.id, &key)?.map(|p| p.to_string());
            }
            drop(key);

            let handle = Arc::new(ssh::dial_and_authenticate(state, &config, false).await?);
            let session_id = uuid::Uuid::new_v4().to_string();
            {
                let mut sessions = state.ssh_sessions.lock().map_err(|e| e.to_string())?;
                sessions.insert(
                    session_id.clone(),
                    ssh::SshSession {
                        handle: Arc::clone(&handle),
                        config: Arc::new(config),
                        command_tx: {
                            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
                            tx
                        },
                    },
                );
            }

            let rule = forward::ForwardRule {
                id: row.id.clone(),
                name: row.name,
                connection_id: row.connection_id,
                direction: row.direction.clone(),
                bind_host: row.bind_host.clone(),
                bind_port: row.bind_port,
                target_host: row.target_host.clone(),
                target_port: row.target_port,
                enabled: row.enabled,
                created_at: row.created_at,
            };
            let port = match row.direction.as_str() {
                "remote" => {
                    state
                        .port_forwards
                        .start_remote(&rule, &handle, &session_id)
                        .await?
                }
                _ => {
                    state
                        .port_forwards
                        .start_local(&rule, &handle, &session_id)
                        .await?
                }
            };
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "id": rule.id,
                        "direction": rule.direction,
                        "bind_host": rule.bind_host,
                        "bind_port": port,
                        "target_host": rule.target_host,
                        "target_port": rule.target_port,
                        "state": "up",
                    })
                );
            } else {
                println!(
                    "隧道已建立：{} {}:{} → {}:{}（按 Ctrl+C 停止）",
                    if row.direction == "remote" {
                        "远程"
                    } else {
                        "本地"
                    },
                    row.bind_host,
                    port,
                    row.target_host,
                    row.target_port
                );
            }
            // A CLI tunnel lives exactly as long as this process. Park until
            // interrupted, then tear down both ends.
            tokio::signal::ctrl_c().await.ok();
            let sids: Vec<String> = state
                .port_forwards
                .session_owner_snapshot()
                .into_iter()
                .filter(|(rid, _)| rid == &id)
                .map(|(_, sid)| sid)
                .collect();
            state.port_forwards.stop(&id);
            for sid in sids {
                let _ = ssh::disconnect(state, &sid).await;
            }
            println!("隧道已停止");
            Ok(())
        }
        ForwardAction::Stop { id } => {
            // `ssh::disconnect` releases the server-side listener and stops any
            // remaining tunnels bound to the session (same path the GUI uses),
            // then drops the SSH connection the tunnel dialled.
            let sids: Vec<String> = state
                .port_forwards
                .session_owner_snapshot()
                .into_iter()
                .filter(|(rid, _)| rid == &id)
                .map(|(_, sid)| sid)
                .collect();
            state.port_forwards.stop(&id);
            for sid in sids {
                let _ = ssh::disconnect(state, &sid).await;
            }
            if json {
                println!("{}", serde_json::json!({ "id": id, "state": "stopped" }));
            } else {
                println!("已停止规则 {id} 的隧道");
            }
            Ok(())
        }
    }
}

async fn cmd_list(state: &AppState, json: bool) -> Result<(), String> {
    let key = require_dek(state)?;
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let connections = db::get_all_connections(&db, &key).map_err(|e| e.to_string())?;

    if json {
        let items: Vec<serde_json::Value> = connections
            .iter()
            .map(|c| {
                serde_json::json!({
                    "id": c.id,
                    "name": c.name,
                    "host": c.host,
                    "port": c.port,
                    "username": c.username,
                    "auth_method": c.auth_method,
                    "conn_type": c.conn_type,
                    "group_path": c.group_path,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&items).unwrap());
    } else {
        if connections.is_empty() {
            println!("（无已保存的连接）");
            return Ok(());
        }
        println!(
            "{:<20} {:<25} {:<6} {:<8} {}",
            "名称", "主机", "端口", "类型", "分组"
        );
        println!("{}", "─".repeat(75));
        for c in &connections {
            println!(
                "{:<20} {:<25} {:<6} {:<8} {}",
                c.name, c.host, c.port, c.conn_type, c.group_path
            );
        }
    }
    Ok(())
}

async fn cmd_test(state: &AppState, name: &str, json: bool) -> Result<(), String> {
    let mut config = find_connection(state, name)?;
    resolve_secrets(state, &mut config)?;

    let result = match config.conn_type.as_str() {
        "ssh" | "sftp" => ssh::test_connection(state, &config).await,
        "ftp" => ftp::test_connection(&config).await,
        "local" => local::test_connection(&config).await,
        _ => Err(format!("未知连接类型: {}", config.conn_type)),
    };

    if json {
        match &result {
            Ok(msg) => println!("{}", serde_json::json!({ "success": true, "message": msg })),
            Err(e) => println!("{}", serde_json::json!({ "success": false, "error": e })),
        }
    } else {
        match &result {
            Ok(msg) => println!("✓ {}", msg),
            Err(e) => println!("✗ {}", e),
        }
    }
    result.map(|_| ())
}

async fn cmd_exec(
    state: &AppState,
    name: &str,
    command: &str,
    timeout_secs: u64,
    json: bool,
    yes: bool,
) -> Result<(), String> {
    // Check the policy BEFORE resolving credentials or dialing.
    ensure_allowed("exec", command, yes)?;
    let mut config = find_connection(state, name)?;
    resolve_secrets(state, &mut config)?;

    if config.conn_type != "ssh" && config.conn_type != "sftp" && !config.conn_type.is_empty() {
        return Err(format!(
            "exec 仅支持 SSH 连接（当前类型: {}）",
            config.conn_type
        ));
    }

    // Connect (no PTY, no session registration — just dial + auth)
    let handle = ssh::dial_and_authenticate(state, &config, false).await?;

    // Open exec channel and run command
    let mut channel = handle
        .channel_open_session()
        .await
        .map_err(|e| format!("打开 exec 通道失败: {}", e))?;
    channel
        .exec(true, command)
        .await
        .map_err(|e| format!("exec 失败: {}", e))?;

    // Collect output with timeout
    let collect = async {
        use russh::ChannelMsg;
        let mut stdout: Vec<u8> = Vec::new();
        let mut stderr: Vec<u8> = Vec::new();
        let mut exit_code: Option<u32> = None;
        const MAX_BYTES: usize = 4 * 1024 * 1024;

        loop {
            match channel.wait().await {
                Some(ChannelMsg::Data { ref data }) => {
                    if stdout.len() < MAX_BYTES {
                        let room = MAX_BYTES - stdout.len();
                        stdout.extend_from_slice(&data[..data.len().min(room)]);
                    }
                }
                Some(ChannelMsg::ExtendedData { ref data, ext: 1 }) => {
                    if stderr.len() < MAX_BYTES {
                        let room = MAX_BYTES - stderr.len();
                        stderr.extend_from_slice(&data[..data.len().min(room)]);
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    exit_code = Some(exit_status);
                }
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                Some(_) => {}
            }
        }
        (stdout, stderr, exit_code)
    };

    let (stdout, stderr, exit_code) = tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        collect,
    )
    .await
    .map_err(|_| {
        format!(
            "命令超时（{}秒）。如需更长时间，--timeout 上限 3600s = 1h；超过 1h 的任务建议在远端用 `nohup ... > /tmp/log 2>&1 &` 后台跑，再 tail 日志。",
            timeout_secs
        )
    })?;

    // Graceful disconnect
    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "exec done", "en")
        .await;

    let stdout_str = String::from_utf8_lossy(&stdout);
    let stderr_str = String::from_utf8_lossy(&stderr);
    // A missing ExitStatus is NOT exit code 0 — it means the connection dropped
    // or the remote was signal-terminated. `--json` exists so an AI agent can
    // act on the result; reporting a dropped connection as `"exit_code": 0`
    // with truncated stdout is worse than useless, it is confidently wrong.
    let Some(code) = exit_code else {
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "error": "远端未返回退出码：连接中断或进程被信号终止，结果未知（不能视为成功）",
                    "exit_code": serde_json::Value::Null,
                    // 能走到这里说明 exec 请求已写入通道（上面两步失败都会提前
                    // 返回），所以是「可能已执行」而非「没执行」——非幂等命令
                    // 重试前必须先确认。与 MCP 侧同一语义（阶段 220）。
                    "delivered": true,
                    "stdout": stdout_str,
                    "stderr": stderr_str,
                })
            );
        } else {
            if !stdout_str.is_empty() {
                print!("{}", stdout_str);
            }
            if !stderr_str.is_empty() {
                eprint!("{}", stderr_str);
            }
            eprintln!("远端未返回退出码：连接中断或进程被信号终止，结果未知（不能视为成功）。");
        }
        std::process::exit(255);
    };

    if json {
        println!(
            "{}",
            serde_json::json!({
                "exit_code": code,
                // 128+信号形态（Ctrl-C=130）与 MCP 侧同口径：空输出 + 130 不是
                // 「干净地没有输出」，调用方要能区分「被中断」与「成功无输出」。
                "interrupted": (128..=159).contains(&code),
                "stdout": stdout_str,
                "stderr": stderr_str,
            })
        );
    } else {
        if !stdout_str.is_empty() {
            print!("{}", stdout_str);
        }
        if !stderr_str.is_empty() {
            eprint!("{}", stderr_str);
        }
    }

    if code != 0 {
        std::process::exit(code as i32);
    }
    Ok(())
}

async fn cmd_ssh(state: &AppState, name: &str) -> Result<(), String> {
    let mut config = find_connection(state, name)?;
    resolve_secrets(state, &mut config)?;

    let sink: Arc<dyn EventSink> = Arc::new(CliSink);
    // hold_startup=false: headless consumer — CliSink exists before the
    // reader spawns, so there's no listener race to hold the banner for.
    let session_id = ssh::connect(state, sink, config, false).await?;

    eprintln!("[已连接 session={}，Ctrl+D 退出]", session_id);

    // Clone the session map Arc so the blocking stdin reader can send input
    // without holding a reference to the stack-local AppState.
    let sessions = Arc::clone(&state.ssh_sessions);
    let sid = session_id.clone();
    let stdin_task = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut buf = [0u8; 4096];
        loop {
            match std::io::stdin().read(&mut buf) {
                Ok(0) => break, // EOF (Ctrl+D)
                Ok(n) => {
                    let data = buf[..n].to_vec();
                    let Ok(map) = sessions.lock() else { break };
                    let Some(session) = map.get(&sid) else { break };
                    if session
                        .command_tx
                        .send(ssh::SessionCommand::Input(data))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let _ = stdin_task.await;
    let _ = ssh::disconnect(state, &session_id).await;
    Ok(())
}

async fn cmd_sftp(
    state: &AppState,
    action: SftpAction,
    json: bool,
    yes: bool,
) -> Result<(), String> {
    match action {
        SftpAction::Ls { connection, path } => {
            let mut config = find_connection(state, &connection)?;
            resolve_secrets(state, &mut config)?;
            let handle = ssh::dial_and_authenticate(state, &config, false).await?;
            let sftp = open_sftp(&handle).await?;

            let entries = sftp_list(&sftp, &path).await?;
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            if json {
                println!("{}", serde_json::to_string_pretty(&entries).unwrap());
            } else {
                for e in &entries {
                    let kind = if e.is_dir { "📁" } else { "📄" };
                    println!("{} {:<40} {:>10}  {}", kind, e.name, e.size, e.permissions);
                }
            }
            Ok(())
        }
        SftpAction::Get {
            connection,
            remote,
            local,
        } => {
            let mut config = find_connection(state, &connection)?;
            resolve_secrets(state, &mut config)?;
            let handle = ssh::dial_and_authenticate(state, &config, false).await?;
            let sftp = open_sftp(&handle).await?;

            sftp_download_file(&sftp, &remote, &local).await?;
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            if !json {
                println!("✓ 已下载: {} → {}", remote, local);
            }
            Ok(())
        }
        SftpAction::Put {
            connection,
            local,
            remote,
        } => {
            // Matches the MCP policy: file tools ALWAYS require human
            // acknowledgement regardless of the command rules. On a terminal
            // that acknowledgement is the explicit `--yes` flag.
            if !yes {
                return Err(format!(
                    "⛔ sftp put 会覆盖远端文件，必须显式确认。\n  本地: {local}\n  远端: {remote}\n确认无误请加 --yes 重试。"
                ));
            }
            let mut config = find_connection(state, &connection)?;
            resolve_secrets(state, &mut config)?;
            let handle = ssh::dial_and_authenticate(state, &config, false).await?;
            let sftp = open_sftp(&handle).await?;

            sftp_upload_file(&sftp, &local, &remote).await?;
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            if !json {
                println!("✓ 已上传: {} → {}", local, remote);
            }
            Ok(())
        }
        SftpAction::Mkdir { connection, path } => {
            let mut config = find_connection(state, &connection)?;
            resolve_secrets(state, &mut config)?;
            let handle = ssh::dial_and_authenticate(state, &config, false).await?;
            let sftp = open_sftp(&handle).await?;

            sftp.create_dir(&path)
                .await
                .map_err(|e| format!("创建目录失败: {}", e))?;
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            if !json {
                println!("✓ 已创建目录: {}", path);
            }
            Ok(())
        }
        SftpAction::Rm { connection, path } => {
            if !yes {
                return Err(format!(
                    "⛔ sftp rm 会删除远端文件，必须显式确认。\n  远端: {path}\n确认无误请加 --yes 重试。"
                ));
            }
            let mut config = find_connection(state, &connection)?;
            resolve_secrets(state, &mut config)?;
            let handle = ssh::dial_and_authenticate(state, &config, false).await?;
            let sftp = open_sftp(&handle).await?;

            // Try removing as file first, then as directory. Keep both errors:
            // discarding the file error made a permission-denied FILE surface
            // as an RMDIR failure — a message about an operation that was never
            // intended, hiding the real cause.
            if let Err(file_err) = sftp.remove_file(&path).await {
                sftp.remove_dir(&path).await.map_err(|dir_err| {
                    format!("删除失败: 删文件失败({file_err})，删目录失败({dir_err})")
                })?;
            }
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            if !json {
                println!("✓ 已删除: {}", path);
            }
            Ok(())
        }
        SftpAction::Rename {
            connection,
            old,
            new,
        } => {
            if !yes {
                return Err(format!(
                    "⛔ sftp rename 会覆盖远端路径，必须显式确认。\n  原路径: {old}\n  新路径: {new}\n确认无误请加 --yes 重试。"
                ));
            }
            let mut config = find_connection(state, &connection)?;
            resolve_secrets(state, &mut config)?;
            let handle = ssh::dial_and_authenticate(state, &config, false).await?;
            let sftp = open_sftp(&handle).await?;

            sftp.rename(&old, &new)
                .await
                .map_err(|e| format!("重命名失败: {}", e))?;
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            if !json {
                println!("✓ 已重命名: {} → {}", old, new);
            }
            Ok(())
        }
    }
}

// ============ SFTP helpers (direct russh-sftp, no session map needed) ============

async fn open_sftp(
    handle: &russh::client::Handle<ssh::SshClient>,
) -> Result<russh_sftp::client::SftpSession, String> {
    let channel = handle
        .channel_open_session()
        .await
        .map_err(|e| format!("SFTP 通道打开失败: {}", e))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| format!("SFTP 子系统请求失败: {}", e))?;
    russh_sftp::client::SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| format!("SFTP 会话初始化失败: {}", e))
}

async fn sftp_list(
    sftp: &russh_sftp::client::SftpSession,
    path: &str,
) -> Result<Vec<FileEntry>, String> {
    // Resolve ~ like the GUI does
    let resolved = if path == "~" || path.starts_with("~/") {
        let home = sftp
            .canonicalize(".")
            .await
            .map_err(|e| format!("解析主目录失败: {}", e))?;
        let trimmed = home.trim_end_matches('/');
        match path.strip_prefix('~').unwrap_or("").trim_start_matches('/') {
            "" => trimmed.to_string(),
            suffix => format!("{}/{}", trimmed, suffix),
        }
    } else {
        path.to_string()
    };

    let entries = sftp
        .read_dir(&resolved)
        .await
        .map_err(|e| format!("读取目录失败: {}", e))?;
    let mut files = Vec::new();
    for entry in entries {
        let name = entry.file_name().to_string();
        if name == "." || name == ".." {
            continue;
        }
        let file_type = entry.file_type();
        let full_path = if resolved.ends_with('/') {
            format!("{}{}", resolved, name)
        } else {
            format!("{}/{}", resolved, name)
        };
        files.push(FileEntry {
            name,
            path: full_path,
            is_dir: file_type.is_dir(),
            size: entry.metadata().size.unwrap_or(0),
            permissions: format!("{}", entry.metadata().permissions()),
            modified: entry
                .metadata()
                .mtime
                .map(|t| t.to_string())
                .unwrap_or_default(),
        });
    }
    files.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then(a.name.cmp(&b.name)));
    Ok(files)
}

async fn sftp_download_file(
    sftp: &russh_sftp::client::SftpSession,
    remote: &str,
    local: &str,
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    // open() = READ
    let mut remote_file = sftp
        .open(remote)
        .await
        .map_err(|e| format!("打开远程文件失败: {}", e))?;

    let mut local_file = tokio::fs::File::create(local)
        .await
        .map_err(|e| format!("创建本地文件失败: {}", e))?;

    // Chunked transfer (32 KiB, same as GUI)
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        use tokio::io::AsyncReadExt;
        let n = remote_file
            .read(&mut buf)
            .await
            .map_err(|e| format!("读取失败: {}", e))?;
        if n == 0 {
            break;
        }
        local_file
            .write_all(&buf[..n])
            .await
            .map_err(|e| format!("写入失败: {}", e))?;
    }
    Ok(())
}

async fn sftp_upload_file(
    sftp: &russh_sftp::client::SftpSession,
    local: &str,
    remote_dir: &str,
) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let filename = std::path::Path::new(local)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("无法提取文件名")?;
    let remote_path = if remote_dir.ends_with('/') {
        format!("{}{}", remote_dir, filename)
    } else {
        format!("{}/{}", remote_dir, filename)
    };

    let mut local_file = tokio::fs::File::open(local)
        .await
        .map_err(|e| format!("读取本地文件失败: {}", e))?;
    // create() = CREATE|TRUNCATE|WRITE → overwrite semantics
    let mut remote_file = sftp
        .create(&remote_path)
        .await
        .map_err(|e| format!("创建远程文件失败: {}", e))?;

    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let n = local_file
            .read(&mut buf)
            .await
            .map_err(|e| format!("读取失败: {}", e))?;
        if n == 0 {
            break;
        }
        remote_file
            .write_all(&buf[..n])
            .await
            .map_err(|e| format!("写入失败: {}", e))?;
    }
    let _ = remote_file.flush().await;
    Ok(())
}
