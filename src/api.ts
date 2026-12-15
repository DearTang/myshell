import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

// ============ Types ============

export type ConnType = "ssh" | "sftp" | "ftp" | "local" | "telnet" | "serial";

export type FtpTls = "none" | "implicit" | "explicit";

export type ProxyType = "none" | "socks5" | "http";

export interface ConnectionConfig {
  id: string;
  name: string;
  host: string;
  port: number;
  username: string;
  auth_method: string;
  password?: string;
  /** Private-key passphrase. Backend stores it encrypted in the OS keyring. */
  key_passphrase?: string;
  /** Authenticate with the local SSH agent instead of an imported key. */
  use_agent?: boolean;
  /** ProxyJump target: another saved connection's id. */
  jump_connection_id?: string;
  /** OpenSSH-style ProxyCommand run on the local machine before SSH. */
  proxy_command?: string;
  /** Forward the local SSH agent to the remote session. */
  forward_agent?: boolean;
  /** Stored OTP seed exists (read-only flag). */
  has_otp?: boolean;
  /** OTP kind: "totp" | "hotp". */
  otp_kind?: string;
  /** Transient OTP seed typed in the dialog (never returned by the backend). */
  otp_secret?: string;
  /** Explicit request to delete the stored OTP seed. */
  clear_otp?: boolean;
  /** OpenSSH user certificate (transient; never returned by the backend). */
  certificate_pub?: string;
  /** Explicit request to delete the stored certificate. */
  clear_certificate?: boolean;
  /** Whether a stored user certificate exists (read-only flag). */
  has_certificate?: boolean;
  serial_baud_rate?: number;
  serial_data_bits?: number;
  serial_parity?: string;
  serial_stop_bits?: number;
  serial_flow_control?: string;
  /** Private key PEM content. **The backend never returns this** — the Rust
   * type marks it `skip_serializing`, so `getConnections` yields
   * `has_private_key` instead and the renderer never holds a key. Send one
   * only to REPLACE a stored key; leaving it undefined keeps the existing one
   * (empty means "no new key", not "delete the stored key"). */
  private_key_pem?: string;
  /** Whether a private key is stored for this connection. Stands in for the
   * PEM on the wire so the dialog can render "已加密存储" without the secret. */
  has_private_key?: boolean;
  /** Explicit request to DELETE the stored private key (the dialog's ✕).
   * Omitting `private_key_pem` does NOT delete it — that is the default, since
   * an ordinary edit never carries a PEM. */
  clear_private_key?: boolean;
  conn_type?: ConnType;
  group_path?: string;
  ftp_tls?: FtpTls;
  ftp_passive?: boolean;
  /** Proxy type. "none" = direct. Backend reads proxy_* fields only when
   * this is "socks5" or "http". Default "none" for migrated connections. */
  proxy_type?: ProxyType;
  /** Proxy server host (encrypted at rest via proxy_host_enc). */
  proxy_host?: string;
  proxy_port?: number;
  proxy_username?: string;
  /** Transient plaintext. Stored in OS keyring under `{conn_id}.myshell.proxy`
   * when non-empty — never persisted to SQLite. Empty on edit means "keep
   * existing keyring value"; backend reads from keyring at connect time. */
  proxy_password?: string;
  /** Local terminal only (conn_type === "local"): shell executable to spawn
   * — e.g. "pwsh.exe", "cmd.exe", "wsl.exe", or an absolute path. Ignored for
   * ssh/sftp/ftp. Plain column (a program path isn't a secret). Matches the
   * Rust field name verbatim (serde default = snake_case, like the other
   * fields here). */
  shell_path?: string;
  /** Local terminal only: optional shell args (e.g. "-d Ubuntu"). */
  shell_args?: string;
  /** Optional command auto-executed right after the shell starts (e.g.
   * "claude" to launch on open). Currently honored for local terminals. */
  init_command?: string;
  /** Optional per-connection terminal font override (family name). When set,
   * takes precedence over the global terminal font for this connection's
   * tabs. Empty/undefined = use the global setting. Plain column. */
  terminal_font?: string;
  /** TCP dial address-family preference: "auto" (default) | "ipv4" | "ipv6".
   * Honored for SSH/SFTP only. "auto" = let the OS try both. Plain column. */
  address_family?: string;
  /** Per-connection connect timeout in seconds. undefined = 10s default. */
  connect_timeout_secs?: number;
  /** SSH keepalive interval in seconds. undefined = 15s default. */
  keepalive_interval_secs?: number;
  /** Suppress shell idle auto-logout (TMOUT) by injecting `export TMOUT=0`
   * once at shell start. Safe for restricted accounts (no extra channel).
   * Default false. */
  suppress_tmout?: boolean;
  created_at: string;
}

export interface FileEntry {
  name: string;
  path: string;
  is_dir: boolean;
  size: number;
  permissions: string;
  modified: string;
}

export interface SplitPane {
  sessionId?: string;
  connectionId?: string;
  connType?: ConnType;
  status?: Tab["status"];
  config?: ConnectionConfig;
  errorMessage?: string;
  /** 布局切换/重连前抓取的 scrollback，新 xterm 挂载时消费。 */
  reconnectSnapshot?: string;
}

export interface Tab {
  id: string;
  name: string;
  sessionId?: string;
  /** mcp = 轻量 MCP 专属会话标签（纯后台调用时创建，不额外拨号占 SSH PTY；
   *  若同一实例后续发起 gui 通道命令，原地升级为 terminal）。 */
  type: "terminal" | "sftp" | "ftp" | "mcp";
  connType?: ConnType;
  ftpSessionId?: string;
  /** 分屏的第二个终端 pane。主 pane 继续用 Tab 自身的 session 字段；
   *  undefined = 单 pane。只对 SSH 终端生效，不随会话持久化。 */
  split?: SplitPane;
  /** 分屏方向：row = 左右，column = 上下。 */
  splitLayout?: "row" | "column";
  /** 主 pane 在分割轴上的占比（0.2–0.8），默认 0.5。 */
  splitRatio?: number;
  /** 当前活动 pane；主线程与底栏都跟随它。 */
  activePane?: "main" | "split";
  /** ConnectionConfig.id this tab was opened from. Stable across reconnects
   * (unlike sessionId which is a fresh UUID each connect). Used as the key
   * for command_history persistence so history survives tab close/reopen. */
  connectionId?: string;
  /** When true, this tab is part of the broadcast group: any keystroke in
   * any broadcast-group tab is mirrored to all other broadcast-group tabs
   * (must be terminal-type SSH tabs). SFTP/FTP tabs are excluded. */
  broadcast?: boolean;
  /** Connection status: "connecting" | "connected" | "disconnected" | "error" */
  status?: "connecting" | "connected" | "disconnected" | "error";
  /** Error message when status is "error" */
  errorMessage?: string;
  /** True when the last connect failed because the server's host key changed
   * (stored fingerprint != presented). Drives an inline "reset key & reconnect"
   * action on the error screen instead of the old opaque "Unknown server key". */
  hostKeyMismatch?: boolean;
  /** Connection config for reconnection */
  config?: ConnectionConfig;
  /** Terminal text captured from the old xterm instance right before a
   * reconnect. Written by reconnectOne (reads the old terminal's buffer),
   * consumed once by TerminalPanel on its next mount to restore scrollback
   * history. Cleared after consumption. */
  reconnectSnapshot?: string;
  /** MCP 服务器进程拥有此标签：进程退出/心跳超时/长时间空闲时，GUI 据此
   *  自动关闭标签并断开 SSH。用户手工打开的标签永不带此字段。 */
  mcpOwner?: { pid: number; instanceId: string };
  /** 本会话右侧副屏（普通会话 = AI 助手，MCP 会话 = MCP 记录）的展开状态，
   *  仅运行期有效，不持久化，各标签页完全隔离。 */
  sidePanelOpen?: boolean;
  /** 用户是否曾手动切换过本会话右侧副屏：MCP 首次调用自动展开只尊重未手动
   *  操作过的会话，用户手动关闭后不再自动弹出。 */
  sidePanelUserToggled?: boolean;
}

// ============ Connection API ============

export async function getConnections(): Promise<ConnectionConfig[]> {
  return await invoke("get_connections");
}

// ============ Vault API ============
//
// Master-password gate. App.tsx calls vaultStatus() on startup to decide
// between rendering the setup screen (no on-disk vault yet) or the unlock
// screen (vault exists, master key not yet loaded into AppState). Until
// one of these resolves, all connection commands return "Vault 未解锁".

export interface VaultStatus {
  initialized: boolean;
  unlocked: boolean;
}

export async function vaultStatus(): Promise<VaultStatus> {
  return await invoke("vault_status");
}

export async function setupVault(passphrase: string): Promise<void> {
  await invoke("setup_vault", { passphrase });
}

export async function unlockVault(passphrase: string): Promise<void> {
  await invoke("unlock_vault", { passphrase });
}

/** Lock the vault (clear DEK from memory). Requires re-entering the master password. */
export async function lockVault(): Promise<void> {
  await invoke("lock_vault");
}

export async function changeMasterPassword(
  oldPassphrase: string,
  newPassphrase: string
): Promise<void> {
  await invoke("change_master_password", { oldPassphrase, newPassphrase });
}

export async function verifyPassword(passphrase: string): Promise<boolean> {
  return await invoke("verify_password", { passphrase });
}

export interface LockoutInfo {
  consecutiveFailures: number;
  dailyFailures: number;
  lastFailureTime: number | null;
  lockoutRemaining: number | null;
  isLocked: boolean;
}

export async function getLockoutInfo(): Promise<LockoutInfo> {
  return await invoke("get_lockout_info");
}

/**
 * Atomically verify the master password AND return the stored connection
 * password. Verification happens in the backend — the reveal step cannot be
 * bypassed by calling a decrypt-only command.
 */
export async function revealConnectionPassword(
  id: string,
  passphrase: string
): Promise<string | null> {
  return await invoke("reveal_connection_password", { id, passphrase });
}

/** Atomically verify the master password AND return the stored proxy password. */
export async function revealConnectionProxyPassword(
  id: string,
  passphrase: string
): Promise<string | null> {
  return await invoke("reveal_connection_proxy_password", { id, passphrase });
}

// ============ Backup API ============

export interface BackupInfo {
  version: string;
  timestamp: number;
  files: string[];
  timestampStr: string;
}

export async function listBackups(): Promise<BackupInfo[]> {
  return await invoke("list_backups");
}

export async function rollbackBackup(version: string): Promise<string> {
  return await invoke("rollback_backup", { version });
}

export async function getAppVersion(): Promise<string> {
  return await invoke("get_app_version");
}

/** 上次确认过更新日志的版本（null = 从未）。Rust 侧文件持久化——
 *  不用 localStorage：WebView2 的 localStorage LevelDB 日志一旦被非正常
 *  退出写坏，后续所有写入都读不回来（更新日志弹窗每次启动都复现的根因）。 */
export async function getWhatsnewAck(): Promise<string | null> {
  return await invoke("get_whatsnew_ack");
}

/** 记录「用户已看过该版本的更新日志」，下个版本前不再弹出。 */
export async function ackWhatsnew(version: string): Promise<void> {
  await invoke("ack_whatsnew", { version });
}

export async function getPreviousVersion(): Promise<string | null> {
  return await invoke("get_previous_version");
}

export async function saveConnection(config: ConnectionConfig): Promise<void> {
  await invoke("save_connection", { config });
}

export async function deleteConnection(id: string): Promise<void> {
  await invoke("delete_connection", { id });
}

/** Forget the stored host key for (host, port) so the next connect re-runs
 * trust-on-first-use. Recovery for a legitimate server-side host-key change
 * (reinstall / regenerated host keys) that would otherwise be rejected
 * forever as "Unknown server key". */
export async function resetKnownHost(host: string, port: number): Promise<void> {
  await invoke("reset_known_host", { host, port });
}

export async function copyConnection(id: string): Promise<ConnectionConfig> {
  return await invoke("copy_connection", { srcId: id });
}

/**
 * Move a connection into another folder by rewriting only its `group_path`.
 * Single-column UPDATE by id equality — does NOT re-encrypt host/user/key or
 * touch the OS keyring (unlike saveConnection). `newGroupPath` of "/" unfiles.
 */
export async function moveConnection(connId: string, newGroupPath: string): Promise<void> {
  await invoke("move_connection", { connId, newGroupPath });
}

// ============ Import/Export API ============
//
// Encrypted dump format: AES-256-GCM(pbkdf2-hmac-sha256(passphrase, salt, 200k) || plaintext).
// Plaintext is JSON with all connection fields INCLUDING passwords pulled from
// the OS keychain. The dump file contains NO plaintext credentials — opening
// it in a text editor shows only base64 ciphertext + KDF params.

/** Outcome of an export. `missingCredentials` lists connections whose stored
 *  password could not be read (keyring unavailable / corrupt / decrypt failed)
 *  — the dump is still written, but those connections come back without a
 *  working credential, so the UI MUST surface the list rather than claiming a
 *  complete backup. */
export interface ExportConnectionsResult {
  exported: number;
  missingCredentials: string[];
}

export async function exportConnections(
  passphrase: string,
  path: string,
): Promise<ExportConnectionsResult> {
  return await invoke("export_connections", { passphrase, path });
}

export async function importConnections(passphrase: string, path: string): Promise<number> {
  return await invoke("import_connections", { passphrase, path });
}

// ============ Folder API ============

export async function listFolders(): Promise<string[]> {
  return await invoke("list_folders");
}

export async function saveFolder(path: string): Promise<void> {
  await invoke("save_folder", { path });
}

/** Delete a folder. Cascade-deletes descendants and moves any child
 * connections to root; the backend returns a one-line summary of what it did.
 * The frontend confirms with the user first when the folder is non-empty. */
export async function deleteFolder(path: string): Promise<string> {
  return invoke("delete_folder", { path });
}

export async function renameFolder(oldPath: string, newPath: string): Promise<void> {
  await invoke("rename_folder", { oldPath, newPath });
}

/** Rename a connection without re-saving the full encrypted row. `name` is a
 * plaintext column, so this is a lightweight single-column UPDATE. */
export async function renameConnection(id: string, newName: string): Promise<void> {
  await invoke("rename_connection", { id, newName });
}

/** A connection in the recycle bin. The backend flattens its ConnectionConfig
 * fields alongside `deleted_at`, so this mirrors that shape. */
export interface DeletedConnection extends ConnectionConfig {
  deletedAt: string;
}

/** List soft-deleted connections (newest-deleted first) for the recycle bin. */
export async function getDeletedConnections(): Promise<DeletedConnection[]> {
  return invoke("get_deleted_connections");
}

/** Restore a soft-deleted connection by clearing its deleted_at. */
export async function restoreConnection(id: string): Promise<void> {
  await invoke("restore_connection", { id });
}

/** Permanently delete a single recycled connection (also purges its keyring). */
export async function purgeConnection(id: string): Promise<void> {
  await invoke("purge_connection", { id });
}

/** Empty the recycle bin: hard-delete every soft-deleted connection + keyring. */
export async function purgeAllDeletedConnections(): Promise<void> {
  await invoke("purge_all_deleted_connections");
}

// ============ Command History API ============
//
// Per-connection shell command history with optional pinning. Pinned
// entries bypass the 50-row rolling window and surface at the top of the
// list returned by listCommandHistory. History is keyed by ConnectionConfig
// id (not sessionId) so it survives reconnects.

export interface CommandHistoryItem {
  id: number;
  command: string;
  pinned: boolean;
  createdAt: string;
}

export async function addCommandHistory(connectionId: string, command: string): Promise<number> {
  return await invoke("add_command_history", { connectionId, command });
}

export async function listCommandHistory(connectionId: string): Promise<CommandHistoryItem[]> {
  return await invoke("list_command_history", { connectionId });
}

export async function setCommandHistoryPinned(id: number, pinned: boolean): Promise<void> {
  await invoke("set_command_history_pinned", { id, pinned });
}

export async function deleteCommandHistory(id: number): Promise<void> {
  await invoke("delete_command_history", { id });
}

export async function clearCommandHistory(connectionId: string, includePinned: boolean): Promise<void> {
  await invoke("clear_command_history", { connectionId, includePinned });
}

// ============ Quick Commands API ============
//
// User-defined reusable command snippets. `connectionId` is null for global
// scope (every server) or a ConnectionConfig.id for per-server scope. Stored
// as plaintext (commands aren't secrets). Keyed by connectionId (stable across
// reconnects), same convention as Command History.

export interface QuickCommandItem {
  id: number;
  connectionId: string | null;
  label: string;
  command: string;
  sortOrder: number;
}

/** Flattened item for the terminal execution panel: union of global + current
 * connection commands, with isGlobal for grouping. */
export interface QuickCommandExecItem {
  id: number;
  isGlobal: boolean;
  label: string;
  command: string;
}

export async function addQuickCommand(
  connectionId: string | null,
  label: string,
  command: string
): Promise<number> {
  return await invoke("add_quick_command", { connectionId, label, command });
}

export async function listQuickCommands(connectionId: string | null): Promise<QuickCommandItem[]> {
  return await invoke("list_quick_commands", { connectionId });
}

export async function listQuickCommandsForConnection(
  connectionId: string
): Promise<QuickCommandExecItem[]> {
  return await invoke("list_quick_commands_for_connection", { connectionId });
}

export async function updateQuickCommand(
  id: number,
  label: string,
  command: string
): Promise<void> {
  await invoke("update_quick_command", { id, label, command });
}

export async function updateQuickCommandOrder(id: number, sortOrder: number): Promise<void> {
  await invoke("update_quick_command_order", { id, sortOrder });
}

export async function deleteQuickCommand(id: number): Promise<void> {
  await invoke("delete_quick_command", { id });
}

// ============ Port Forwarding API ============
//
// SSH tunnels (local -L / remote -R). Rules are plaintext in SQLite (host
// names and ports expose topology, same class as the connection's host) so
// this API works with the vault still locked. Credentials never live here —
// each rule references a connection whose password/key stay in the keyring.

export type ForwardDirection = "local" | "remote" | "dynamic" | "http";

/** Live tunnel snapshot; absent while the rule is stopped. */
export interface TunnelStatus {
  ruleId: string;
  /** "listening" | "forwarding" | "error" */
  state: string;
  bytesIn: number;
  bytesOut: number;
  connections: number;
  /** Non-empty when the tunnel failed after starting. */
  error: string;
}

export interface ForwardRule {
  id: string;
  name: string;
  connectionId: string;
  direction: ForwardDirection;
  bindHost: string;
  bindPort: number;
  targetHost: string;
  targetPort: number;
  enabled: boolean;
  createdAt: string;
  tunnel: TunnelStatus | null;
}

/** List every rule with its live tunnel state. Empty `id` on save = new. */
export async function forwardListRules(): Promise<ForwardRule[]> {
  return await invoke("forward_list_rules");
}

export async function forwardSaveRule(rule: ForwardRule): Promise<string> {
  return await invoke("forward_save_rule", { rule });
}

export async function forwardDeleteRule(id: string): Promise<void> {
  await invoke("forward_delete_rule", { id });
}

export async function forwardSetEnabled(
  id: string,
  enabled: boolean
): Promise<void> {
  await invoke("forward_set_enabled", { id, enabled });
}

/** Start a tunnel. Resolves the rule's connection credentials server-side. */
export async function forwardStart(id: string): Promise<number> {
  return await invoke("forward_start", { id });
}

export async function forwardStop(id: string): Promise<void> {
  await invoke("forward_stop", { id });
}

// ============ Server Info API ============

export interface ServerInfo {
  osPretty: string;
  kernel: string;
  /** 远端主机名（hostname，回退 /proc/sys/kernel/hostname）。取不到时为空串。 */
  hostname: string;
  /** CPU 型号（x86 的 model name / ARM 的 Hardware）。容器里可能为空。 */
  cpuModel: string;
  cpuCores: number;
  memTotalBytes: number;
  memUsedBytes: number;
  memUsagePct: number;
  cpuUsagePct: number;
  diskTotalBytes: number;
  diskUsedBytes: number;
  diskTotalPct: number;
  diskMaxDev: string;
  diskMaxMount: string;
  diskMaxSize: string;
  diskMaxUsed: string;
  diskMaxPct: number;
  /** 硬件块设备聚合读写速率（字节/秒）。分区与 dm-/md- 等堆叠设备不计入，
      避免同一份 I/O 被数两遍。 */
  diskReadBps: number;
  diskWriteBps: number;
  /** 物理网卡聚合收发速率（字节/秒）。lo 与 veth/docker/br-/tun 等虚拟设备
      不计入。 */
  netRxBps: number;
  netTxBps: number;
  /** 到本机 loopback 的 TCP 连接耗时（毫秒）。0 = 测量失败（如无 /dev/tcp）。 */
  latencyMs: number;
  /** /proc/loadavg 的 1/5/15 分钟负载平均值。 */
  loadavg1: number;
  loadavg5: number;
  loadavg15: number;
  /** Swap 总量/已用（字节）。未启用 swap 时两者均为 0。 */
  swapTotalBytes: number;
  swapUsedBytes: number;
  /** 开机时长（秒，/proc/uptime 整秒）。 */
  uptimeSecs: number;
  /** 探测时的进程数（/proc 下的 pid 目录数）。 */
  processes: number;
  stale: boolean;
}

export async function sshGetServerInfo(sessionId: string): Promise<ServerInfo> {
  return await invoke("ssh_get_server_info", { sessionId });
}

// ============ SSH API ============

export async function sshConnect(config: ConnectionConfig): Promise<string> {
  return await invoke("ssh_connect", { config });
}

export async function sshSend(sessionId: string, data: string): Promise<void> {
  await invoke("ssh_send", { sessionId, data });
}

export async function sshResize(
  sessionId: string,
  cols: number,
  rows: number
): Promise<void> {
  await invoke("ssh_resize", { sessionId, cols, rows });
}

export async function sshDisconnect(sessionId: string): Promise<void> {
  await invoke("ssh_disconnect", { sessionId });
}

/**
 * Tell the backend this session's ssh_output listener is attached. Releases
 * the reader's startup hold so connect-time banner bytes (MOTD / "Last
 * login") captured before the listener existed are delivered instead of
 * dropped. No-op when the session is unknown / already gone.
 */
export async function sshReady(sessionId: string): Promise<void> {
  await invoke("ssh_ready", { sessionId });
}

// ============ Local Terminal API ============
//
// Local PTY terminals (conn_type === "local"). They reuse the SSH event
// channel (onSshOutput / onSshClosed), so only these four commands differ —
// TerminalPanel branches on connType to pick ssh_* vs local_*.

export async function localConnect(config: ConnectionConfig): Promise<string> {
  return await invoke("local_connect", { config });
}

export async function localSend(sessionId: string, data: string): Promise<void> {
  await invoke("local_send", { sessionId, data });
}

export async function localResize(
  sessionId: string,
  cols: number,
  rows: number
): Promise<void> {
  await invoke("local_resize", { sessionId, cols, rows });
}

/** Installed font family names on the host (sorted, deduped) — for the
 * terminal font picker in Settings and per-connection config. Empty list on
 * failure (picker then degrades to free-text entry). */
export async function listSystemFonts(): Promise<string[]> {
  return invoke<string[]>("list_system_fonts");
}

export async function localDisconnect(sessionId: string): Promise<void> {
  await invoke("local_disconnect", { sessionId });
}

// Telnet / serial share the SSH terminal event/ready contract, but have their
// own transport commands. Keep them explicit so non-SSH tabs never fall back
// to ssh_* by accident.
export async function telnetConnect(config: ConnectionConfig, cols = 80, rows = 24): Promise<string> {
  return await invoke("telnet_connect", { config, cols, rows });
}
export async function telnetSend(sessionId: string, data: string): Promise<void> {
  await invoke("telnet_send", { sessionId, data });
}
export async function telnetResize(sessionId: string, cols: number, rows: number): Promise<void> {
  await invoke("telnet_resize", { sessionId, cols, rows });
}
export async function telnetDisconnect(sessionId: string): Promise<void> {
  await invoke("telnet_disconnect", { sessionId });
}
export async function serialConnect(config: ConnectionConfig, cols = 80, rows = 24): Promise<string> {
  return await invoke("serial_connect", { config, cols, rows });
}
export async function serialSend(sessionId: string, data: string): Promise<void> {
  await invoke("serial_send", { sessionId, data });
}
export async function serialResize(sessionId: string, cols: number, rows: number): Promise<void> {
  await invoke("serial_resize", { sessionId, cols, rows });
}
export async function serialDisconnect(sessionId: string): Promise<void> {
  await invoke("serial_disconnect", { sessionId });
}

// ============ Connection Test ============

/**
 * Probe a connection config WITHOUT registering a persistent session or
 * opening a tab. Mirrors the save flow's credential handling: typed
 * password/proxy_password are passed inline; when absent and `config.id`
 * exists, the backend resolves them from the keyring (edit mode). Wrapped in
 * a server-side 15s timeout. Ok = success message (e.g. "连接成功（123 ms，认证方式=密码）");
 * Err = failure reason (auth / network / timeout).
 */
export async function testConnection(config: ConnectionConfig): Promise<string> {
  return await invoke("test_connection", { config });
}

// ============ Elevation (run as admin) ============

/** Whether MyShell is running elevated (admin on Windows, root on Unix). */
export async function isElevated(): Promise<boolean> {
  return invoke<boolean>("is_elevated");
}

/**
 * Re-launch MyShell elevated via the UAC consent dialog; the current process
 * exits after launching. Rejects if the user cancels UAC (we then stay as-is).
 */
export async function restartAsAdmin(): Promise<void> {
  await invoke("restart_as_admin");
}

// ============ SFTP API ============

export async function sftpListDir(
  sessionId: string,
  path: string
): Promise<FileEntry[]> {
  return await invoke("sftp_list_dir", { sessionId, path });
}

export async function sftpMkdir(
  sessionId: string,
  path: string
): Promise<void> {
  await invoke("sftp_mkdir", { sessionId, path });
}

export async function sftpRemove(
  sessionId: string,
  path: string
): Promise<void> {
  await invoke("sftp_remove", { sessionId, path });
}

export async function sftpRename(
  sessionId: string,
  oldPath: string,
  newPath: string
): Promise<void> {
  await invoke("sftp_rename", { sessionId, oldPath, newPath });
}

// ============ SFTP Transfer (upload / download) ============
//
// Batch, files-only, overwrite. Progress streams via onSftpTransferProgress
// (once per file + throttled within large files); completion — with any
// per-file errors — via onSftpTransferDone. Fatal failures (no session,
// channel can't open) reject the returned promise; there is no separate error
// event. Subscribe BEFORE calling so early progress events aren't missed.

export interface SftpTransferProgressPayload {
  requestId: string;
  /** "upload" | "download" — drives the overlay label. */
  phase: string;
  currentFile: string;
  fileIndex: number;
  fileCount: number;
  bytesDone: number;
  bytesTotal: number;
}

export interface SftpTransferDonePayload {
  requestId: string;
  errors: string[];
  /** 本次上传在远端新建的目录数（文件夹拖拽上传）；其它传输恒为 0。 */
  createdDirs: number;
  resumedFiles?: number;
  resumeFallbacks?: number;
}

export async function sftpUpload(
  sessionId: string,
  localPaths: string[],
  remoteDestDir: string,
  requestId: string,
  resume?: boolean,
  resumeFallback?: string,
  speedLimitKbps?: number,
): Promise<void> {
  await invoke("sftp_upload", {
    sessionId,
    localPaths,
    remoteDestDir,
    requestId,
    resume: resume ?? false,
    resumeFallback: resumeFallback ?? "restart",
    speedLimitKbps: speedLimitKbps ?? 0,
  });
}

/**
 * Batch-download remote files/folders. Folders are expanded recursively on
 * the Rust side (subtree lands under `<dest>/<folder-name>/...`); files run
 * on `concurrency` parallel workers (Rust clamps 1..=16).
 */
export async function sftpDownload(
  sessionId: string,
  remotePaths: string[],
  localDestDir: string,
  requestId: string,
  concurrency?: number,
  resume?: boolean,
  resumeFallback?: string,
  speedLimitKbps?: number,
): Promise<void> {
  await invoke("sftp_download", {
    sessionId,
    remotePaths,
    localDestDir,
    requestId,
    concurrency: concurrency ?? 3,
    resume: resume ?? false,
    resumeFallback: resumeFallback ?? "restart",
    speedLimitKbps: speedLimitKbps ?? 0,
  });
}

/** Live progress for a transfer (filtered by requestId). */
export function onSftpTransferProgress(
  requestId: string,
  handler: (p: SftpTransferProgressPayload) => void
): Promise<UnlistenFn> {
  return listen<SftpTransferProgressPayload>("sftp_transfer_progress", (event) => {
    if (event.payload.requestId === requestId) handler(event.payload);
  });
}

/** Transfer finished — handler receives the list of per-file errors (empty if all OK).
 * `createdDirs` 是本次上传在远端新建的目录数（文件夹拖拽上传），其它传输恒为 0。 */
export function onSftpTransferDone(
  requestId: string,
  handler: (errors: string[], createdDirs: number) => void
): Promise<UnlistenFn> {
  return listen<SftpTransferDonePayload>("sftp_transfer_done", (event) => {
    if (event.payload.requestId === requestId) {
      handler(event.payload.errors, event.payload.createdDirs);
    }
  });
}

/** 拖拽上传前的冲突预检结果（Rust `sftp::ConflictReport`）。 */
export interface SftpDirConflictReport {
  /** 解析后的远端目标绝对路径（`~` 已展开），上传直接用这个。 */
  resolvedDest: string;
  /** 目标目录是否存在且确实是目录；false 时前端应回退主目录。 */
  destExists: boolean;
  /** 批次内重名的目录名（提示用）。 */
  duplicateDirs: string[];
  /** 批次内重名、需要从本次上传中剔除的本地路径（精确到项）。 */
  duplicatePaths: string[];
  /** 远端已存在的同名目录名。 */
  existingDirs: string[];
}

/**
 * 只读预检：目标目录是否可用、批次内有无重名目录、远端有无同名目录。
 * 不做任何写入。失败（断连/权限）时调用方应中止上传，而不是继续覆盖。
 */
export async function sftpCheckDirConflicts(
  sessionId: string,
  localPaths: string[],
  remoteDestDir: string
): Promise<SftpDirConflictReport> {
  return await invoke("sftp_check_dir_conflicts", { sessionId, localPaths, remoteDestDir });
}
/**
 * 服务端上传能力（Rust `ssh::UploadCapabilities`）。拖拽上传据此选通道：
 * SFTP 可用走 SFTP（含冲突预检），否则 lrzsz 可用走 ZMODEM，两者皆无给安装指引。
 */
export interface UploadCapabilities {
  /** SFTP 子系统是否可用（真实开过一次并完成 INIT 握手）。 */
  sftpAvailable: boolean;
  /** 远端是否同时有 rz 与 sz（lrzsz）。 */
  zmodemAvailable: boolean;
  /** 探测是否跑完。false = exec 通道也不可用/超时，两条路径都未确认。 */
  probeCompleted: boolean;
  /** 探测到的包管理器（apt-get / dnf / yum / apk / zypper / pacman）。 */
  packageManager: string | null;
  /** 安装 lrzsz 的具体命令；探测到包管理器时才有。 */
  installHint: string | null;
  /** 探测结论或失败原因，直接展示给用户。 */
  message: string | null;
}

/** 探测服务端上传能力（结果按 session 缓存，正常只跑一次）。 */
export async function probeUploadCapabilities(
  sessionId: string
): Promise<UploadCapabilities> {
  return await invoke("probe_upload_capabilities", { sessionId });
}

/** Cancel an in-flight SFTP transfer. The backend breaks at the next 32 KB chunk boundary. */
export async function sftpCancelTransfer(requestId: string): Promise<void> {
  await invoke("sftp_cancel_transfer", { requestId });
}

// ============ FTP API ============

export async function ftpConnect(config: ConnectionConfig): Promise<string> {
  return await invoke("ftp_connect", { config });
}

export async function ftpListDir(
  sessionId: string,
  path: string
): Promise<FileEntry[]> {
  return await invoke("ftp_list_dir", { sessionId, path });
}

export async function ftpMkdir(sessionId: string, path: string): Promise<void> {
  await invoke("ftp_mkdir", { sessionId, path });
}

export async function ftpRemove(
  sessionId: string,
  path: string,
  isDir: boolean
): Promise<void> {
  await invoke("ftp_remove", { sessionId, path, isDir });
}

export async function ftpRename(
  sessionId: string,
  oldPath: string,
  newPath: string
): Promise<void> {
  await invoke("ftp_rename", { sessionId, oldPath, newPath });
}

export async function ftpDisconnect(sessionId: string): Promise<void> {
  await invoke("ftp_disconnect", { sessionId });
}

/** Batch-upload local files to the FTP/FTPS server. Same event contract as sftpUpload. */
export async function ftpUpload(
  sessionId: string,
  localPaths: string[],
  remoteDestDir: string,
  requestId: string
): Promise<void> {
  await invoke("ftp_upload", { sessionId, localPaths, remoteDestDir, requestId });
}

/**
 * Batch-download remote files/folders from the FTP/FTPS server (recursive).
 * Runs sequentially server-side (FTP forbids parallel data connections);
 * `concurrency` is accepted for SFTP-API parity and ignored.
 */
export async function ftpDownload(
  sessionId: string,
  remotePaths: string[],
  localDestDir: string,
  requestId: string,
  concurrency?: number
): Promise<void> {
  await invoke("ftp_download", {
    sessionId,
    remotePaths,
    localDestDir,
    requestId,
    concurrency,
  });
}

/** Cancel an in-flight FTP transfer (same cancel table as SFTP). */
export async function ftpCancelTransfer(requestId: string): Promise<void> {
  await invoke("ftp_cancel_transfer", { requestId });
}

// ============ SSH Event Subscriptions ============

export interface SshOutputPayload {
  sessionId: string;
  /** Base64 编码的原始字节。JSON 数字数组会把每个字节展开成一个数字
   *  token，体积膨胀 3–4 倍且序列化开销占输出路径的绝大多数。 */
  dataB64: string;
}

/** 解码后端输出的原始字节（中文 / ANSI / 任意二进制都保持逐字节一致）。 */
export function decodeBase64Bytes(b64: string): Uint8Array {
  const binary = atob(b64);
  const out = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) out[i] = binary.charCodeAt(i);
  return out;
}

/**
 * Subscribe to terminal output for a specific session.
 * The handler receives raw bytes; pass them directly to xterm's term.write().
 * Returns an unlisten function — call it on cleanup.
 */
export function onSshOutput(
  sessionId: string,
  handler: (data: Uint8Array) => void
): Promise<UnlistenFn> {
  return listen<SshOutputPayload>("ssh_output", (event) => {
    if (event.payload.sessionId === sessionId) {
      handler(decodeBase64Bytes(event.payload.dataB64));
    }
  });
}

/**
 * Subscribe to connection-closed events for a specific session.
 * Fires when the server sends EOF/Close or the channel dies unexpectedly.
 */
export function onSshClosed(
  sessionId: string,
  handler: () => void
): Promise<UnlistenFn> {
  return listen<string>("ssh_closed", (event) => {
    if (event.payload === sessionId) handler();
  });
}

// ============ AI API ============

export type AiProvider =
  | "claude"
  | "openai"
  | "ollama"
  | "openai_compatible"
  | "anthropic_compatible";

export interface ChatMessage {
  role: "user" | "assistant" | "system";
  content: string;
}

/** Live terminal context attached to a chat request. Serialized into the
 * system prompt so the model sees the user's current shell state alongside
 * their question. */
export interface AiContext {
  terminalOutput?: string;
  selection?: string;
  inspectData?: string;
  /** Shell hint ("bash" / "powershell" / "pwsh" / "zsh"…) so generated
   * commands use the right syntax. */
  shellHint?: string;
  /** Active connection type — lets the system prompt describe the runtime
   * (remote SSH server vs. the user's own machine). */
  connType?: ConnType;
}

/** Non-secret AI config returned by getAiSettings. The API key is never sent
 * to the frontend — `hasKey` only indicates one is stored in the vault. */
export interface AiSettings {
  provider: AiProvider;
  model?: string;
  baseUrl?: string;
  proxyUrl?: string;
  hasKey: boolean;
  temperature: number;
}

/** Streaming payloads, keyed by requestId so concurrent streams don't cross. */
export interface AiTokenPayload {
  requestId: string;
  token: string;
}

export interface AiDonePayload {
  requestId: string;
}

export interface AiErrorPayload {
  requestId: string;
  error: string;
}

/**
 * Stream a chat completion. Tokens arrive via onAiToken(requestId); the stream
 * ends with onAiDone or onAiError. Subscribe BEFORE calling so no early
 * tokens are missed.
 */
export function aiChat(
  requestId: string,
  messages: ChatMessage[],
  system: string | null,
  context: AiContext | null,
  supplierId?: number | null,
  modelString?: string | null,
): Promise<void> {
  return invoke("ai_chat", {
    requestId,
    messages,
    system,
    context,
    supplierId: supplierId ?? null,
    modelString: modelString ?? null,
  });
}

/** Run the read-only health-inspection script on an SSH/Linux host and stream
 * an AI health report. */
export function aiInspectHealthSsh(
  sessionId: string,
  requestId: string,
  supplierId?: number | null,
  modelString?: string | null,
): Promise<void> {
  return invoke("ai_inspect_health_ssh", {
    sessionId,
    requestId,
    supplierId: supplierId ?? null,
    modelString: modelString ?? null,
  });
}

/** Run the read-only health-inspection script on the local machine and stream
 * an AI health report. */
export function aiInspectHealthLocal(
  requestId: string,
  supplierId?: number | null,
  modelString?: string | null,
): Promise<void> {
  return invoke("ai_inspect_health_local", {
    requestId,
    supplierId: supplierId ?? null,
    modelString: modelString ?? null,
  });
}

/** Read the AI provider config (no key — only `hasKey`). Works with the vault
 * locked, so the settings form can render before unlock. */
export function getAiSettings(): Promise<AiSettings> {
  return invoke("get_ai_settings");
}

/** Save the AI provider config. `apiKey`: a non-empty string re-encrypts &
 * overwrites; "" / undefined leaves the existing key. Requires the vault
 * unlocked. */
export function saveAiSettings(
  provider: AiProvider,
  model: string | null,
  baseUrl: string | null,
  proxyUrl: string | null,
  apiKey: string | null,
  temperature: number
): Promise<void> {
  return invoke("save_ai_settings", {
    provider,
    model,
    baseUrl,
    proxyUrl,
    apiKey,
    temperature,
  });
}

/** Optional per-field overrides for `aiTestSettings`. Any field that is
 * undefined or empty-string falls back to the vault-stored value. `apiKey`
 * is the key one: pass the unsaved typed key to validate before saving; pass
 * "" / undefined to test the vault-stored key. */
export interface AiTestOverrides {
  supplierId?: number;
  provider?: string;
  model?: string;
  baseUrl?: string;
  proxyUrl?: string;
  apiKey?: string;
  temperature?: number;
  /** Set ONLY after the user explicitly confirms sending the vault-stored key
   * to a different host. The backend refuses (with a "🔒 安全确认" error) when
   * `baseUrl` differs from the stored one, the key resolves from the vault,
   * and this flag is absent — editing an existing supplier leaves the key
   * field blank, so without it one "测试" click would ship the real secret to
   * whatever host was typed. */
  allowVaultKeyToNewHost?: boolean;
}

/**
 * Probe the AI provider config with a minimal non-streaming request. Tests
 * the CURRENT FORM VALUES when overrides are provided — does NOT require
 * saving first. Empty/undefined override fields fall back to the vault-stored
 * value. Returns a success message or throws the provider's error (status
 * code + truncated body). Never emits ai_token/ai_done events.
 */
export async function aiTestSettings(overrides?: AiTestOverrides): Promise<string> {
  return await invoke("ai_test_settings", { overrides: overrides ?? null });
}

/** Subscribe to streaming tokens for a specific request. */
export function onAiToken(
  requestId: string,
  handler: (token: string) => void
): Promise<UnlistenFn> {
  return listen<AiTokenPayload>("ai_token", (event) => {
    if (event.payload.requestId === requestId) handler(event.payload.token);
  });
}

/** Subscribe to stream-completion for a specific request. */
export function onAiDone(
  requestId: string,
  handler: () => void
): Promise<UnlistenFn> {
  return listen<AiDonePayload>("ai_done", (event) => {
    if (event.payload.requestId === requestId) handler();
  });
}

/** Subscribe to outbound-redaction notices: how many secrets were masked. */
export function onAiRedacted(
  requestId: string,
  handler: (count: number) => void
): Promise<UnlistenFn> {
  return listen<{ requestId: string; count: number }>("ai_redacted", (event) => {
    if (event.payload.requestId === requestId) handler(event.payload.count);
  });
}

/** AI 出站上下文脱敏开关（默认开启，后端持久化）。 */
export function getAiContextRedaction(): Promise<boolean> {
  return invoke("get_ai_context_redaction");
}

export function setAiContextRedaction(enabled: boolean): Promise<void> {
  return invoke("set_ai_context_redaction", { enabled });
}

/** Subscribe to stream-error for a specific request. */
export function onAiError(
  requestId: string,
  handler: (error: string) => void
): Promise<UnlistenFn> {
  return listen<AiErrorPayload>("ai_error", (event) => {
    if (event.payload.requestId === requestId) handler(event.payload.error);
  });
}

// ── Multi-model management ──────────────────────────────────────────────

/** A single model belonging to a supplier (no secrets — just id + label). */
export interface SupplierModel {
  id: number;
  supplierId: number;
  modelId: string;
  label?: string;
  sortOrder: number;
}

/** Model info returned to the frontend (no api_key — only `hasKey`). */
export interface AiModel {
  id: number;
  name: string;
  provider: AiProvider;
  modelId: string;
  baseUrl?: string;
  hasKey: boolean;
  proxyUrl?: string;
  temperature: number;
  isPreset: boolean;
  isEnabled: boolean;
  sortOrder: number;
  /** Full model list for this supplier (includes the primary modelId). */
  models: SupplierModel[];
}

/** List all configured AI models (presets + user-created). */
export function listAiModels(): Promise<AiModel[]> {
  return invoke("list_ai_models");
}

/** Get the currently active model id. Returns null if using legacy config. */
export function getActiveAiModelId(): Promise<number | null> {
  return invoke("get_active_ai_model_id");
}

/** Currently active model selection: supplier id + the specific model id
 *  last chosen within it (undefined = the supplier's primary). */
export interface ActiveAiSelection {
  id: number | null;
  modelString?: string;
}

/** Get the active model id AND the specific model string last chosen, so the
 *  picker can highlight/display the exact model (not just the supplier). */
export function getActiveAiSelection(): Promise<ActiveAiSelection> {
  return invoke("get_active_ai_selection");
}

/** Save (create or update) an AI model. Pass `id` to update, omit to create.
 *  `models` syncs the full model list for this supplier (replaces all). */
export function saveAiModel(params: {
  id?: number;
  name: string;
  provider: AiProvider;
  modelId: string;
  baseUrl?: string;
  apiKey?: string;
  proxyUrl?: string;
  temperature: number;
  models?: { modelId: string; label?: string }[];
}): Promise<number> {
  return invoke("save_ai_model", {
    id: params.id ?? null,
    name: params.name,
    provider: params.provider,
    modelId: params.modelId,
    baseUrl: params.baseUrl || null,
    apiKey: params.apiKey || null,
    proxyUrl: params.proxyUrl || null,
    temperature: params.temperature,
    models: params.models ?? null,
  });
}

/** Delete a user-created AI model. Presets cannot be deleted. */
export function deleteAiModel(id: number): Promise<void> {
  return invoke("delete_ai_model", { id });
}

/** Switch the active AI model. `modelString` selects the specific model_id
 *  within the supplier (undefined = fall back to the supplier's primary). */
export function setActiveAiModel(id: number, modelString?: string): Promise<void> {
  return invoke("set_active_ai_model", { id, modelString });
}

// ── Supplier model management ─────────────────────────────────────────

/** List all models for a given supplier. */
export function listSupplierModels(supplierId: number): Promise<SupplierModel[]> {
  return invoke("list_supplier_models", { supplierId });
}

/** Add a model to a supplier. Returns the new row id. */
export function addSupplierModel(
  supplierId: number,
  modelId: string,
  label?: string,
): Promise<number> {
  return invoke("add_supplier_model", { supplierId, modelId, label });
}

/** Remove a single supplier model row by id. */
export function removeSupplierModel(id: number): Promise<void> {
  return invoke("remove_supplier_model", { id });
}

/** Toggle whether a supplier is selectable in the AI chat model picker. */
export function toggleAiModelEnabled(id: number, enabled: boolean): Promise<void> {
  return invoke("toggle_ai_model_enabled", { id, enabled });
}

/**
 * Fetch available models from a provider's /models endpoint (OpenAI format).
 * Returns sorted model IDs. Only works for OpenAI-compatible / Ollama
 * providers — Anthropic and Claude official APIs have no such endpoint.
 */
export function fetchProviderModels(
  provider: AiProvider,
  baseUrl: string,
  apiKey: string,
): Promise<string[]> {
  return invoke("fetch_provider_models", { provider, baseUrl, apiKey });
}

/**
 * Fetch available models for a specific supplier by id. Decrypts the stored
 * key server-side — use this after save so plaintext keys never reach the
 * frontend. Pass overrideKey only during create/edit-before-save.
 */
export function fetchModelsForSupplier(
  supplierId: number,
  overrideKey?: string,
): Promise<string[]> {
  return invoke("fetch_models_for_supplier", { supplierId, overrideKey: overrideKey ?? null });
}

// ============ ZMODEM API ============

export async function sshSendZmodem(sessionId: string, data: Uint8Array): Promise<void> {
  await invoke("ssh_send_zmodem", { sessionId, data: Array.from(data) });
}

export async function sshSendZmodemAbort(sessionId: string): Promise<void> {
  await invoke("ssh_send_zmodem_abort", { sessionId });
}

/** Signal Rust that the ZMODEM session is definitively over (authoritative). */
export async function sshZmodemFinish(sessionId: string): Promise<void> {
  await invoke("ssh_zmodem_finish", { sessionId });
}

export interface ZmodemReadOpenResult {
  id: string;
  size: number;
  mtime: number;
}

export interface ZmodemWriteOpenResult {
  id: string;
  existingSize: number;
}

export async function rzOpenRead(path: string): Promise<ZmodemReadOpenResult> {
  return await invoke("rz_open_read", { path });
}

export async function rzReadChunk(
  id: string,
  offset: number,
  len: number
): Promise<Uint8Array> {
  const bytes: number[] = await invoke("rz_read_chunk", { id, offset, len });
  return new Uint8Array(bytes);
}

export async function rzClose(id: string): Promise<void> {
  await invoke("rz_close", { id });
}

export async function szOpenWrite(path: string): Promise<ZmodemWriteOpenResult> {
  return await invoke("sz_open_write", { path });
}

export async function szWriteChunk(
  id: string,
  offset: number,
  bytes: Uint8Array
): Promise<void> {
  await invoke("sz_write_chunk", { id, offset, bytes: Array.from(bytes) });
}

export async function szClose(id: string): Promise<void> {
  await invoke("sz_close", { id });
}

// ============ File Utilities ============

/**
 * Read a local image file and return a base64 data URL suitable for CSS
 * background-image.  Max file size: 8 MiB.
 */
export async function readFileBase64(path: string): Promise<string> {
  return await invoke("read_file_base64", { path });
}

/**
 * Read a local text file (PEM private key, etc.) for the key picker.
 * The backend rejects anything over 1 MiB, non-UTF-8, or not starting with
 * a PEM `-----BEGIN` marker.
 */
/** Write terminal export/recording text to a user-chosen local path. */
export function writeExportFile(path: string, content: string): Promise<void> {
  return invoke("write_export_file", { path, content });
}

export async function readTextFile(path: string): Promise<string> {
  return await invoke("read_text_file", { path });
}

/** Read a user-selected local import / Xresources text file. */
export async function readImportTextFile(path: string): Promise<string> {
  return await invoke("read_import_text_file", { path });
}

/** 导入本地图片为壁纸：复制进应用自管目录（`<LOCALAPPDATA>/…/wallpapers/`），
 *  返回绝对路径。前端用 `convertFileSrc` 转 asset URL —— 落在 tauri.conf.json
 *  的 assetProtocol scope 内，重启后依然放行。扩展名白名单 + 16MB 上限。 */
export async function importWallpaper(path: string): Promise<string> {
  return await invoke("import_wallpaper", { path });
}

/** 旧版壁纸（base64 data URL）迁入自管目录，返回绝对路径。 */
export async function importWallpaperData(dataUrl: string): Promise<string> {
  return await invoke("import_wallpaper_data", { dataUrl });
}

/** 当前壁纸的绝对路径（自管目录里的固定文件名；无壁纸时 null）。
 *  供前端在 localStorage 里的壁纸 URL 失效时自愈。 */
export async function currentWallpaper(): Promise<string | null> {
  return await invoke("current_wallpaper");
}

// ============ Feedback / Diagnostics ============

/** Log info returned by `get_feedback_log` for the feedback dialog. */
export interface FeedbackLogInfo {
  /** Absolute path to the logs dir, for the "open folder" button. */
  logDir: string;
  /** Today's (+ yesterday's) log content, already scrubbed of hosts/IPs. */
  content: string;
  /** True if the content was tail-truncated (log was larger than 200 KiB). */
  truncated: boolean;
}

/**
 * Read the current + previous day's log for the feedback dialog. The backend
 * scrubs IPs / `user@host` targets a second time, so the content is safe to
 * ship in a feedback email without leaking server addresses.
 */
export async function getFeedbackLog(): Promise<FeedbackLogInfo> {
  return await invoke("get_feedback_log");
}

/**
 * Reveal a path in the OS file explorer. Backend whitelists the MyShell log
 * dir only — arbitrary paths are rejected. Used by the feedback dialog's
 * "open feedback / log folder" button.
 */
export async function revealPath(path: string): Promise<void> {
  await invoke("reveal_path", { path });
}

/**
 * Save a feedback zip (built in the frontend with fflate) into the MyShell
 * feedback dir. Returns the full saved path so the UI can offer "open folder".
 * The filename is sanitized server-side; only alphanumerics / - _ . survive.
 */
export async function saveFeedbackZip(
  filename: string,
  data: Uint8Array,
): Promise<string> {
  // Tauri serializes Vec<u8> from a JS array of numbers, not a Uint8Array
  // directly — convert to a plain array.
  return await invoke("save_feedback_zip", {
    filename,
    data: Array.from(data),
  });
}

/**
 * Remove all feedback zip files from the feedback directory. Called when the
 * feedback dialog closes to prevent disk accumulation of old packages.
 */
export async function clearFeedbackDir(): Promise<void> {
  await invoke("clear_feedback_dir");
}

// ============ ZMODEM Event Subscriptions ============

export interface ZmodemStartPayload {
  sessionId: string;
  direction: "upload" | "download" | "auto";
}

/**
 * Fires when the Rust backend detects a ZMODEM auto-start sequence
 * (`**\x18A/B/C`) anywhere in the terminal stream. Subscribe *before*
 * connecting — the start signal can arrive inside the first data burst.
 */
export function onZmodemStart(
  sessionId: string,
  handler: (direction: string) => void
): Promise<UnlistenFn> {
  return listen<ZmodemStartPayload>("zmodem_start", (event) => {
    if (event.payload.sessionId === sessionId) handler(event.payload.direction);
  });
}

/**
 * Raw ZMODEM protocol bytes — pass straight to zmodem.js's Session.parse()
 * on the first chunk and Session.consume() afterwards. Already filtered
 * (no terminal output mixed in).
 */
export function onZmodemRaw(
  sessionId: string,
  handler: (data: Uint8Array) => void
): Promise<UnlistenFn> {
  return listen<SshOutputPayload>("zmodem_raw", (event) => {
    if (event.payload.sessionId === sessionId) {
      handler(decodeBase64Bytes(event.payload.dataB64));
    }
  });
}

/**
 * Fires when the Rust backend detects end-of-ZMODEM (ZFIN or 5× CAN).
 * After this, subsequent bytes belong to the terminal again.
 */
export function onZmodemEnd(
  sessionId: string,
  handler: () => void
): Promise<UnlistenFn> {
  return listen<string>("zmodem_end", (event) => {
    if (event.payload === sessionId) handler();
  });
}

/**
 * Fires when the native Rust ZMODEM path hits a fatal error (remote abort
 * burst, ZABORT frame, idle timeout). Always followed by zmodem_end. Note:
 * the error can precede any zmodem_offer — sz dies before offering the
 * first file when it can't read it (permission denied / target is a
 * directory) — so handlers must not assume the progress overlay is active.
 */
export function onZmodemError(
  sessionId: string,
  handler: (message: string) => void
): Promise<UnlistenFn> {
  return listen<{ sessionId: string; message: string }>(
    "zmodem_error",
    (event) => {
      if (event.payload.sessionId === sessionId)
        handler(event.payload.message);
    }
  );
}

// ── Native ZMODEM download (Rust-side receiver) ──────────────────────────
// For downloads (remote `sz`), the Rust backend parses the protocol and writes
// files directly — no JS data path. The frontend only handles the save-dir
// prompt and progress display via these events.

export interface ZmodemOfferPayload {
  sessionId: string;
  fileName: string;
  fileSize: number;
}

export interface ZmodemProgressPayload {
  sessionId: string;
  bytesTransferred: number;
  bytesTotal: number;
}

export interface ZmodemFileCompletePayload {
  sessionId: string;
  fileName: string;
  bytesWritten: number;
}

export interface ZmodemFileSkippedPayload {
  sessionId: string;
  fileName: string;
}

/** A file is being offered by the remote `sz` — prompt the user for a dir. */
export function onZmodemOffer(
  sessionId: string,
  handler: (p: ZmodemOfferPayload) => void
): Promise<UnlistenFn> {
  return listen<ZmodemOfferPayload>("zmodem_offer", (event) => {
    if (event.payload.sessionId === sessionId) handler(event.payload);
  });
}

/** Live byte progress for the current native download. */
export function onZmodemProgress(
  sessionId: string,
  handler: (p: ZmodemProgressPayload) => void
): Promise<UnlistenFn> {
  return listen<ZmodemProgressPayload>("zmodem_progress", (event) => {
    if (event.payload.sessionId === sessionId) handler(event.payload);
  });
}

/** A single file finished downloading. */
export function onZmodemFileComplete(
  sessionId: string,
  handler: (p: ZmodemFileCompletePayload) => void
): Promise<UnlistenFn> {
  return listen<ZmodemFileCompletePayload>("zmodem_file_complete", (event) => {
    if (event.payload.sessionId === sessionId) handler(event.payload);
  });
}

/** The receiver declined a file we offered (ZSKIP) — it never landed.
 *  Not fatal: the transfer continues with the remaining files. */
export function onZmodemFileSkipped(
  sessionId: string,
  handler: (p: ZmodemFileSkippedPayload) => void
): Promise<UnlistenFn> {
  return listen<ZmodemFileSkippedPayload>("zmodem_file_skipped", (event) => {
    if (event.payload.sessionId === sessionId) handler(event.payload);
  });
}

/**
 * Respond to a `zmodem_offer`: pass the full save path to accept, or `null`
 * to skip this file. The Rust receiver then sends ZRPOS (or ZSKIP) and starts
 * streaming the file straight to disk.
 */
export async function zmodemAcceptOffer(
  sessionId: string,
  path: string | null
): Promise<void> {
  await invoke("zmodem_accept_offer", { sessionId, path });
}

/**
 * Native ZMODEM upload: start uploading one or more local files to the remote
 * server (remote `rz`). The Rust backend opens the files and streams data
 * directly over the SSH channel — zero IPC, symmetric to the download path.
 */
export async function zmodemStartUpload(
  sessionId: string,
  paths: string[]
): Promise<void> {
  await invoke("zmodem_start_upload", { sessionId, paths });
}

// ============ Update check ============

/**
 * Result of a single update check against Gitee's latest release.
 * Mirrors the Rust `UpdateInfo` struct (snake_case kept intentionally — these
 * field names carry no meaning conflict and match the wire payload exactly).
 *
 * On any failure (network/parse/no release) `error` is set and the rest are
 * empty/false — the check never throws. Treat a non-empty `error` or
 * `has_update === false` as "no actionable update info".
 */
export interface UpdateInfo {
  current_version: string;
  latest_version: string;
  has_update: boolean;
  /** html_url of the release; fallback destination for the download button. */
  release_url: string;
  /** First asset's browser_download_url, falling back to release_url. */
  download_url: string;
  /** Truncated release notes body (Markdown). */
  notes: string;
  /** created_at of the release, raw API string. */
  published_at: string;
  /** Unix seconds when the check ran. */
  checked_at: number;
  /** Present (non-empty) when the check failed. */
  error: string | null;
  /** "auto" = built-in download+install (Windows); "browser" = open release page in default browser (Linux/macOS). */
  update_strategy: string;
}

/** Ask the Rust backend to fetch the latest Gitee release and compare. */
export async function checkForUpdates(): Promise<UpdateInfo> {
  return await invoke("check_for_updates");
}

/** Open an external http(s) URL in the system default browser. */
export async function openExternalUrl(url: string): Promise<void> {
  await invoke("open_external_url", { url });
}

/** Payload of the `update_download_progress` event from `downloadUpdate`. */
export interface DownloadProgress {
  downloaded: number;
  total: number;
}

export async function downloadUpdate(url: string): Promise<string> {
  return await invoke("download_update", { url });
}

export function onUpdateDownloadProgress(
  handler: (p: DownloadProgress) => void
): Promise<UnlistenFn> {
  return listen<DownloadProgress>("update_download_progress", (event) => {
    handler(event.payload);
  });
}

export async function installUpdate(path: string): Promise<void> {
  await invoke("install_update", { path });
}

// ============ Command audit ============

export type AuditSource = "manual" | "mcp" | "cli";
export interface AuditSettings { enabled: boolean; retentionDays: number }
export interface AuditEntry {
  id: number;
  createdAt: number;
  connectionId: string;
  connectionName: string;
  source: AuditSource;
  command: string;
  exitCode: number | null;
  result: string;
}
export interface AuditFilter {
  connectionId?: string;
  source?: string;
  from?: number;
  to?: number;
  limit: number;
  offset: number;
}
export interface AuditPage { items: AuditEntry[]; total: number }
export interface AuditStats {
  total: number;
  successful: number;
  failed: number;
  unknown: number;
  bySource: Array<{ source: AuditSource; count: number }>;
  earliest: number | null;
  latest: number | null;
}
export const getAuditSettings = () => invoke<AuditSettings>("audit_get_settings");
export const saveAuditSettings = (settings: AuditSettings) => invoke<AuditSettings>("audit_save_settings", { settings });
export const listAuditEntries = (filter: AuditFilter) => invoke<AuditPage>("audit_list_entries", { filter });
export const getAuditStats = () => invoke<AuditStats>("audit_get_stats");
export const cleanupAuditEntries = () => invoke<number>("audit_cleanup_expired");
export const exportAuditEntries = (filter: AuditFilter, path: string, plaintext: boolean) =>
  invoke<number>("audit_export_entries", { filter, path, plaintext });
export const auditRecordCommand = (entry: {
  createdAt: number;
  connectionId: string;
  connectionName: string;
  source: AuditSource;
  command: string;
  exitCode: number | null;
  result: string;
}) => invoke<number>("audit_record_command", { entry });

export interface PlannedKnownHost {
  entry: {
    host: string;
    port: number;
    keyType: string;
    publicKey: string;
    fingerprint: string;
    lineNumber: number;
  };
  status: "imported" | "duplicate" | "conflict";
}
export interface KnownHostsPreview {
  items: PlannedKnownHost[];
  errors: Array<{ lineNumber: number; reason: string }>;
}
export interface KnownHostImportResult { imported: number; duplicates: number; conflicts: number }
export interface KnownHostExportRecord {
  host: string;
  port: number;
  keyType: string;
  publicKey: string;
  fingerprint: string;
  firstSeen: string;
}
export const planKnownHostsImport = (path: string) => invoke<KnownHostsPreview>("plan_known_hosts_import", { path });
export const applyKnownHostsImport = (lineNumbers: number[]) => invoke<KnownHostImportResult>("apply_known_hosts_import", { lineNumbers });
export const listKnownHostsForExport = () => invoke<KnownHostExportRecord[]>("list_known_hosts_for_export");
export const exportKnownHosts = (records: KnownHostExportRecord[], path: string) => invoke<number>("export_known_hosts", { records, path });

// ============ Renderer / GPU acceleration ============
//
// WebView2 (the system webview on Windows) renders via the GPU. On some
// GPU/driver combinations the WebGL/canvas compositing misbehaves — which is
// the root cause behind the "terminal cursor invisible / selection highlight
// invisible" reports. This toggle persists a flag to a Rust-managed file so
// the Rust side can read it on the NEXT launch (before WebView2 is created)
// and seed WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--disable-gpu. The flag
// therefore only takes effect after an app restart, which the UI surfaces.

/** Read the persisted GPU-off flag. True = --disable-gpu applies on launch. */
export async function getGpuAccelerationDisabled(): Promise<boolean> {
  return invoke<boolean>("get_gpu_acceleration_disabled");
}

/**
 * Persist the GPU-off flag. Takes effect on the NEXT app launch (the env var
 * must be set before WebView2 initializes). Returns nothing on success.
 */
export async function setGpuAccelerationDisabled(disabled: boolean): Promise<void> {
  await invoke("set_gpu_acceleration_disabled", { disabled });
}

// ============ Attachment directory + screenshot ============
//
// The attachment directory is where terminal screenshots (and future MCP
// attachments) are auto-saved. Configured by the user in Settings → MCP 支持.
// `null` means "not configured yet" — the GUI prompts the user to set one on
// first screenshot attempt.

/** Read the configured attachment directory. `null` if not yet set. */
export async function getAttachmentDir(): Promise<string | null> {
  return invoke<string | null>("get_attachment_dir");
}

/**
 * Persist the attachment directory. Validates the path (creates it if needed)
 * and returns the canonical absolute path that was actually stored.
 */
export async function setAttachmentDir(dir: string): Promise<string> {
  return invoke<string>("set_attachment_dir", { dir });
}

/**
 * Save a PNG screenshot to the attachment directory.
 *
 * @param dataUrl  `data:image/png;base64,...` URL from canvas.toDataURL("image/png")
 * @param connectionName  Used to build a human-friendly filename
 * @param label  Optional tag that leads the filename. The MCP `screenshot_terminal`
 *   tool uses it so a jump-host capture can name the TARGET machine while the
 *   connection identity is still kept in the filename.
 * @returns Absolute path of the saved file
 */
export async function saveScreenshot(
  dataUrl: string,
  connectionName: string,
  label?: string
): Promise<string> {
  return invoke<string>("save_screenshot", { dataUrl, connectionName, label: label ?? null });
}

/**
 * Open a file/folder in the OS file manager. On Windows, selects the file in
 * Explorer (like "Show in Folder"). On macOS, reveals in Finder. On Linux,
 * opens the containing directory.
 */
export async function showInFolder(path: string): Promise<void> {
  await invoke("show_in_folder", { path });
}

/**
 * Reveal the mouse pointer with an imperceptible 1px nudge. Call right
 * before opening a native file/folder picker that follows keyboard input
 * (e.g. typing `sz <file>`): WebView2 Runtime 152+ honors Windows' "hide
 * pointer while typing" and keeps the pointer invisible over the dialog
 * (MicrosoftEdge/WebView2Feedback#5687). Fire-and-forget safe.
 */
export async function nudgeMouseCursor(): Promise<void> {
  await invoke("nudge_mouse_cursor");
}

// ============ MCP command confirmation rules ============
//
// Configurable whitelist + blacklist (regex) controlling which ssh_exec
// commands skip the human-confirmation dialog. Editable from Settings → MCP.

export interface CommandRules {
  /** Regex patterns (case-insensitive). A match → confirm, unless whitelist exempts. */
  blacklist: string[];
  /** Regex patterns (case-insensitive). A match → exempt from confirmation. */
  whitelist: string[];
  /** If true, commands matching NEITHER list also confirm. Default false. */
  confirm_unknown: boolean;
  /** If true, ssh_exec runs in a visible GUI terminal tab. Default true. */
  show_in_gui: boolean;
}

/** Read the configured command rules. Returns defaults if not yet configured. */
export async function getCommandRules(): Promise<CommandRules> {
  return invoke<CommandRules>("get_command_rules");
}

/** Persist command rules to the JSON config file. */
export async function setCommandRules(rules: CommandRules): Promise<void> {
  await invoke("set_command_rules", { rules });
}

/**
 * Ask the backend whether an MCP command needs human confirmation. The
 * backend owns the policy (same rules file + same decision function the
 * headless MCP server uses) — the GUI must not re-implement it.
 */
export async function checkCommandConfirmation(command: string): Promise<boolean> {
  return invoke<boolean>("check_command_confirmation", { command });
}

/**
 * Ask the backend WHY a command was flagged: one human-readable entry per
 * matched danger rule (empty array = not flagged). Display-only — the
 * confirm/deny verdict still comes from checkCommandConfirmation above.
 */
export async function checkCommandDangerReasons(command: string): Promise<string[]> {
  return invoke<string[]>("check_command_danger_reasons", { command });
}

// ============ App settings (backend-enforced preferences) ============

export interface AppSettings {
  /** When true the backend drops add_command_history calls entirely. */
  disable_command_history: boolean;
}

export async function getAppSettings(): Promise<AppSettings> {
  return invoke<AppSettings>("get_app_settings");
}

export async function setAppSettings(settings: AppSettings): Promise<void> {
  await invoke("set_app_settings", { settings });
}

/**
 * Deliver the result of an MCP `exec_in_tab` request back to the waiting IPC
 * listener. Called by the frontend after it captures the command output from
 * the terminal tab.
 *
 * @param requestId  The UUID generated by the IPC listener for this exec.
 * @param result     `{ ok: boolean, stdout?: string, exit_code?: number, error?: string,
 *                     session_allowed?: boolean }` — `session_allowed: true` tells the
 *                    MCP server the user granted "allow all this session" at the
 *                    confirmation dialog; it then skips confirmations for the rest
 *                    of its process lifetime (one AI session).
 */
export async function mcpExecResult(requestId: string, result: Record<string, unknown>): Promise<void> {
  await invoke("mcp_exec_result", { requestId, result });
}

/**
 * Bring the main window to the foreground. Reserved for HUMAN CONFIRMATION
 * dialogs: ordinary MCP execution must never steal focus, and a confirmation
 * the user cannot see blocks the AI until its denial timeout.
 */
export async function focusMainWindow(): Promise<void> {
  await invoke("focus_main_window");
}

/** Forward a GUI-owned MCP task's output/state to the Rust task store. */
export async function mcpTaskUpdate(event: Record<string, unknown>): Promise<void> {
  await invoke("mcp_task_update", { event });
}

/** Ask the GUI to cancel the execution identified by this task id. */
export async function mcpTaskCancel(taskId: string): Promise<boolean> {
  return await invoke<boolean>("mcp_task_cancel", { taskId });
}

/**
 * Deliver the user's decision for an `mcp_confirm` request (the GUI-rendered
 * confirmation for destructive FILE operations: upload overwrite, remove,
 * rename, project transfer, zmodem upload).
 *
 * @param requestId The UUID generated by the IPC listener for this prompt.
 * @param decision  `allow` | `deny` | `session` — `session` also grants the
 *                  "allow all this session" bypass that the MCP server tracks
 *                  in its own process.
 */
export async function mcpConfirmResult(requestId: string, decision: string): Promise<void> {
  await invoke("mcp_confirm_result", { requestId, decision });
}

export async function mcpCheckSessionAllowed(connectionId: string, clientInstanceId: string): Promise<boolean> {
  return await invoke<boolean>("mcp_check_session_allowed", { connectionId, clientInstanceId });
}

/** Mirror/revoke the authoritative GUI-side MCP grant for one connection. */
export async function mcpSetSessionAllowed(
  connectionId: string,
  clientInstanceId: string,
  granted: boolean,
): Promise<void> {
  await invoke("mcp_set_session_allowed", { connectionId, clientInstanceId, granted });
}

/** 最近一次 MCP 心跳的 epoch 毫秒；0 = 从未（MCP 客户端未运行或 GUI 未收到）。
 *  空闲自动锁在触发前查询：MCP 在线时跳过锁定，避免打断正在工作的工具。 */
export async function mcpPresenceLastSeen(): Promise<number> {
  return await invoke<number>("mcp_presence_state");
}

// ============ Frontend log forwarding ============
//
// The webview's console isn't persisted on the user's machine, so to diagnose
// frontend-side anomalies (render crashes, unhandled promise rejections) we
// forward them to the Rust backend, which writes them into the SAME daily log
// file as the Rust output — tagged `[frontend]`. main.tsx wires the global
// error/rejection handlers to this.

/** Severity levels accepted by the backend. Anything else is coerced to info. */
export type FrontendLogLevel = "error" | "warn" | "info" | "debug";

/**
 * Forward a single frontend log line into the shared backend log file.
 * `message` should already be a single line (multi-line stacks pre-joined);
 * the backend re-scrubs newlines defensively. Fire-and-forget — a logging
 * failure must never throw (it would itself become an uncaught error).
 */
export function writeFrontendLog(level: FrontendLogLevel, message: string): void {
  invoke("write_frontend_log", { level, message }).catch(() => {
    /* Swallow — logging must never throw. */
  });
}

// ============ MCP Server Management ============
//
// Configure and manage the myshell-mcp server for AI tools
// (Claude Desktop / Opencode / Zcode).

/** Detected AI tool with its config path and whether myshell is already configured. */
export interface AiToolInfo {
  /** "claude" | "opencode" | "zcode" */
  id: string;
  name: string;
  /** Absolute path to the config file */
  configPath: string;
  /** true if the tool is installed (config file exists) */
  installed: boolean;
  /** true if myshell MCP server is already configured */
  configured: boolean;
}

/** Get the absolute path to myshell-mcp.exe. */
export async function getMcpBinaryPath(): Promise<string> {
  return await invoke("mcp_get_binary_path");
}

/** Detect installed AI tools and whether they have myshell configured. */
export async function mcpDetectTools(): Promise<AiToolInfo[]> {
  return await invoke("mcp_detect_tools");
}

/** Write myshell MCP config to a specific tool. Returns true if written, false if already configured. */
export async function mcpWriteConfig(toolId: string): Promise<boolean> {
  return await invoke("mcp_write_config", { toolId });
}

/** Remove myshell from a tool's MCP config. */
export async function mcpRemoveConfig(toolId: string): Promise<void> {
  await invoke("mcp_remove_config", { toolId });
}
