// MyShell MCP Server — exposes SSH/SFTP operations as MCP tools for AI agents
// (Claude Desktop, Cursor, ZCode, etc.) via the Model Context Protocol.
//
// Transport: stdio (Content-Length framed JSON-RPC 2.0, same as LSP).
// Auth: NONE — the MCP server does NOT hold the vault passphrase or DEK.
// All credential access is delegated to the GUI: ssh_exec runs in a GUI
// terminal tab, SFTP tools ask the GUI to decrypt connection credentials
// via IPC. If the GUI is not running, the MCP server AUTO-LAUNCHES it.
// Every tool (except the task-status trio) is gated behind the GUI vault:
// locked vault → immediate error + the GUI window is focused so the user
// can type the master password. No silent waiting anywhere.
//
// Configuration example (Claude Desktop claude_desktop_config.json):
//   { "mcpServers": { "myshell": {
//       "command": "myshell-mcp"
//   }}}

#![recursion_limit = "512"]

use myshell_core::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

// ============ Human confirmation for dangerous operations ============
//
// MCP is driven by AI agents — they can request destructive operations
// (rm -rf,-format, overwrite files, etc.). We MUST get an explicit human
// "yes" via a native OS dialog before executing any high-risk tool. The AI
// cannot bypass this: clicking Cancel / closing the dialog returns an error.
//
// SESSION-LEVEL ALLOWANCE. The GUI confirmation dialog offers a third choice
// besides confirm/deny: "本轮会话均允许" — the user, seeing what the AI wants
// to do, decides to stop being asked for the rest of THIS session. The GUI
// reports it back as `session_allowed: true` on the exec result; we then flip
// the process-wide flag below and every subsequent confirmation point (GUI
// path, headless ssh_exec, ssh_run, and the always-confirm file tools) is
// short-circuited. The MCP server process lifetime IS one AI session, so the
// grant naturally expires with it — no persistence, no cross-session leak.
// Denials are unaffected: a deny remains a hard stop.

/// Session-wide "allow all dangerous operations" grant. Flipped once by a GUI
/// "allow this session" click; never reset (the process exits with the session).
static SESSION_ALLOWED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the user has granted session-wide confirmation bypass.
fn session_allowed() -> bool {
    SESSION_ALLOWED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Grant session-wide bypass (called when the GUI reports `session_allowed`).
fn grant_session_allowed() {
    if !session_allowed() {
        SESSION_ALLOWED.store(true, std::sync::atomic::Ordering::SeqCst);
        log("已授权：本轮会话内所有高危操作不再确认（用户在确认框中选择了「本轮会话均允许」）");
    }
}

/// Revoke session-wide bypass. The GUI is the authoritative party: when the
/// user clicks the topbar chip to revoke, the next exec request carries
/// `session_revoked: true` and we clear our flag so the following dangerous
/// operation confirms again as usual.
fn revoke_session_allowed() {
    if session_allowed() {
        SESSION_ALLOWED.store(false, std::sync::atomic::Ordering::SeqCst);
        log("已撤销会话放行：后续高危操作恢复确认弹窗");
    }
}

/// Central confirmation gate: returns true when the operation may proceed.
///
/// - Session grant active → immediately true (no dialog, no question).
/// - Otherwise pops the GUI/OS confirmation and returns the user's answer.
///
/// EVERY dangerous-operation confirmation goes through this function so the
/// session grant cannot be bypassed by omission at any call site.
fn confirm_or_session_allowed(tool: &str, detail: &str) -> bool {
    if session_allowed() {
        log(&format!("会话已授权，跳过确认: {}", tool));
        return true;
    }
    // Prefer the GUI-rendered dialog: the native MB_SYSTEMMODAL box raised
    // from THIS process is invisible to a user working inside MyShell — it
    // steals focus from behind their window, and for irreversible file
    // operations (overwrite / delete / rename) a prompt nobody saw is a
    // confirmation nobody gave. Falls back to the native box only when the
    // GUI cannot render it at all (not installed / wedged), which is the one
    // case where an invisible modal is still the best available option.
    match confirm_via_gui(tool, detail) {
        Some(allowed) => allowed,
        None => {
            log(&format!("[confirm] GUI 不可用，回退原生弹窗: {}", tool));
            confirm_dangerous_operation(tool, detail)
        }
    }
}

/// Ask the user to confirm `tool`/`detail` inside the GUI. Returns `None` when
/// the GUI cannot render the prompt (no IPC endpoint, no reply) — the caller
/// then decides on the headless fallback. A user who does not answer inside
/// the GUI's own 180s budget counts as **deny**: for irreversible operations,
/// "the user did not say yes" must read as "no".
fn confirm_via_gui(tool: &str, detail: &str) -> Option<bool> {
    use std::io::{BufRead, BufReader, Write};
    let ep = ensure_gui_running().ok()?;
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", ep.port)).ok()?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(200)))
        .ok()?;
    stream
        .set_write_timeout(Some(std::time::Duration::from_secs(5)))
        .ok()?;
    // The connection name is part of `detail` already; the GUI uses this
    // field for the dialog title, so pass the tool label when we have no
    // separate connection name (these call sites only carry a detail string).
    let cmd = ipc_cmd(
        &ep,
        serde_json::json!({
            "action": "mcp_confirm",
            "operation": tool,
            "connection_name": "MyShell",
            "detail": detail,
        }),
    );
    writeln!(stream, "{}", cmd).ok()?;
    stream.flush().ok()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    if v["ok"].as_bool() != Some(true) {
        return None;
    }
    Some(apply_confirm_decision(v["decision"].as_str()))
}

/// Map a GUI confirmation decision onto "may this operation proceed?", with
/// the session-grant side effect.
///
/// Split out of `confirm_via_gui` so the mapping is testable without a live
/// IPC socket. The bug this exists to prevent: `"session"` used to be folded
/// into the same arm as `"allow"`, so the user's 「本轮会话均允许」 click
/// released exactly ONE operation and then every subsequent dangerous command
/// popped the dialog again. Only `exec_in_gui_tab` ever called
/// `grant_session_allowed()` (from the exec result's `session_allowed`
/// field), and the `pipe` channel plus every file tool bypass that path
/// entirely — so for those callers the grant was never learned.
///
/// A missing / unrecognized decision reads as DENY: for irreversible
/// operations "the user did not say yes" must mean "no", and the GUI's own
/// 180s timeout arrives here as an unrecognized value.
fn apply_confirm_decision(decision: Option<&str>) -> bool {
    match decision {
        Some("session") => {
            grant_session_allowed();
            true
        }
        Some("allow") => true,
        _ => false,
    }
}

/// Pop a Windows MessageBox asking the user to confirm a dangerous operation.
/// Returns true only when the user explicitly clicks Yes.
#[cfg(windows)]
fn confirm_dangerous_operation(tool: &str, detail: &str) -> bool {
    use std::ffi::OsStr;
    use std::iter::once;
    use std::os::windows::ffi::OsStrExt;

    let title: Vec<u16> = OsStr::new("MyShell MCP — 高危操作确认")
        .encode_wide()
        .chain(once(0))
        .collect();
    let message = format!(
        "AI 尝试执行高危操作：{}\n\n详情：{}\n\n点击「确认」允许执行，点击「取消」拒绝。",
        tool, detail
    );
    let message_w: Vec<u16> = OsStr::new(&message).encode_wide().chain(once(0)).collect();

    unsafe {
        winapi::um::winuser::MessageBoxW(
            std::ptr::null_mut(),
            message_w.as_ptr(),
            title.as_ptr(),
            winapi::um::winuser::MB_YESNO
                | winapi::um::winuser::MB_ICONWARNING
                | winapi::um::winuser::MB_SYSTEMMODAL
                | winapi::um::winuser::MB_SETFOREGROUND,
        ) == winapi::um::winuser::IDYES
    }
}

#[cfg(not(windows))]
fn confirm_dangerous_operation(_tool: &str, _detail: &str) -> bool {
    // Non-Windows: log and deny (MCP server is Windows-only for now)
    log_err("高危操作确认需要 Windows 环境，已拒绝");
    false
}

/// Tool-result text returned when the user DENIES a dangerous operation
/// (GUI React dialog or headless MessageBoxW). A denial is a HARD STOP by
/// project policy: this text is a direct instruction to the AI agent —
/// halt the whole task (no retry, no workaround), summarize what was in
/// flight, and hand the continue/abort decision back to the human.
fn denied_by_user_text(tool: &str, detail: &str) -> String {
    format!(
        "⛔ 用户已拒绝高危操作：{}（{}）。\n\n\
         【硬性停止】请立即停止当前任务的所有后续操作：不要重试该命令，\
         不要改用其他工具、路径或连接绕过，也不要继续任务中的下一步。\n\
         请立即做两件事：\n\
         1. 向用户输出当前任务说明：你正在执行什么任务、已完成哪些步骤、\
         被拒绝的是哪一步、剩余计划是什么；\n\
         2. 停止并等待用户明确答复。只有用户明确表示继续后才可以恢复操作，\
         用户答复前不要发起任何 MCP 调用。",
        tool, detail
    )
}

/// Danger notes for `command` (from the built-in knowledge base in
/// command_rules), formatted as a "检测到的危险点" block appended to the
/// confirmation detail. Makes the MessageBoxW specific — the user sees WHICH
/// rule matched and WHAT it destroys, not a bare "高危". Empty string when
/// nothing matched (confirmation is still driven by command_needs_confirmation).
fn danger_reasons_text(command: &str) -> String {
    let rules = load_command_rules();
    let reasons = command_rules::command_danger_reasons(command, &rules);
    if reasons.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = reasons
        .iter()
        .enumerate()
        .map(|(i, r)| format!("  {}. {}", i + 1, r))
        .collect();
    format!("\n\n⚠ 检测到的危险点:\n{}", lines.join("\n"))
}

// ============ MCP Protocol (JSON-RPC 2.0 over stdio, Content-Length framed) ============

/// Read one JSON-RPC message from stdin.
///
/// The MCP stdio spec (2025-06-18) mandates **newline-delimited JSON** — one
/// JSON-RPC message per line. However, older clients (notably Claude Desktop
/// and some early SDKs) send **LSP-style `Content-Length: <n>\r\n\r\n<bytes>`
/// framing**. To stay compatible with both, we peek at the first non-empty
/// line: if it looks like a Content-Length header, switch into framed mode
/// for this message; otherwise parse the whole line as NDJSON.
fn read_message_raw(stdin: &mut impl BufRead) -> Option<Value> {
    loop {
        let mut line = String::new();
        let n = match stdin.read_line(&mut line) {
            Ok(n) => n,
            Err(e) => {
                log_err(&format!("read_line error: {}", e));
                return None;
            }
        };
        if n == 0 {
            log("read_line returned 0 (EOF on stdin)");
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        // Skip keep-alive / blank lines (NDJSON separators, or the blank line
        // after a Content-Length header that never came).
        if trimmed.is_empty() {
            continue;
        }
        // LSP-style framing: `Content-Length: <n>` (case-insensitive).
        if let Some(len_str) = trimmed.to_lowercase().strip_prefix("content-length:") {
            let len: usize = len_str.trim().parse().unwrap_or(0);
            if len == 0 {
                continue;
            }
            // Consume the `\r\n\r\n` separator (we already ate one `\r\n`;
            // there may be a single empty line next).
            let mut sep = String::new();
            let _ = stdin.read_line(&mut sep);
            let mut body = vec![0u8; len];
            if stdin.read_exact(&mut body).is_err() {
                log_err("read_exact failed for body");
                return None;
            }
            return match serde_json::from_slice(&body) {
                Ok(v) => Some(v),
                Err(e) => {
                    log_err(&format!("JSON parse failed (framed): {}", e));
                    None
                }
            };
        }
        // NDJSON: one JSON object per line.
        return match serde_json::from_str(trimmed) {
            Ok(v) => Some(v),
            Err(e) => {
                log_err(&format!(
                    "JSON parse failed (ndjson): {} — line: {}",
                    e,
                    trimmed.chars().take(120).collect::<String>()
                ));
                // Keep reading the next line instead of dying — one bad line
                // shouldn't take down the whole session.
                continue;
            }
        };
    }
}

/// Write one message. Always flushes synchronously — MCP clients (notably
/// ZCode Desktop) wait on the response to `initialize` with a 30s timeout,
/// and any buffering here translates directly into client-side timeouts.
///
/// We emit **newline-delimited JSON** (the MCP 2025-06-18 spec format). Older
/// clients that framed with `Content-Length` headers will still accept NDJSON
/// on read because they also handle line-based input, and every modern MCP
/// client (opencode, ZCode, Cursor, Claude Code ≥ 1.0) now uses NDJSON.
fn write_message_raw(stdout: &mut impl Write, msg: &Value) {
    let body = serde_json::to_string(msg).unwrap_or_else(|_| "{}".to_string());
    // NDJSON: one JSON object followed by a single `\n`. No `\r` (spec says
    // messages must not contain embedded newlines, and the line terminator
    // is just `\n`).
    if write!(stdout, "{}\n", body).is_err() {
        log_err("write body failed");
        std::process::exit(0);
    }
    if stdout.flush().is_err() {
        log_err("flush failed");
        std::process::exit(0);
    }
}

fn jsonrpc_response(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn jsonrpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

// ============ Tool definitions ============
//
// Each `description` is the primary signal an AI agent uses to decide *when*
// to invoke a tool. Write them as if explaining to a junior engineer:
//   - WHEN to use this tool (and, crucially, when NOT to)
//   - WHAT the input means (connection name format, path conventions)
//   - WHAT the output looks like
//   - SIDE EFFECTS / dangers (anything the agent should flag to the user)

/// Shared description for the `connection` parameter across all tools.
/// Explains the three accepted forms (name / group-path / host-IP) and the
/// automatic conn_type disambiguation so the agent doesn't have to guess.
const CONNECTION_PARAM_DESC: &str = "How to identify the target connection. Accepts three forms:\n\
1. The connection `name` exactly as shown in list_connections (e.g. 'prod-db').\n\
2. The group-prefixed path (e.g. '/production/prod-db') — use this when the same name exists in multiple groups.\n\
3. The bare host or IP (e.g. '135.32.64.30' or 'nas.example.com') — useful when the user said 'ssh to <ip>'. MyShell will look it up automatically.\n\
\n\
DISAMBIGUATION: if multiple saved connections match the same name/host, this tool automatically filters by its expected type (ssh_exec→ssh, sftp_*→sftp). If STILL ambiguous (e.g. two ssh connections with the same host in different groups), the tool returns an error listing the candidates — surface them to the user and let them pick by re-calling with the full group-path form.";

/// Global instructions sent to the AI client in the `initialize` response
/// (MCP 2025-06-18). The client prepends this to the system prompt / tool
/// preamble so the agent understands *when* these tools are relevant at all.
///
/// Keep it short and directive — agents ignore long essays. Lead with the
/// trigger conditions (what user intent maps to myshell), then the workflow,
/// then the safety model.
const SERVER_INSTRUCTIONS: &str = "\
MyShell MCP — SSH/SFTP gateway to this user's pre-saved server connections.\n\
\n\
USE THESE TOOLS WHEN: the user references a remote server by name/nickname/alias/IP ('on prod-db', 'check web1', 'ssh to 135.32.64.30', 'restart nginx on the api box'), or asks to run a command / read a file / upload a file / list files on a remote host they've previously saved in MyShell. \
The connection details (host, port, credentials) are stored encrypted in MyShell — you never need and never will receive passwords. Pass the connection NAME or group-path. IP-based lookup requires the GUI to be running and the vault unlocked (IPs are encrypted).\n\
\n\
DO NOT USE THESE TOOLS WHEN: the user wants to run a command locally on their own machine (use your built-in shell tool instead), or references a server they haven't saved in MyShell (suggest they add it in the MyShell GUI first).\n\
\n\
WORKFLOW:\n\
1. If the user gave an unambiguous name or IP you trust, skip to step 2. If unsure, call `list_connections` first to see what's saved (there may be group prefixes like '/production/prod-db').\n\
2. Pass the name / group-path / host to `ssh_exec` / `sftp_list` / etc. The tool auto-disambiguates by type: ssh_exec prefers ssh connections, sftp_* prefers sftp.\n\
3. For `ssh_exec`: with the DEFAULT `exec_channel: \"gui\"`, the command runs in a visible MyShell terminal tab that REUSES one persistent shell — per MCP CLIENT PROCESS. cwd, env vars, and an unclosed quote DO carry over between calls from the SAME client; two different MCP clients never share a shell. So: use absolute paths, chain with `&&` when order matters, and never assume state was reset. If a previous call left the shell in a continuation (`>`) state, the tool now reports it instead of silently failing. For a truly isolated run, pass `exec_channel: \"pipe\"` (direct SSH exec channel, no shell state).\n\
\n\
ARGUMENT ENCODING — NORMATIVE (follow this by default, not only when something breaks):\n\
Pass shell commands as `command_b64` (standard base64 of the UTF-8 command) rather than `command`, whenever the command contains ANY of: double quote, single quote, backslash, `$`, backtick, `{`, `}`, `|`, `;`, newline. Rationale: a shell command embedded in a JSON string has two escaping layers that do not compose — the JSON string layer and the shell layer — and a single mis-escaped character silently truncates the argument. Base64 has no character that requires escaping in either layer, so this class of failure disappears at the source. `command` (plain) remains supported for trivial commands (e.g. `uptime`, `ls /var/log`) — it is not deprecated.\n\
To read a file, use `ssh_read_text` — never build `cat`/`echo`/heredoc pipelines for that.\n\
To WRITE a file's content (credentials, API keys, config values, scripts), use `ssh_write_text` with `content_b64` — the bytes go straight to the file over the SFTP channel and the remote shell never parses them, so no line editor can mangle them. NEVER write credentials via `ssh_exec` + heredoc/echo, even base64-encoded: the gui channel replays the bytes through an interactive shell's line editor, which is where character corruption was actually observed.\n\
EXECUTION CHANNEL (`ssh_exec` `exec_channel`): `gui` (default and STRONGLY preferred) runs the command in the visible MyShell terminal so the user can watch every command and its output — that transparency is a product requirement, not a nicety. Long commands, pipes (`|`), `;` chains, `2>&1` redirects and heredocs are all handled correctly on the gui channel (sentinel-based capture with line-wrap tolerance). Pass `exec_channel: \"pipe\"` ONLY when: (a) the command writes credentials/tokens to a file AND `ssh_write_text` cannot be used, or (b) a previous `gui` result on the same connection was character-corrupted. Do NOT switch to `pipe` merely because a command looks complex. `pipe` is a direct SSH exec channel (`ssh host 'cmd'`): no PTY, no shell state, nothing shown to the user. Command rules and the confirmation dialog are identical on both.\n\
NOTE ON FAILURES: malformed-JSON errors (\"Unterminated string\", \"Invalid escape character\") are raised by the MCP CLIENT before the request reaches this server, so no server-side error can explain them. Because of that, this server cannot diagnose them — the fix belongs in the caller (switch to `command_b64`, or transport the arguments as a real JSON object instead of a stringified one).\n\
\n\
TIMEOUTS — three different deadlines exist, do not confuse them:\n\
- Per-call transport timeout (client-side, often 30-60s): a \"Request timeout ... stage: receive\" means the CLIENT gave up — the remote command may still be running. Use `ssh_run` for anything that could exceed ~30s.\n\
- SSH handshake/dial timeout (~10s): connecting to the host failed. Retry once; if it repeats, call `test_connection` (TCP + handshake + auth only, runs no command).\n\
- Command timeout (`ssh_exec` `timeout`, default 60s): the result carries `timed_out: true`, `possible_remote_still_running: true` and a durable `task_id`. The remote process was NOT killed — query `ssh_status(task_id)`, wait with `ssh_wait`, or use `ssh_cancel(task_id)` when termination is required.\n\
\n\
SAFETY: ssh_exec uses a **configurable whitelist/blacklist** to decide which commands need human confirmation. Read-only commands (ps, ls, cat, grep, df, ...) run WITHOUT a dialog. Dangerous commands (rm, kill, sudo, shutdown, write-redirects, pipe-to-shell, ...) trigger a NATIVE OS confirmation dialog the USER must click — you cannot bypass it. Before calling a dangerous command, briefly tell the user a dialog is coming. If they click Cancel, the tool returns a HARD STOP error ('⛔ 用户已拒绝高危操作'): immediately stop ALL further operations — do NOT retry the command, do NOT switch tools/paths/connections to work around it, do NOT continue to the next step of the task. Instead, output a summary of the current task (what you were doing, which steps are done, which step was rejected, what remains) and WAIT for the user to explicitly decide whether to continue. The sftp tools (sftp_upload/remove/rename) ALWAYS confirm regardless of rules, and the same hard-stop policy applies to every confirmation dialog. Reading a credential file (SSH keys, .env, /etc/shadow, cloud credential files) also ALWAYS confirms — via ssh_exec (cat/grep/head …) and via ssh_read_text — because its content would land directly in the conversation.\n\
\n\
FILE TRANSFER: if the user explicitly requests SFTP, call `sftp_upload`/`sftp_download` directly — never try ZMODEM first. Otherwise call read-only `transfer_preflight` and follow `recommended_method`; it checks ZMODEM, SFTP, rsync, target state and free space without writing. Use `remote_dir` plus optional `remote_name` for uploads; overwrite requires human confirmation. To READ file content use `ssh_read_text`; to WRITE credentials/config use `ssh_write_text`, never a shell heredoc/echo. If no method works, report the concrete reason and stop.\n\
VAULT GATE (applies to EVERY tool except ssh_status/ssh_wait/ssh_cancel/zmodem_status): MyShell stores all connection credentials in an encrypted vault. If the MyShell GUI isn't running, the tool AUTO-LAUNCHES it. If the vault is locked, the tool brings the MyShell window to the front and then WAITS UP TO 20 SECONDS in-call for the user to type the master password — if they unlock in time, this very call proceeds automatically. Only when the wait expires does it fail with '保险库未解锁'. When you see that error: the user was too slow, tell them the window is in the foreground, wait for their confirmation, then RETRY the same tool — do NOT switch to a different approach. The zmodem → sftp fallback only applies when the failure is about ZMODEM availability (e.g. lrzsz missing on the remote), NOT about the vault and NOT about a user-denied confirmation dialog.\n\
\n\
ASYNC TASKS: `ssh_run`, timed-out `ssh_exec` and ZMODEM return a `task_id`. Prefer one `ssh_wait(task_id, timeout)` call; timeout only ends the wait and NEVER cancels the task. Use `ssh_status`/`zmodem_status` with the returned cursor for incremental output. Terminal states are succeeded, failed, cancelled, timed_out, unknown; completion notifications also arrive, but the task id remains the source of truth. Complete stdout/stderr are persisted for 24h at `output_file`. `ssh_cancel` sends a termination request for SSH or ZMODEM; it does not prove the remote process exited — keep querying until terminal/unknown. Always query task state before retrying a timed-out non-idempotent command.\n\
\n\
SCENARIO SELECTION: local command → your local shell; one short remote command → ssh_exec; one long task → ssh_run + ssh_wait; many hosts → ssh_exec_many; upload → transfer_preflight then the recommended protocol; project directory download → download_project; interactive terminal → open_in_gui; batch/high-risk preparation → mcp_health (detailed=true adds versions, capabilities and stage timings).\n\
PRE-FLIGHT (multi-step tasks only): before a batch of calls, a transfer, or a screenshot, call `mcp_health` ONCE. It reports `gui_running`, `ipc_responsive`, `vault_state`, `mcp_version`, `gui_version`, `versions_match`, `error_log_path`, `attachment_dir_configured` and `ready` without touching any connection. It is the cheap way to learn that the attachment directory is unconfigured (which makes `screenshot_terminal` and `ssh_exec_many` fail) BEFORE you have burned half your budget. Do NOT call it as the first response to a `vault_locked` failure — the in-call wait already covered the short case; retry the SAME tool first.\n\
\n\
MANY HOSTS: use `ssh_exec_many`, not a loop. Pass `connections` + one command for a sweep, or `targets: [{connection, command|command_b64}]` for per-host commands. `max_concurrency` defaults to 4; `timeout` is per host. ONE confirmation lists every target and command. Results are classified and written with complete logs, manifest.json and summary.csv. For a retry, pass retry_failed_only=true and the previous output directory as batch_id; successful/skipped hosts are never rerun, and a fresh confirmation is required. Partial failure is normal — inspect every failed/timed-out host before declaring success.\n\
\n\
SFTP UNAVAILABLE: `sftp_*` and `ssh_write_text` open the SFTP subsystem fresh per call and retry ONCE on a timeout-shaped handshake failure. If it still fails, use the protocol selected by transfer_preflight; do not blindly switch after a user denial. `ssh_write_text` deliberately does NOT fall back to a shell write: its whole purpose is that credential bytes never pass through the remote line editor.\n\
\n\
GUI CRASHED: an IPC refusal is reported as 「MyShell GUI 已退出或崩溃」 with `error_kind: connect_failed` — never as a raw `os error 10061`. The tool auto-relaunches the GUI when the port file is stale; if it keeps failing, ask the user to reopen MyShell. A live-but-unresponsive GUI reports `ipc_unresponsive` and is NEVER relaunched (a second instance would hit the single-instance guard).\n\
\n\
TERM ON THE GUI CHANNEL: the `gui` channel declares `TERM=xterm-256color` when the remote shell has none, so `clear` and other terminfo-dependent commands behave predictably. It never overrides a TERM the user set themselves. The `pipe` channel has no PTY at all, so it makes no such promise.\n\
\n\
EVERY tool failure carries a machine-readable `error_kind` (`permission_denied` | `user_denied` | `timeout` | `busy` | `connection_lost` | `connect_failed` | `vault_locked` | `bad_request` | `not_found` | `internal`) plus a `hint` naming the next action. Branch on `error_kind`, not on the Chinese prose.\n\
RESULT FIELDS: `delivered: true` on a failure means the command WAS written to the SSH channel — the remote may have run it (or part of it), so do NOT blind-retry a non-idempotent command (rm, kill, write); confirm first. `interrupted: true` means the exit code has the 128+signal shape (130 = Ctrl-C) — it is NOT a clean no-output success. `completed: false` (gui channel only) means the shell's completion marker was never confirmed — the command may still be running, so treat `exit_code: null` as unknown, never as 0. `executed_in: \"headless_fallback\"` means you asked for `gui` but the GUI side failed and the command was run over the direct channel instead — the user saw NOTHING in any terminal tab; the reason is in `gui_fallback_reason`. Tell the user that this command did not appear in a tab, and fix the underlying cause (a stuck confirmation dialog, a dead session, or the per-connection exec lock) before assuming the visible-terminal experience works.\\n\\
\n\
SERIALIZATION: a connection's terminal runs one command at a time. A second `ssh_exec` on the same connection while the first is still running returns `error_kind: \"busy\"` with how long it has been running and the longest remaining wait — do NOT blind-retry; wait that long, or switch to `ssh_run` (asynchronous, exempt from this lock). Different connections run fully in parallel.\n\
\n\
ENCOUNTERING ERRORS: '保险库未解锁' means the tool already parked for 20 seconds waiting for the user and they didn't unlock in time — tell them the MyShell window is in the foreground, wait for their confirmation, then RETRY the same tool. '保险库尚未初始化' means first-time setup is needed in the GUI. Do not poll vault_status as the FIRST response to a locked vault: the in-call wait already covered the short case; poll it only when a retry fails the same way.";

fn tool_definitions() -> Value {
    json!({
        "tools": [
            {
                "name": "vault_status",
                "description": "Check whether the MyShell vault is unlocked, WITHOUT executing anything and WITHOUT exposing any connection data. Returns only booleans (`gui_running`, `initialized`, `unlocked`) and a `vault_state` string.\n\nWHEN TO USE: a gated tool already parks up to 20s in-call waiting for the user to unlock — so in the common case you never need this tool. Reach for it only when a gated tool FAILED with `error_kind: vault_locked` despite that wait AND a retry fails the same way: then poll THIS tool every ~5 seconds until `vault_state` is `unlocked`, and retry THE SAME tool once it is. Do not blind-retry the gated tool in a tight loop (each retry can re-trigger a confirmation dialog), and do not switch to a different tool (switching changes semantics).\n\nSECURITY: returns booleans only. While the vault is locked you still cannot see any connection names, hosts or credentials — that gate is unchanged.",
                "inputSchema": { "type": "object", "properties": {}, "required": [] }
            },
            {
                "name": "mcp_health",
                "description": "Pre-flight health check — GUI liveness, IPC, vault, versions, attachment directory and log paths. Read-only; exposes NO connection names, hosts, or credentials. detailed=true includes capabilities and stage timings.\n\nWHEN TO USE: BEFORE starting a multi-step task (a batch of ssh_exec calls, a file transfer, a screenshot). One call tells you whether the path is ready, instead of discovering it via a failed operation halfway through.\n\nWHEN NOT TO USE:\n- A gated tool already returned vault_locked — its in-call 20s wait covered the short case; retry the SAME tool first (vault_status is the fallback poll, this tool is the pre-check).\n- You are about to run one trivial command — just run it; the gate handles everything.\n\nOUTPUT FIELDS:\n- `gui_running` (bool): a MyShell GUI process is alive.\n- `ipc_responsive` (bool): the GUI answers the localhost IPC bridge (a live-but-wedged GUI reports false).\n- `vault_state` (string): unlocked / locked / not_initialized / gui_unavailable / ipc_unresponsive.\n- `attachment_dir_configured` (bool) and `attachment_dir` (string, only when configured): where screenshots and batch results are saved. When false, `screenshot_terminal` and `ssh_exec_many` FAIL — configure it in MyShell 设置 → MCP 支持 first.\n- `mcp_version`, `gui_version`, `versions_match`.\n- `mcp_log_dir`, `error_log_path`, `diagnostic_summary`.\n- `ready` + `next_action`; detailed=true adds capabilities and stage timings.",
                "inputSchema": { "type": "object", "properties": { "detailed": { "type": "boolean", "default": false } }, "required": [] }
            },
            {
                "name": "list_connections",
                "description": "List all SSH/SFTP/FTP connections saved in this user's MyShell client.\n\nWHEN TO USE: Always call this FIRST when the user mentions a remote server by name, nickname, alias, OR IP address — even if you think you know the name. Call this when the user asks 'what servers do I have', 'show my connections', or wants to know if a specific host is already configured. Knowing the full list helps you pick the right `connection` value for other tools.\n\nWHEN NOT TO USE: Don't use this for connections the user is defining on the fly (e.g. 'ssh to user@1.2.3.4'). MyShell tools only work with pre-saved connections.\n\nOUTPUT: JSON array, each item has `name`, `conn_type` (ssh/sftp/ftp/local), `group_path`. For security, host/port/username are NOT included - they are encrypted.\n\nIMPORTANT: other tools accept the connection `name` or the group-prefixed path ('/production/prod-db'). IP-based lookup requires the vault unlocked (IPs are encrypted). Passwords are never included, for security.\n\nVAULT REQUIRED: this call waits up to 20 seconds for unlock, then returns vault_locked. Results are cached for 5 seconds and invalidated when GUI connections change.",
                "inputSchema": { "type": "object", "properties": { "refresh": { "type": "boolean", "description": "Bypass the 5-second connection cache.", "default": false } }, "required": [] }
            },
            {
                "name": "ssh_exec",
                "description": "Run a shell command on a remote SSH server (non-interactive, one-shot). Returns stdout, stderr, and the process exit code.\n\nWHEN TO USE: The user wants to run a command on a remote server they've saved in MyShell — e.g. 'check disk usage on prod-db', 'restart nginx on web1', 'tail the log on api-server'. Prefer this over opening an interactive shell when the task is a single command with a defined end.\n\nWHEN NOT TO USE:\n- Interactive sessions (top, vim, less, mysql prompt) — this tool times out and won't stream output. Suggest the user run these in MyShell's GUI terminal instead.\n- Operations on a server NOT saved in MyShell — this tool can only reach pre-saved connections.\n- Operations the agent should do locally (read/write local files, run local commands) — use your own tools for those.\n- Long-running tasks (>5min): `apt upgrade`, `git clone` of large repos, `docker pull` of big images, full `npm install`, big `tar`/`rsync`. For these, use `ssh_run` instead — it returns a task_id immediately and you wait with `ssh_wait` or inspect incremental output with `ssh_status`. `ssh_exec` is the wrong tool here because even max `timeout=3600` can still hit the call's overall budget on very long jobs.\n\n⚠️ HUMAN CONFIRMATION REQUIRED: A native OS dialog pops up asking the user to approve. The command WILL NOT run until the user clicks 'Yes'. This is by design — AI-initiated remote execution is dangerous. Tell the user a confirmation dialog is coming. If they click Cancel the tool returns a HARD STOP error: stop the whole task, summarize progress for the user, and wait for their explicit decision to continue (see SAFETY).\n\nOUTPUT: JSON `{exit_code, stdout, stderr}`. `exit_code` is 0 on success. stdout/stderr are capped inline, but complete output is always written to output_file. Check truncated and byte counts. On timeout the result includes a queryable task_id and possible_remote_still_running=true; query before retrying.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "command": { "type": "string", "description": "Shell command to run. Executed via `bash -c` semantics on the remote. Avoid commands that read from stdin or wait for input (sudo without -n will hang until the timeout; use `sudo -n` to fail fast instead)." },
                        "command_b64": { "type": "string", "description": "Base64-encoded shell command. PREFERRED when the command contains many quotes, backslashes, `$`, backticks or regex braces — base64 has no character that needs JSON escaping, so this eliminates the entire class of malformed-JSON failures. Provide EITHER `command` or `command_b64` (if both, `command_b64` wins)." },
                        "exec_channel": { "type": "string", "enum": ["gui", "pipe"], "description": "Execution channel. `gui` (default, STRONGLY preferred) runs the command in a visible MyShell terminal tab so the user can watch; the exit code comes from the shell's `$?`. Long commands, pipes, `;`, `2>&1` and heredocs all work correctly on the gui channel. `pipe` runs it directly over the SSH exec channel (equivalent to `ssh host 'cmd'`) — nothing is shown to the user. USE `pipe` ONLY when writing credentials/tokens that `ssh_write_text` cannot handle, or when a previous `gui` result was character-corrupted. The confirmation dialog and command rules are identical on both channels." },
                        "timeout": { "type": "integer", "description": "Max seconds to wait before killing the command (default 60, max 3600=1h). For tasks longer than ~5min, prefer `ssh_run` + `ssh_status` polling instead of raising this. On timeout the result carries `timed_out: true` and `possible_remote_still_running: true` — the command is NOT killed remotely.", "default": 60, "minimum": 1, "maximum": 3600 }
                    },
                    "required": ["connection"],
                    "anyOf": [{ "required": ["command"] }, { "required": ["command_b64"] }]
                }
            },
            {
                "name": "ssh_run",
                "description": "Run a shell command on a remote SSH server asynchronously (returns a task_id immediately, then wait with `ssh_wait` or inspect incremental output with `ssh_status`). Designed for long-running tasks where blocking the conversation for minutes is impractical.\n\nWHEN TO USE:\n- Commands expected to take >1min: `apt upgrade`, `apt install`, `docker pull`, `docker compose up`, `git clone` of large repos, `npm/pnpm install`, `tar`/`rsync` of large trees, full system backups, long-running `find`/`grep`.\n- Any command where you'd otherwise need to set `ssh_exec` timeout >120s.\n\nWHEN NOT TO USE:\n- Quick status checks — use `ssh_exec` (synchronous, returns immediately on completion).\n- Interactive sessions — same as `ssh_exec`, doesn't stream.\n- Tasks you want the user to watch live — open a GUI terminal tab instead via `open_in_gui`.\n\nWORKFLOW:\n1. Call `ssh_run` → returns `{ task_id, status: \"started\" }` immediately (well under 1s, the actual command kicks off in background).\n2. Call `ssh_wait` once (default 25s) to wait for completion, or use `ssh_status` with cursor for incremental output. Completion also emits a notification.\n3. Terminal statuses are succeeded, failed, cancelled, timed_out, unknown. Check exit_code and error.\n4. Complete output is persisted for 24h after completion; stale ids return an error.\n\n⚠️ HUMAN CONFIRMATION REQUIRED (same as `ssh_exec`): A native OS dialog pops up before the command starts. The user MUST click 'Yes' for the command to run.\n\nOUTPUT on start: `{ task_id, status: \"started\", description: \"<conn>: <cmd prefix>\" }`. On poll: see `ssh_status` description.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "command": { "type": "string", "description": "Shell command to run. Executed via `bash -c` semantics on the remote. Avoid commands that read from stdin or wait for input. For long tasks, consider redirecting output to a log file (`> /tmp/run.log 2>&1`) and then `sftp_download` it after — keeps the live output small." },
                        "command_b64": { "type": "string", "description": "Base64-encoded shell command (same semantics as on `ssh_exec`). Use when the command has heavy quoting/escaping; mutually exclusive with `command`." },
                        "max_runtime_secs": { "type": "integer", "description": "Maximum remote runtime; default 86400.", "default": 86400, "minimum": 1 },
                        "idle_timeout_secs": { "type": "integer", "description": "Maximum silence between output chunks; 0 disables (default).", "default": 0, "minimum": 0 }
                    },
                    "required": ["connection"],
                    "anyOf": [{ "required": ["command"] }, { "required": ["command_b64"] }]
                }
            },
            {
                "name": "ssh_exec_many",
                "description": "Run the SAME shell command on SEVERAL saved connections concurrently, in one call. Returns a per-connection summary plus a local directory holding each host's full output.\n\nWHEN TO USE:\n- The user wants the same check on many machines ('check disk on all 52 nodes', 'collect the agent version everywhere').\n- Anything you would otherwise do by looping `ssh_exec` once per host — each loop iteration costs a tool call, and callers with a short per-call budget run out of them fast.\n\nWHEN NOT TO USE:\n- One host — use `ssh_exec`.\n- A DIFFERENT command per host — use `targets: [{connection, command|command_b64}]` in this tool.\n- Interactive sessions — same limits as `ssh_exec`.\n\nHOW IT RUNS: every host gets its own SSH exec channel (equivalent to `ssh host 'cmd'`), bounded by max_concurrency (default 4) — no shared shell or cross-host state. Command rules and the confirmation dialog are identical to `ssh_exec`, and ONE confirmation covers the WHOLE batch (the dialog lists every target host).\n\nOUTPUT: `summary` = {total, ok, failed} plus one entry per connection with {connection, ok, exit_code, bytes, error_kind}. `output_dir` holds complete per-host stdout/stderr logs, manifest.json and summary.csv. Set retry_failed_only=true and batch_id to rerun only failed/timed-out hosts with a fresh confirmation.\n\nPARTIAL FAILURE IS NORMAL: one unreachable host does not abort the others. Read `summary.failed` and the per-host `error_kind` before reporting success.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connections": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Connection names or group-paths to run on (2 or more). Duplicates are collapsed. Each entry is resolved exactly like `ssh_exec`'s `connection` parameter."
                        },
                        "command": { "type": "string", "description": "Shell command to run on EVERY host. Executed via `bash -c` semantics. Same rules as `ssh_exec`: avoid stdin-reading commands (use `sudo -n`)." },
                        "command_b64": { "type": "string", "description": "Base64-encoded shell command. PREFERRED when the command contains quotes, backslashes, `$`, backticks or regex braces. Provide EITHER `command` or `command_b64` (if both, `command_b64` wins)." },
                        "timeout": { "type": "integer", "description": "Per-host seconds to wait before giving up on that host (default 60, max 3600). This is PER HOST, not for the whole batch — hosts run in parallel, so the batch takes about as long as its slowest host.", "default": 60, "minimum": 1, "maximum": 3600 },
                        "output_dir": { "type": "string", "description": "Optional results directory; defaults to a fresh attachment subdirectory." },
                        "targets": { "type": "array", "items": { "type": "object", "properties": { "connection": {"type": "string"}, "command": {"type": "string"}, "command_b64": {"type": "string"} }, "required": ["connection"], "anyOf": [{"required": ["command"]}, {"required": ["command_b64"]}] }, "description": "Per-host commands; alternative to connections + one command." },
                        "max_concurrency": { "type": "integer", "default": 4, "minimum": 1, "maximum": 32 },
                        "retry_failed_only": { "type": "boolean", "default": false },
                        "batch_id": { "type": "string", "description": "Results directory returned by the previous run; required for retry_failed_only." }
                    },
                    "anyOf": [{ "required": ["connections", "command"] }, { "required": ["connections", "command_b64"] }, { "required": ["targets"] }]
                }
            },
            {
                "name": "ssh_status",
                "description": "Poll the status of a command launched by `ssh_run`. Returns current phase, accumulated stdout/stderr (last 4MB each), and the task_id.\n\nPHASES:\n- `Confirming`: waiting for the user to click 'Yes' on the OS confirmation dialog. If stuck here, remind the user to check for the dialog.\n- `Connecting`: SSH handshake + auth in progress.\n- `Running`: command is executing on the remote.\n- `Done`: finished successfully. `exit_code` is 0 (usually).\n- `Failed`: command exited non-zero, the connection died, the OS confirmation was cancelled, or the user denied the dialog. `error` field explains. If the error contains '⛔ 用户已拒绝高危操作', that is a HARD STOP: stop all further operations, summarize the current task for the user, and wait for their explicit decision to continue.\n\nRECOMMENDED POLL INTERVAL: 10-30s. Don't poll faster than 5s — the task state only updates on actual progress, and aggressive polling wastes your tool budget.\n\nWORKFLOW:\n1. After `ssh_run` returns, store the `task_id`.\n2. Loop: call `ssh_status` with the task_id, sleep 10-30s, repeat until `status` is `done` or `failed`.\n3. If you no longer need a task (e.g. you found a better way), call `ssh_status` once and ignore — the task is harmless and will auto-clean after 1h. There's no explicit `kill` yet (use `ssh_exec kill <pid>` on the remote if you really need to stop a runaway process).\n\nOUTPUT: `{ task_id, status, phase?, progress_pct?, bytes_done?, bytes_total?, stdout, stderr, exit_code?, error?, result? }`. `stdout`/`stderr` are the accumulated output so far (or final output if `done`/`failed`).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string", "description": "The task_id returned by ssh_run or a timed-out ssh_exec." },
                        "cursor": { "type": "string", "description": "next_cursor from the previous call; returns only output appended after it." }
                    },
                    "required": ["task_id"]
                }
            },
            {
                "name": "ssh_wait",
                "description": "Wait for an ssh_run, ssh_exec timeout or ZMODEM task to finish. Timeout only ends the local wait; it never cancels the task.",
                "inputSchema": { "type": "object", "properties": {
                    "task_id": { "type": "string" },
                    "timeout": { "type": "integer", "default": 25, "minimum": 1, "maximum": 120 }
                }, "required": ["task_id"] }
            },
            {
                "name": "ssh_cancel",
                "description": "Request cancellation of a running SSH or ZMODEM task. Returns termination_requested=true; query ssh_status/zmodem_status until a terminal status. This is not proof the remote process exited. The SSH channel is closed to interrupt the process; the durable task records `cancelled`, preserves output up to the cancel point, and reports whether the remote process may still be running.\n\nWHEN TO USE: A `ssh_run` task is taking too long or has gone sideways, and you want to stop it without waiting for the natural exit. Useful for runaway `docker pull`, `npm install` on the wrong repo, mis-targeted `find`, etc.\n\nWHEN NOT TO USE:\n- The task already has a terminal status — no cancellation is needed. Use `ssh_status` to check first.\n- You want to kill a process on the REMOTE that `ssh_run` isn't directly managing — use `ssh_exec 'kill <pid>'` instead, which targets the remote's process tree more precisely. `ssh_cancel` closes the SSH channel; the remote shell may still have child processes that survive.\n\nBEHAVIOR:\n- The cancel signal is sent immediately and is idempotent (calling twice is safe).\n- The task transitions to `cancelled`; future `ssh_status` calls see this state until the 24h retention expires. The remote shell may still have child processes that survive.\n- No OS confirmation dialog — cancellation is non-destructive (the remote is left with whatever state the command had reached), so we don't pester the user with a Yes/No prompt.\n\nOUTPUT: `{ task_id, ok: true, status: \"cancelling\" }` on success, or an error string if the task_id is unknown / already finalized.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string", "description": "The task_id returned by `ssh_run` (must still be in Running/Connecting/Confirming state — not yet Done/Failed)." }
                    },
                    "required": ["task_id"]
                }
            },
            {
                "name": "ssh_read_text",
                "description": "Read a remote text file's content, returned directly as a string — NO shell quoting, NO base64, NO SFTP round-trip to your side. Prefer this over `ssh_exec 'cat file'` for inspecting configs and logs.\n\nWHEN TO USE: You need to SEE a remote file's content — config files (sshd_config, nginx.conf, my.cnf, application.yaml), log excerpts, small scripts. This is the escape-free path: the path is passed as a JSON string parameter and handled entirely inside MyShell, so no shell metacharacter in the path or the content can break the call.\n\nWHEN NOT TO USE:\n- Binary files — this tool decodes UTF-8 and replaces invalid bytes; use `zmodem_download` / `sftp_download` instead.\n- Very large files (>1 MB by default) — set `max_bytes`, or download the file and read it locally.\n- Searching across many files (`grep -r`) — `ssh_exec` is the right tool there.\n\nIMPLEMENTATION NOTE: reads via the SFTP subsystem when available; if the server has no SFTP, it transparently falls back to a shell read with correct quoting. You do not need to care which path was used — the result reports it in `method`.\n\nOUTPUT: JSON with `content` (string), `bytes` (total file size), `truncated` (true if only the head was returned), `lines` (number of lines returned), `method` (`sftp` or `shell`).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "remote_path": { "type": "string", "description": "Absolute path to the remote text file (e.g. '/etc/ssh/sshd_config'). '~' is expanded." },
                        "max_bytes": { "type": "integer", "description": "Maximum bytes to return (default 1048576 = 1 MiB, max 8 MiB). Larger files are truncated from the end; `truncated: true` and `bytes` tell you the real size.", "default": 1048576 }
                    },
                    "required": ["connection", "remote_path"]
                }
            },
            {
                "name": "ssh_write_text",
                "description": "Write text content to a remote file, delivered as base64 bytes over the SFTP channel — the shell never sees the content, so NOTHING can corrupt it.\n\nWHEN TO USE:\n- Writing credentials, API keys, tokens, or config values (the reported `command_b64` character corruption on the gui path makes heredoc/echo writes unreliable — this tool bypasses that entirely).\n- Writing scripts or config files whose content contains `$`, backticks, quotes, braces, or multi-byte characters (Chinese text) that a shell heredoc would mangle.\n- Any file content you then verify with `ssh_read_text`.\n\nWHEN NOT TO USE:\n- Binary files — base64 of binary works, but prefer `sftp_upload` / `zmodem_upload` for whole files.\n- Appending to an existing file — this tool OVERWRITES (`mode: overwrite` default). Use `mode: append` to append.\n\n⚠️ HUMAN CONFIRMATION REQUIRED when the target path looks like a credential/secret file, and always when it would overwrite an existing file.\n\nOUTPUT: Confirmation with the byte count written and the path. Verify critical content with `ssh_read_text` afterwards.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "remote_path": { "type": "string", "description": "Absolute path to the remote file to write (e.g. '/opt/app/.env'). '~' is expanded. Parent directory must exist (use `sftp_mkdir` first)." },
                        "content_b64": { "type": "string", "description": "Base64-encoded UTF-8 content to write. PREFERRED — base64 has no character that needs JSON escaping, and the bytes reach the remote file untouched. Provide EITHER `content` or `content_b64` (if both, `content_b64` wins)." },
                        "content": { "type": "string", "description": "Plain text content to write (UTF-8). Use `content_b64` when the text contains many quotes/backslashes/newlines." },
                        "mode": { "type": "string", "enum": ["overwrite", "append"], "description": "`overwrite` (default) replaces the file; `append` adds to its end.", "default": "overwrite" }
                    },
                    "required": ["connection", "remote_path"],
                    "anyOf": [{ "required": ["content"] }, { "required": ["content_b64"] }]
                }
            },
            {
                "name": "sftp_list",
                "description": "List files and directories at a remote path on a saved SFTP/SSH server.\n\nWHEN TO USE: The user wants to browse remote files — e.g. 'what's in /var/log on the server', 'show me the files in /home/deploy/app'. Safe read-only operation, no confirmation needed.\n\nOUTPUT: JSON array of entries, each with `name`, `path` (full remote path), `is_dir` (bool), `size` (bytes), `permissions` (e.g. '-rw-r--r--'), `modified` (mtime). Sorted: directories first, then files alphabetically.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "path": { "type": "string", "description": "Remote directory path. Supports '~' and '~/subdir' (resolved via SFTP canonicalize). Defaults to '~' (home directory).", "default": "~" }
                    },
                    "required": ["connection"]
                }
            },
            {
                "name": "sftp_download",
                "description": "Download a single file from a remote SSH/SFTP server to the local filesystem.\n\nWHEN TO USE: User wants to fetch a remote file — e.g. 'download /etc/nginx/nginx.conf from web1', 'grab yesterday's log from /var/log/myapp.log'. Read-only on the server; writes to local disk.\n\nWHEN NOT TO USE: For reading a file's content into the conversation, you usually want to download it first then read it locally. Don't try to 'stream' large files — download to disk.\n\nFALLBACK ORDER: `zmodem_download` is tried FIRST; use this tool when the ZMODEM task fails (e.g. lrzsz missing on the remote) or the user explicitly asked for SFTP.\n\nOUTPUT: Confirmation message on success. The local file is overwritten if it exists.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "remote_path": { "type": "string", "description": "Absolute remote file path. Must be a file, not a directory." },
                        "local_path": { "type": "string", "description": "Absolute local path where the file will be saved (e.g. 'C:\\\\Users\\\\me\\\\downloads\\\\nginx.conf'). Parent directory must exist." }
                    },
                    "required": ["connection", "remote_path", "local_path"]
                }
            },
            {
                "name": "sftp_upload",
                "description": "Upload a single local file to a remote SSH/SFTP server.\n\nWHEN TO USE: User wants to push a file — e.g. 'deploy this config to /etc/nginx/nginx.conf', 'copy the new build to /var/www/html'. remote_dir is a directory; remote_name selects the filename. An existing target requires explicit confirmation before overwrite.\n\nUse transfer_preflight when the user did not choose a protocol. If the user explicitly asks for SFTP, call this tool directly.\n\n⚠️ HUMAN CONFIRMATION REQUIRED: A native OS dialog pops up warning the user about the upload (potential overwrite). Won't proceed until the user clicks 'Yes'.\n\nOUTPUT: Confirmation message. remote_dir is the target directory; remote_name overrides the local basename. Existing targets require explicit overwrite confirmation.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "local_path": { "type": "string", "description": "Absolute local file path to upload. Must exist and be readable." },
                        "remote_dir": { "type": "string", "description": "Remote target DIRECTORY." },
                        "remote_name": { "type": "string", "description": "Optional single remote filename; defaults to local basename." },
                        "remote_path": { "type": "string", "description": "Deprecated alias for remote_dir." }
                    },
                    "required": ["connection", "local_path"],
                    "anyOf": [{ "required": ["remote_dir"] }, { "required": ["remote_path"] }]
                }
            },
            {
                "name": "transfer_preflight",
                "description": "Read-only probe of ZMODEM, SFTP, rsync, target directory, writability and free space before choosing an upload method. Does not create or overwrite files.",
                "inputSchema": { "type": "object", "properties": {
                    "connection": { "type": "string" }, "remote_dir": { "type": "string" },
                    "required_bytes": { "type": "integer", "minimum": 0, "default": 0 }
                }, "required": ["connection", "remote_dir"] }
            },
            {
                "name": "sftp_mkdir",
                "description": "Create a new directory on a remote SSH/SFTP server.\n\nWHEN TO USE: User wants to create a remote folder before uploading files, set up a deployment path, etc. Errors if the path already exists or the parent doesn't.\n\nOUTPUT: Confirmation message. Does NOT create intermediate parent directories (like `mkdir -p` would) — if you need nested dirs, create them one level at a time.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "path": { "type": "string", "description": "Remote directory path to create (absolute)." }
                    },
                    "required": ["connection", "path"]
                }
            },
            {
                "name": "sftp_remove",
                "description": "Delete a file or directory on a remote SSH/SFTP server.\n\nWHEN TO USE: Rarely. The user explicitly asks to delete a remote file or empty directory.\n\n⚠️ HUMAN CONFIRMATION REQUIRED: A native OS dialog pops up warning about irreversible deletion. Won't proceed until the user clicks 'Yes'.\n\n⚠️ DANGEROUS: Cannot be undone. If `path` is a directory, it must be empty (this tool does NOT do recursive delete). If you find yourself wanting to delete a non-empty directory or use wildcards, STOP and ask the user to confirm explicitly — a wrong path can wipe important files.\n\nOUTPUT: Confirmation message on success.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "path": { "type": "string", "description": "Remote path to delete. Can be a file or an EMPTY directory." }
                    },
                    "required": ["connection", "path"]
                }
            },
            {
                "name": "sftp_rename",
                "description": "Rename or move a file/directory on a remote SSH/SFTP server.\n\nWHEN TO USE: User wants to rename a remote file or move it to a different directory on the SAME server — e.g. 'rename app.log to app.log.old', 'move /tmp/upload.zip to /opt/deploy/'.\n\n⚠️ HUMAN CONFIRMATION REQUIRED: A native OS dialog pops up warning that this may overwrite the destination. Won't proceed until the user clicks 'Yes'.\n\nWHEN NOT TO USE: Cross-server moves — this tool only works within one server. To move between servers, download then upload.\n\nOUTPUT: Confirmation message on success.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "old_path": { "type": "string", "description": "Current remote path (source)." },
                        "new_path": { "type": "string", "description": "New remote path (destination)." }
                    },
                    "required": ["connection", "old_path", "new_path"]
                }
            },
            {
                "name": "upload_project",
                "description": "打包并上传整个项目目录到远程服务器，自动解压。\n\nWHEN TO USE: 用户要把一个本地项目目录（含子目录）整体部署到远程服务器时 — 例如 '把 ./myapp 部署到 prod-server 的 /opt/myapp'、'上传这个文件夹到服务器并解压'。工具会自动执行：(1) 把本地目录打成 tar.gz 压缩包，(2) 通过 SSH 流式传输到服务器，(3) 在远程解压到指定路径。比逐个 sftp_upload 文件高效得多。\n\nWHEN NOT TO USE:\n- 只上传单个文件 — 用 sftp_upload 更快\n- 服务器未保存在 MyShell — 只能操作已保存的连接\n- 需要增量同步 — 此工具每次都会传整个目录\n\n⚠️ HUMAN CONFIRMATION REQUIRED: 上传可能覆盖远程文件，会弹出原生 OS 确认对话框，用户必须点击 'Yes' 才能继续。\n\nOUTPUT: 成功时返回确认消息（含传输大小和解压路径），失败返回错误。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "local_dir": { "type": "string", "description": "本地项目目录的绝对路径（如 'F:\\\\dev\\\\myapp'）。目录必须存在且可读。" },
                        "remote_dir": { "type": "string", "description": "远程目标目录的绝对路径（如 '/opt/myapp'）。工具会在 remote_dir 下自动创建与本地目录同名的子目录并解压。" }
                    },
                    "required": ["connection", "local_dir", "remote_dir"]
                }
            },
            {
                "name": "download_project",
                "description": "下载远程服务器上的整个项目目录到本地，自动解压。\n\nWHEN TO USE: 用户要把远程服务器上的整个项目目录下载到本地时 — 例如 '把 /opt/myapp 下载到本地'、'备份服务器上的项目'。工具会自动执行：(1) 在服务器上把目录打成 tar.gz 压缩包，(2) 通过 SFTP 下载到本地，(3) 在本地解压到指定路径。比逐个 sftp_download 文件高效得多。\n\nWHEN NOT TO USE:\n- 只下载单个文件 — 用 sftp_download 更快\n- 服务器未保存在 MyShell — 只能操作已保存的连接\n\n⚠️ HUMAN CONFIRMATION REQUIRED: 会弹出原生 OS 确认对话框，用户必须点击 'Yes' 才能继续。\n\nOUTPUT: 成功时返回确认消息（含传输大小和解压路径），失败返回错误。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "remote_dir": { "type": "string", "description": "远程项目目录的绝对路径（如 '/opt/myapp'）。目录必须存在且可读。" },
                        "local_dir": { "type": "string", "description": "本地目标目录的绝对路径（如 'F:\\\\dev\\\\myapp_backup'）。工具会在此目录下创建与远程目录同名的子目录并解压。" }
                    },
                    "required": ["connection", "remote_dir", "local_dir"]
                }
            },
            {
                "name": "test_connection",
                "description": "Verify that a saved connection still works (TCP dial + SSH handshake + auth + channel open). No commands run.\n\nWHEN TO USE: The user reports connection issues ('I can't reach prod-db', 'is the staging server up?') or you got an unexpected error from ssh_exec/sftp_list and want to diagnose. Quick, read-only, no confirmation needed.\n\nDISAMBIGUATION: If a host is saved as both an SSH and an SFTP connection (same IP/name), this tool probes the SSH one automatically — so passing a bare IP like '135.32.64.30' just works without needing the group path. Only a genuine ambiguity within SSH connections (two SSH entries, same host) returns an error listing the candidates.\n\nOUTPUT: Success message including the actual host:port that was contacted, or an error explaining which step failed (unreachable / auth refused / channel blocked).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC }
                    },
                    "required": ["connection"]
                }
            },
            {
                "name": "screenshot_terminal",
                "description": "Capture a PNG screenshot of a saved connection's terminal viewport. Returns the absolute file path by default; return_image=true returns MCP image content with connection, tab and capture time metadata.\n\nWHEN TO USE: The user wants a visual record of what's on the terminal — e.g. 'screenshot the terminal', 'capture this screen', 'save what I'm seeing'. Also useful when you (the AI) need to see visual output that can't be expressed as text: full-screen TUIs (htop, vim), rendered charts/boxes, ASCII art, color-dependent output, or error screens with colored highlighting.\n\nWHEN NOT TO USE:\n- To read text command output — use `ssh_exec` instead and parse stdout.\n- To capture non-terminal UI (the GUI's own panels, dialogs, etc.) — this tool only captures the terminal viewport.\n\nHOW IT WORKS: the capture runs inside the MyShell GUI (the MCP server has no access to the GUI's xterm DOM). If the connection already has an open terminal tab, that tab's screen is captured. If no tab is open, the GUI opens one and waits for the connection to finish before capturing. The GUI does NOT steal window focus for this (unlike open_in_gui) — the user's current view is left alone.\n\nREQUIRES: the attachment directory must be configured (Settings → MCP 支持 → 附件目录); an unconfigured directory returns an actionable error. Default returns the path; set return_image=true to receive the PNG inline.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "return_image": { "type": "boolean", "default": false, "description": "Return PNG image content in addition to the saved path." },
                        "label": { "type": "string", "description": "Optional tag that leads the saved FILENAME. Use it when the picture is of a DIFFERENT machine than the connection identity — the classic case is a jump host: the connection is 'ias@135.32.64.34' but you are capturing 135.32.64.201's result, so pass label=\"135.32.64.201\" and the file is named 截图_135.32.64.201_ias@135.32.64.34_<ts>.png. The connection identity is always kept too, so the source of the capture stays answerable. Omit for a plain screenshot of the connection's own screen." }
                    },
                    "required": ["connection"]
                }
            },
            {
                "name": "open_in_gui",
                "description": "Open a saved connection in the MyShell GUI as a tab (terminal or SFTP file browser). The GUI window is brought to the foreground and the connection is established automatically — the user sees a live, interactive tab.\n\nWHEN TO USE: The user wants to SEE and INTERACT with the connection themselves — e.g. 'open prod-db in MyShell', 'connect so I can watch', 'show me the terminal', 'let me browse files on web1'. Unlike ssh_exec/sftp_* (headless, return text), this opens a visible GUI tab the user can take over.\n\nTAB TYPES:\n- Default (omit `tab_type`): opens the connection's natural tab — a terminal for SSH connections, a file browser for SFTP connections.\n- `tab_type: \"terminal\"`: force a terminal (shell) tab.\n- `tab_type: \"sftp\"`: force an SFTP file-browser tab (useful to browse files on an SSH connection).\n\nFOCUS BEHAVIOR: If a matching tab for this connection is ALREADY open, the tool focuses (switches to) it instead of opening a duplicate. So calling this twice is safe — the second call just brings the existing tab to front.\n\nWHEN NOT TO USE:\n- For headless command execution where you just need the output — use `ssh_exec` instead.\n- When the MyShell GUI isn't running — this tool returns an error. Suggest the user open MyShell first, or use ssh_exec/sftp_* as a fallback.\n\nREQUIRES: The MyShell GUI application must be running on the same machine (communicates over a localhost IPC channel).\n\nOUTPUT: Confirmation of what happened (focused an existing tab, or opened a new terminal/SFTP tab) and that the window was focused.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "tab_type": {
                            "type": "string",
                            "enum": ["auto", "terminal", "sftp"],
                            "description": "Which kind of tab to open. 'auto' (default) uses the connection's natural type (terminal for SSH, file browser for SFTP). 'terminal' forces a shell tab. 'sftp' forces a file-browser tab.",
                            "default": "auto"
                        }
                    },
                    "required": ["connection"]
                }
            },
            {
                "name": "zmodem_download",
                "description": "Download a file from a remote SSH server using the ZMODEM protocol (remote `sz` → local). This is the PREFERRED transfer method — try it first for file downloads.\n\nWHEN TO USE (strict two-step policy):\n1. First call THIS tool for the download. ZMODEM works in restricted environments where SFTP is unavailable (connection saved as SSH-only with no SFTP, SFTP subsystem disabled, restricted/chroot shell, jump host, embedded device, etc.).\n2. If the ZMODEM task fails for a TECHNICAL reason (most commonly `sz` missing on the remote — the task fails after ~20s with a hint to install lrzsz, or transfer timeout), fall back to `sftp_download`. Tell the user: 'zmodem 失败，改用 SFTP 方式传输'. Do NOT fall back after a user-denied confirmation dialog — that is a hard stop.\n3. If the user explicitly asked for SFTP, use `sftp_download` directly.\n\nNEVER use `ssh_exec` + base64/cat/heredoc to transfer file content — it breaks on binary/large files. If both zmodem and sftp fail, tell the user and stop.\n\nPREREQUISITE: The remote server must have `sz` installed (part of the `lrzsz` package). If it's missing, the task fails after ~20s with a hint to install lrzsz.\n\nASYNC: returns IMMEDIATELY with {task_id, status:\"running\"}; the transfer runs in the background. The GUI auto-launches if it isn't running; a locked vault fails the tool call INSTANTLY with '保险库未解锁' (the MyShell window is brought to the front for the user) — tell the user to unlock, then retry. No human confirmation dialog (read-only on the remote).\n\nFINAL RESULT: when `zmodem_status` returns status=\"done\", its `result` field has `{files:[{name, local_path, bytes}]}`.\n\nNOTE: the `timeout` param (default 120s) caps the background transfer, not the tool-call window (which is <1s).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "remote_path": { "type": "string", "description": "Absolute remote path of ONE FILE to download (passed verbatim to `sz -r`).\n\n⚠️ NOT a directory. `sz` cannot open a directory — lrzsz answers 'Can't open any requested files' and exits 128, and the path is shell-quoted so no glob is expanded either. To move a whole tree, use `download_project` (tar over SFTP) instead.\n\nThis param's description previously claimed directories were recursed and their subtree mirrored. That was never true: nothing in the download path walks a tree. (`zmodem_upload` DOES recurse, because its uploader expands folders into relative ZFILE offers — the two directions are deliberately asymmetric.)" },
                        "local_dir": { "type": "string", "description": "Absolute local directory where the file lands. Must exist. The local name comes from the remote offer." },
                        "timeout": { "type": "integer", "description": "Max seconds to wait for the transfer (default 120). The first 20s is an initial handshake timeout before the transfer is considered stalled.", "default": 120 }
                    },
                    "required": ["connection", "remote_path", "local_dir"]
                }
            },
            {
                "name": "zmodem_upload",
                "description": "Upload a local file to a remote SSH server using the ZMODEM protocol (local → remote `rz`). This is the PREFERRED transfer method — try it first for file uploads.\n\nWHEN TO USE (strict two-step policy):\n1. First call THIS tool for the upload. ZMODEM works in restricted environments where SFTP is unavailable (connection saved as SSH-only with no SFTP, SFTP subsystem disabled, restricted/chroot shell, jump host, embedded device, etc.).\n2. If the ZMODEM task fails for a TECHNICAL reason (most commonly `rz` missing on the remote — the task fails after ~20s, or transfer timeout), fall back to `sftp_upload`. Tell the user: 'zmodem 失败，改用 SFTP 方式传输'. Do NOT fall back after a user-denied confirmation dialog — that is a hard stop.\n3. If the user explicitly asked for SFTP, use `sftp_upload` directly.\n\nNEVER use `ssh_exec` + base64/cat/heredoc/echo to transfer file content — it breaks on binary/large files. If both zmodem and sftp fail, tell the user and stop.\n\nPREREQUISITE: The remote server must have `rz` installed (part of the `lrzsz` package). If missing, the task fails after ~20s.\n\nASYNC: returns IMMEDIATELY with {task_id, status:\"running\"}; the transfer runs in the background. The GUI auto-launches if it isn't running; a locked vault fails the tool call INSTANTLY with '保险库未解锁' (the MyShell window is brought to the front for the user) — tell the user to unlock, then retry. The OS confirmation dialog pops AFTER the tool returns — remind the user to click it if the first `zmodem_status` poll shows phase=`Confirming`. You MUST then poll `zmodem_status(task_id)` every 5-10s until status is `done` or `failed`.\n\n⚠️ HUMAN CONFIRMATION REQUIRED: A native OS dialog pops up (writing to the remote server). Won't proceed until the user clicks 'Yes'. This happens AFTER the tool returns, in the background.\n\nFINAL RESULT: when `zmodem_status` returns status=\"done\", its `result` field has `{remote_path, bytes}`.\n\nNOTE: the `timeout` param (default 120s) caps the background transfer, not the tool-call window (which is <1s).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": CONNECTION_PARAM_DESC },
                        "local_path": { "type": "string", "description": "Absolute local path to upload. Must exist. May be a file OR a directory — directories are expanded recursively and their tree mirrored under remote_dir (ZFILE offers carry relative paths; lrzsz rz creates the subdirectories)." },
                        "remote_dir": { "type": "string", "description": "Remote target DIRECTORY (absolute). rz receives into this directory; the file keeps its local basename. `cd <remote_dir>` is run before rz, so the directory must exist." },
                        "timeout": { "type": "integer", "description": "Max seconds to wait for the transfer (default 120).", "default": 120 }
                    },
                    "required": ["connection", "local_path", "remote_dir"]
                }
            },
            {
                "name": "zmodem_status",
                "description": "Poll the status of a background ZMODEM upload/download task started by `zmodem_upload` or `zmodem_download`.\n\nWHEN TO USE: After calling `zmodem_upload`/`zmodem_download` (which return immediately with a `task_id`), call THIS tool with that `task_id` to check progress, or wait with `ssh_wait`. Wait until a terminal status: succeeded, failed, cancelled, timed_out or unknown.\n\nOUTPUT: JSON with `task_id`, one of the seven unified statuses, phase, progress, cursor-based output and a complete output_file. If the error contains '⛔ 用户已拒绝高危操作', that is a HARD STOP — stop all further operations, summarize the current task for the user, and wait for their explicit decision to continue.\n\nERROR '未找到任务': the task id is invalid, the 24h retention expired, or an old MCP process created a legacy in-memory task. Query its durable record before assuming the transfer did not complete.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string", "description": "The task_id returned by zmodem_upload/zmodem_download." }
                    },
                    "required": ["task_id"]
                }
            }
        ]
    })
}

// ============ Async transfer task table ============
//
// ZMODEM transfers outlast any single MCP tool-call window: the client (ZCode,
// Cursor, etc.) imposes a 30s hard timeout on each tools/call, but a transfer
// needs a human-confirmation dialog + the actual byte streaming. So we run
// transfers as detached tokio tasks and let the AI poll for completion via
// `zmodem_status`. Each task writes its progress into this shared table.

/// Lifecycle of an async transfer task.
#[derive(Clone, Debug, PartialEq, Eq)]
enum TaskPhase {
    /// Waiting for the user to click the OS confirmation dialog (upload only).
    Confirming,
    /// Connecting + negotiating ZMODEM (pre-handshake). The first-frame
    /// timeout (lrzsz installed? path exists?) happens here.
    Connecting,
    /// Bytes are flowing.
    Transferring,
    /// Finished successfully.
    Done,
    /// Failed.
    Failed,
}

/// A snapshot of one transfer task, readable by `zmodem_status`.
#[derive(Clone, Debug)]
struct TransferTask {
    phase: TaskPhase,
    /// "download" or "upload".
    direction: String,
    /// Human-readable description for the status tool output.
    description: String,
    /// Resolved connection id, when the task has one. Used to address the
    /// per-connection GUI badge (`exec_task_progress`) — parsing it back out
    /// of `description` would couple a display string to control flow.
    conn_id: Option<String>,
    /// Bytes transferred so far (0 until handshake completes).
    bytes_done: u64,
    /// Total bytes (file size), 0 if unknown.
    bytes_total: u64,
    /// Set when phase == Done: the result payload (files / remote_path).
    result: Option<Value>,
    /// Set when phase == Failed.
    error: Option<String>,
    /// When the task was created (for staleness / cleanup decisions).
    started_at: std::time::Instant,
}

/// Running byte accounting for one ZMODEM transfer.
///
/// `sz -r` on a directory emits one `Offer` per file, and each file's
/// `Progress` / `FileComplete` events only speak for *that* file. Reporting
/// an event's own numbers straight into `TransferTask` therefore resets the
/// bar to 0 at every new offer, and the last event to arrive decides what
/// `bytes_total` ends up as. That is not hypothetical: the per-file-complete
/// branch used to pass a literal `0` as the total, so a **successful** 2 MiB
/// download reported "0% / 2097152 bytes" forever.
///
/// This type keeps the two accumulators and is deliberately pure so the
/// behaviour can be unit-tested without a live SSH session.
#[derive(Default, Debug, PartialEq)]
struct TransferProgress {
    /// Sum of every offer's declared size (the whole transfer's total).
    grand_total: u64,
    /// Completed files + the current file's progress.
    done_bytes: u64,
}

impl TransferProgress {
    /// A new file was offered at `size` bytes.
    fn offer(&mut self, size: u64) -> (u64, u64) {
        self.grand_total = self.grand_total.saturating_add(size);
        (self.done_bytes, self.grand_total)
    }

    /// `transferred` bytes of the current file are done; `total` is that
    /// file's own size. It may only *widen* the transfer total — replacing
    /// it would drop every previously-seen file back out of the denominator.
    fn progress(&mut self, transferred: u64, total: u64) -> (u64, u64) {
        if total > self.grand_total {
            self.grand_total = total;
        }
        (
            self.done_bytes.saturating_add(transferred),
            self.grand_total,
        )
    }

    /// The current file finished with `bytes` bytes actually written.
    fn file_complete(&mut self, bytes: u64) -> (u64, u64) {
        self.done_bytes = self.done_bytes.saturating_add(bytes);
        (self.done_bytes, self.grand_total)
    }

    /// Final (done, total). `actual` is the summed size of everything that
    /// really landed, which wins over the offer-derived total so a file that
    /// arrived short still reports truthfully.
    fn finish(&self, actual: u64) -> (u64, u64) {
        (
            actual,
            if self.grand_total > 0 {
                self.grand_total
            } else {
                actual
            },
        )
    }
}

impl TransferTask {
    fn new(direction: &str, description: String, bytes_total: u64) -> Self {
        Self::with_conn_id(direction, description, None, bytes_total)
    }

    /// Same as `new`, but records the connection id so per-connection GUI
    /// affordances (the `ssh_run` progress badge) can address the tab.
    fn with_conn_id(
        direction: &str,
        description: String,
        conn_id: Option<String>,
        bytes_total: u64,
    ) -> Self {
        Self {
            phase: TaskPhase::Confirming,
            direction: direction.to_string(),
            description,
            conn_id,
            bytes_done: 0,
            bytes_total,
            result: None,
            error: None,
            started_at: std::time::Instant::now(),
        }
    }

    /// Render the task as the MCP tool result text the AI sees.
    fn to_status_text(&self, task_id: &str) -> Value {
        let phase_str = match self.phase {
            TaskPhase::Confirming => "等待用户确认（请点击弹出的对话框）",
            TaskPhase::Connecting => "连接中（握手）",
            TaskPhase::Transferring => "传输中",
            TaskPhase::Done => "已完成",
            TaskPhase::Failed => "失败",
        };
        let pct = if self.bytes_total > 0 {
            (self.bytes_done * 100 / self.bytes_total).min(100)
        } else {
            0
        };
        let text = format!(
            "ZMODEM {} 任务 [{}]：{}\n状态：{}（{}% / {} 字节）",
            self.direction, task_id, self.description, phase_str, pct, self.bytes_done
        );
        match &self.phase {
            TaskPhase::Done => json!({
                "content": [{ "type": "text", "text": text }],
                "task_id": task_id,
                "status": "done",
                "progress_pct": pct,
                "bytes_done": self.bytes_done,
                "bytes_total": self.bytes_total,
                "result": self.result.clone().unwrap_or(json!(null))
            }),
            TaskPhase::Failed => json!({
                "content": [{ "type": "text", "text": format!("{}\n错误：{}", text, self.error.as_deref().unwrap_or("未知")) }],
                "task_id": task_id,
                "status": "failed",
                "error": self.error.clone().unwrap_or_default()
            }),
            _ => json!({
                "content": [{ "type": "text", "text": text }],
                "task_id": task_id,
                "status": "running",
                "phase": format!("{:?}", self.phase),
                "progress_pct": pct,
                "bytes_done": self.bytes_done,
                "bytes_total": self.bytes_total
            }),
        }
    }
}

// ============ Shared state ============

struct McpState {
    app: AppState,
    task_store: mcp_tasks::TaskStore,
    notify: Option<Arc<Mutex<std::io::BufWriter<std::io::Stdout>>>>,
    connection_cache: Mutex<Option<(std::time::Instant, u64, Vec<Value>)>>,
    /// Async transfer tasks keyed by id. Written by background tokio tasks (the
    /// actual transfer drivers), read by the synchronous `zmodem_status` tool.
    /// Each entry is updated in place as the transfer progresses.
    tasks: Arc<Mutex<HashMap<String, TransferTask>>>,
    /// Per-exec-task cancel control plane. Inserted by `ssh_run`, looked up
    /// by `ssh_cancel` to flip a `watch::Sender` that the collect loop in
    /// `run_ssh_exec_task` is subscribed to via `tokio::select!`. Entries
    /// are removed in the same place the `TransferTask` entry is finalized
    /// (the spawn closure), so a stale task_id won't get a phantom cancel.
    exec_controls: Arc<Mutex<HashMap<String, ExecControl>>>,
    zmodem_cancels: Arc<Mutex<HashMap<String, ExecControl>>>,
    local_wait_cancels: Mutex<std::collections::HashSet<String>>,
    local_wait_requests: Mutex<std::collections::HashMap<String, String>>,
}

/// Control handle for a running ssh_run task. The collect loop in
/// `run_ssh_exec_task` subscribes to `cancel_tx` and bails out of the
/// select! when a value arrives; `ssh_cancel` is what flips it.
struct ExecControl {
    /// Single-value watch channel: starts at `false`, `ssh_cancel` sends
    /// `true` to request termination. Subscribers re-check on every
    /// `changed()` wakeup.
    cancel_tx: tokio::sync::watch::Sender<bool>,
}

/// Resolve a connection name/group-path to its id WITHOUT needing the DEK
/// (plaintext-only DB lookup). Independent of `McpState` so background tasks
/// (which only hold an `AppState` clone) can call it.
fn resolve_connection_id(
    app: &AppState,
    query: &str,
    expected_conn_type: Option<&str>,
) -> Result<String, String> {
    let db = app.db.lock().map_err(|e| e.to_string())?;
    let connections = db::get_all_connections_plaintext(&db).map_err(|e| e.to_string())?;

    let type_ok = |c: &ConnectionConfig| match expected_conn_type {
        Some(t) => c.conn_type == t,
        None => true,
    };

    // Pass 1: exact name match.
    let by_name: Vec<_> = connections
        .iter()
        .filter(|c| c.name == query && type_ok(c))
        .collect();
    if by_name.len() == 1 {
        return Ok(by_name[0].id.clone());
    }
    if by_name.len() > 1 {
        return Err(ambiguous_error(query, expected_conn_type, &by_name));
    }

    // Pass 2: group-prefixed path match.
    let by_path: Vec<_> = connections
        .iter()
        .filter(|c| {
            format!("{}/{}", c.group_path.trim_end_matches('/'), c.name) == query && type_ok(c)
        })
        .collect();
    if by_path.len() == 1 {
        return Ok(by_path[0].id.clone());
    }
    if by_path.len() > 1 {
        return Err(ambiguous_error(query, expected_conn_type, &by_path));
    }

    // Type-mismatch hint.
    if let Some(t) = expected_conn_type {
        let any_match: Vec<_> = connections
            .iter()
            .filter(|c| {
                c.name == query
                    || format!("{}/{}", c.group_path.trim_end_matches('/'), c.name) == query
            })
            .collect();
        if !any_match.is_empty() {
            let types: Vec<&str> = any_match.iter().map(|c| c.conn_type.as_str()).collect();
            return Err(format!(
                "找到了连接 '{}'，但类型是 {}，而当前操作需要 {} 类型。请确认连接配置或换一个连接。",
                query, types.join("/"), t
            ));
        }
    }

    Err(format!(
        "未找到连接: {}。注意：按 IP 查找需要先打开 GUI 并解锁保险库（IP 是加密存储的）。调用 list_connections 查看所有可用连接（按名称）。",
        query
    ))
}

/// Full credential resolution for background tasks: ensure the GUI is running
/// and the vault is unlocked (fail-fast, auto-launching the GUI if needed),
/// then ask the GUI to decrypt the connection. Each failure is reported as a
/// task error via `fail`.
async fn resolve_config_for_task(
    app: &AppState,
    conn_name: &str,
    expected_conn_type: Option<&str>,
    fail: &impl Fn(String),
) -> Option<ConnectionConfig> {
    // This is mostly a race guard: the vault gate at the top of call_tool
    // has already run, so the common case is an instant Ok. If the vault
    // got locked in between (auto-lock timer), we fail the task fast
    // instead of silently waiting. spawn_blocking keeps the gate's internal
    // std::thread::sleep off the async worker (same rationale as call_tool).
    let gate = tokio::task::spawn_blocking(ensure_vault_ready)
        .await
        .unwrap_or_else(|e| {
            Err(VaultGateError::GuiUnavailable(format!(
                "门禁探测任务失败: {e}"
            )))
        });
    if let Err(e) = gate {
        fail(e.to_string());
        return None;
    }
    // Resolve the connection id (plaintext DB lookup).
    let conn_id = match resolve_connection_id(app, conn_name, expected_conn_type) {
        Ok(id) => id,
        Err(e) => {
            fail(e);
            return None;
        }
    };
    // Ask the GUI to decrypt the connection config.
    match get_config_from_gui(&conn_id) {
        Ok(c) => Some(c),
        Err(e) => {
            fail(format!("解析连接凭证失败: {}", e));
            None
        }
    }
}

impl McpState {
    /// Plaintext-only connection lookup. Delegates to the standalone
    /// `resolve_connection_id` (shared with background tasks).
    fn find_connection_id(
        &self,
        query: &str,
        expected_conn_type: Option<&str>,
    ) -> Result<String, String> {
        if let Ok(items) = cached_connections(self, false) {
            let type_ok = |c: &Value| expected_conn_type.map_or(true, |t| c["conn_type"] == t);
            let by_name: Vec<_> = items
                .iter()
                .filter(|c| c["name"] == query && type_ok(c))
                .collect();
            if by_name.len() == 1 {
                return Ok(by_name[0]["connection_id"].as_str().unwrap_or("").into());
            }
            let by_path: Vec<_> = items
                .iter()
                .filter(|c| {
                    let path = format!(
                        "{}/{}",
                        c["group_path"]
                            .as_str()
                            .unwrap_or("/")
                            .trim_end_matches('/'),
                        c["name"].as_str().unwrap_or("")
                    );
                    path == query && type_ok(c)
                })
                .collect();
            if by_path.len() == 1 {
                return Ok(by_path[0]["connection_id"].as_str().unwrap_or("").into());
            }
            if by_name.len() > 1 || by_path.len() > 1 {
                return Err(format!(
                    "连接 '{}' 匹配到多条，请使用完整组路径: {}",
                    query,
                    serde_json::to_string(&by_name).unwrap_or_default()
                ));
            }
        }
        if let Some(ep) = read_gui_ipc_endpoint() {
            if let Some(response) = ipc_request(
                &ep,
                json!({"action": "resolve_connection", "query": query, "expected_type": expected_conn_type}),
            ) {
                if response["ok"].as_bool() == Some(true) {
                    return Ok(response["connection_id"].as_str().unwrap_or("").into());
                }
                if response["candidates"].is_array() {
                    return Err(format!(
                        "连接 '{}' 存在歧义，请选择完整组路径: {}",
                        query, response["candidates"]
                    ));
                }
            }
        }
        resolve_connection_id(&self.app, query, expected_conn_type)
    }

    /// Resolve a connection name/group-path to a fully decrypted
    /// ConnectionConfig by asking the GUI to decrypt it. This replaces the
    /// old find_connection + resolve_secrets combo (which needed the DEK).
    /// The MCP server no longer holds the DEK — the GUI does (user unlocked).
    fn resolve_via_gui(
        &self,
        query: &str,
        expected_conn_type: Option<&str>,
    ) -> Result<ConnectionConfig, String> {
        let conn_id = self.find_connection_id(query, expected_conn_type)?;
        get_config_from_gui(&conn_id)
    }

    /// Resolve a connection for the SFTP tools, accepting either conn_type.
    ///
    /// The sftp subsystem rides on an SSH connection, so an `ssh`-typed
    /// connection is fully capable of serving `sftp_*` — requiring the user to
    /// keep two duplicate connection rows for one host is pure friction
    /// (P2-3). Try `sftp` first (an explicitly sftp-typed connection wins when
    /// both exist), then fall back to `ssh`; if neither matches, surface the
    /// original sftp-typed error so the message still names what was expected.
    fn resolve_via_gui_sftp(&self, query: &str) -> Result<ConnectionConfig, String> {
        match self.resolve_via_gui(query, Some("sftp")) {
            Ok(c) => Ok(c),
            Err(e) => match self.resolve_via_gui(query, Some("ssh")) {
                Ok(c) => Ok(c),
                Err(_) => Err(e),
            },
        }
    }
}

/// Format an "ambiguous match" error that tells the AI exactly which
/// connections collided so it can surface them to the user.
fn ambiguous_error(
    query: &str,
    expected_conn_type: Option<&str>,
    candidates: &[&ConnectionConfig],
) -> String {
    let list: Vec<String> = candidates
        .iter()
        .map(|c| {
            format!(
                "{} (type={}, group={}, user={})",
                c.name, c.conn_type, c.group_path, c.username
            )
        })
        .collect();
    format!(
        "连接 '{}'{} 匹配到 {} 条，请让用户明确指定其中一条：\n{}",
        query,
        expected_conn_type
            .map(|t| format!("（{} 类型）", t))
            .unwrap_or_default(),
        candidates.len(),
        list.join("\n")
    )
}

// ============ Tool dispatch ============

/// Strip terminal escape sequences from remote output before it reaches the
/// AI. The GUI path captures a real PTY, so stdout carries the shell's prompt,
/// window-title OSC, grep's SGR colors and OSC-8 hyperlinks. Those bytes are
/// meaningless to an agent (it cannot render them), inflate the payload, and
/// used to break callers whose JSON pipeline chokes on raw ESC bytes.
///
/// Covers: CSI (`ESC [ ... final`), OSC (`ESC ] ... BEL|ESC \`), and short
/// `ESC <one byte>` sequences. Tab/newline/CR are preserved (they carry
/// structure a human reading the transcript still wants).
fn gui_connection_revision(_state: &McpState) -> Option<u64> {
    let ep = read_gui_ipc_endpoint()?;
    ipc_request(&ep, json!({"action": "health_info"}))?["connection_revision"].as_u64()
}

fn connection_cache_valid(state: &McpState) -> bool {
    let Ok(cache) = state.connection_cache.lock() else {
        return false;
    };
    cache
        .as_ref()
        .map(|(at, revision, _)| {
            at.elapsed().as_secs() < 5 && gui_connection_revision(state) == Some(*revision)
        })
        .unwrap_or(false)
}

fn cached_connections(state: &McpState, refresh: bool) -> Result<Vec<Value>, String> {
    if !refresh && connection_cache_valid(state) {
        return Ok(state
            .connection_cache
            .lock()
            .map_err(|e| e.to_string())?
            .as_ref()
            .unwrap()
            .2
            .clone());
    }
    let ep = read_gui_ipc_endpoint().ok_or("GUI 未运行")?;
    let response =
        ipc_request(&ep, json!({"action": "connection_list"})).ok_or("无法读取 GUI 连接列表")?;
    if response["ok"].as_bool() != Some(true) {
        return Err(response["error"]
            .as_str()
            .unwrap_or("连接列表查询失败")
            .into());
    }
    let items = response["connections"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let revision = response["connection_revision"].as_u64().unwrap_or(0);
    *state.connection_cache.lock().map_err(|e| e.to_string())? =
        Some((std::time::Instant::now(), revision, items.clone()));
    Ok(items)
}

fn register_durable_task(
    state: &McpState,
    task_id: &str,
    kind: &str,
    connection: &str,
    connection_id: Option<String>,
    phase: &str,
) -> Result<(), String> {
    let mut record = mcp_tasks::TaskRecord::new(task_id.into(), kind, connection.into(), phase);
    record.connection_id = connection_id;
    record.status = mcp_tasks::TaskStatus::Confirming;
    state.task_store.put(record)?;
    state.task_store.ensure_output_dir(task_id)?;
    Ok(())
}

fn durable_output(state: &McpState, task_id: &str, stderr: bool, bytes: &[u8]) {
    if let Err(e) = state.task_store.append_output(task_id, stderr, bytes) {
        log_err(&format!("任务输出落盘失败 [{}]: {}", task_id, e));
    }
}

fn notify_task(state: &McpState, record: &mcp_tasks::TaskRecord) {
    let Some(writer) = &state.notify else { return };
    let notification = json!({
        "jsonrpc": "2.0", "method": "notifications/message",
        "params": { "level": "info", "logger": "myshell.task",
            "data": { "task_id": record.task_id, "connection": record.connection,
                "connection_id": record.connection_id, "status": record.status,
                "phase": record.phase, "output_file": state.task_store.output_file(&record.task_id),
                "error": record.error } }
    });
    write_out(writer, &notification);
}

fn watch_task_notifications(state: Arc<McpState>) {
    let mut notified = std::collections::HashSet::new();
    if let Ok(entries) = std::fs::read_dir(state.task_store.root()) {
        for entry in entries.flatten() {
            if let Some(id) = entry.file_name().to_str() {
                if let Ok(record) = state.task_store.get(id) {
                    if record.status.is_terminal() {
                        notified.insert(id.to_string());
                    }
                }
            }
        }
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if let Ok(entries) = std::fs::read_dir(state.task_store.root()) {
                for entry in entries.flatten() {
                    let file_name = entry.file_name();
                    let Some(id) = file_name.to_str() else {
                        continue;
                    };
                    if notified.contains(id) {
                        continue;
                    }
                    if let Ok(record) = state.task_store.get(id) {
                        if record.status.is_terminal() {
                            notify_task(&state, &record);
                            notified.insert(id.to_string());
                        }
                    }
                }
            }
        }
    });
}

fn finish_durable_task(
    state: &McpState,
    task_id: &str,
    status: mcp_tasks::TaskStatus,
    result: Value,
    error: Option<String>,
    remote_running: bool,
) {
    let record = state.task_store.patch(task_id, |r| {
        r.status = status;
        r.phase = status.to_string();
        r.result = result;
        r.error = error;
        r.possible_remote_still_running = remote_running;
    });
    // The shared watcher emits completion notifications for both MCP- and
    // GUI-owned tasks, so this path only persists the terminal record.
    let _ = record;
}

fn available_bytes(path: &std::path::Path) -> Option<u64> {
    fs2::available_space(path).ok()
}

fn fs2_available_bytes(path: &std::path::Path) -> Option<u64> {
    available_bytes(path)
}

fn task_status_payload(
    state: &McpState,
    task_id: &str,
    cursor: Option<&str>,
) -> Result<Value, String> {
    let record = state.task_store.get(task_id)?;
    let mut payload = state.task_store.public_json_from(&record, cursor)?;
    if let Some(stdout) = payload["stdout"].as_str() {
        payload["stdout"] = json!(strip_ansi(stdout));
    }
    if let Some(stderr) = payload["stderr"].as_str() {
        payload["stderr"] = json!(strip_ansi(stderr));
    }
    if let Some(result) = payload["result"].as_object_mut() {
        if let Some(stdout) = result.get("stdout").and_then(Value::as_str) {
            result.insert("stdout".into(), json!(strip_ansi(stdout)));
        }
        if let Some(stderr) = result.get("stderr").and_then(Value::as_str) {
            result.insert("stderr".into(), json!(strip_ansi(stderr)));
        }
    }
    payload["content"] = json!([{ "type": "text", "text": format!(
        "任务 [{}]：{}\n状态：{}（{}）\n完整输出：{}",
        task_id, record.connection, record.status, record.phase, state.task_store.output_file(task_id)
    )}]);
    Ok(payload)
}

fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            // ESC [ ... final byte in 0x40..=0x7E
            if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                i += 1; // consume the final byte
                continue;
            }
            // ESC ] ... BEL or ESC \
            if i + 1 < bytes.len() && bytes[i + 1] == b']' {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            // Any other ESC: drop the escape plus the following byte.
            i += 2;
            continue;
        }
        // Walk one UTF-8 char so multibyte text (中文) survives intact.
        let ch_len = utf8_len(bytes[i]);
        let end = (i + ch_len).min(bytes.len());
        out.push_str(&input[i..end]);
        i = end;
    }
    out
}

/// Byte length of the UTF-8 char starting with `b` (1 on malformed input).
fn utf8_len(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b >> 5 == 0b110 {
        2
    } else if b >> 4 == 0b1110 {
        3
    } else if b >> 3 == 0b11110 {
        4
    } else {
        1
    }
}

/// Decode a base64-encoded command. Callers that generate JSON
/// programmatically can send `command_b64` instead of `command` — base64
/// contains none of `"` `'` `\` `$` `` ` `` so the entire class of
/// escaping failures (an unescaped quote or backslash silently truncating the
/// JSON string) disappears at the source.
fn decode_command_b64(raw: &str) -> Result<String, String> {
    use base64::Engine as _;
    let cleaned: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .map_err(|e| {
            format!(
                "command_b64 不是合法 base64（原始内容无引号/反斜杠，无需转义）: {}",
                e
            )
        })?;
    String::from_utf8(bytes).map_err(|e| format!("command_b64 解码结果不是合法 UTF-8: {}", e))
}

/// Which transport an `ssh_exec` / `ssh_run` command runs on.
///
/// `Gui` is the historical default (a visible MyShell terminal tab, PTY, the
/// user watches). `Pipe` is the direct SSH exec channel — `channel.exec()`,
/// exactly `ssh host 'cmd'`: no PTY, no shell state, no line editor to
/// misinterpret a bulk write. Callers that hit character corruption on the
/// gui path (P0-1) ask for this explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecChannel {
    Gui,
    Pipe,
}

/// Read `exec_channel` from the tool args. Absent or unrecognized → `Gui`
/// (the default must not change behavior for existing callers); only the
/// literal "pipe" selects the direct channel.
fn resolve_exec_channel(args: &Value) -> ExecChannel {
    match args["exec_channel"].as_str() {
        Some("pipe") => ExecChannel::Pipe,
        _ => ExecChannel::Gui,
    }
}

/// Which channel actually ran this command, as a machine-readable string.
///
/// Three outcomes must stay distinguishable, because "why didn't I see this in
/// a terminal tab?" is otherwise unanswerable:
///   - `exec_channel`     — the caller explicitly asked for `pipe`.
///   - `headless_fallback`— the caller asked for `gui`, the GUI side failed,
///                          and we silently ran it headless. The user saw
///                          nothing; this is the case that used to be reported
///                          as a plain `headless` run.
///   - `headless`         — no GUI path was applicable at all.
fn executed_in_label(channel: ExecChannel, gui_fell_back: bool) -> &'static str {
    if channel == ExecChannel::Pipe {
        "exec_channel"
    } else if gui_fell_back {
        "headless_fallback"
    } else {
        "headless"
    }
}

/// Whether an exit code means "terminated by a signal" rather than "ran to
/// completion". POSIX shells report `128 + signum`; Ctrl-C is 128+SIGINT(2)=130.
///
/// This is a heuristic, and deliberately so: the SSH exec channel carries one
/// u32 status word with no signal field, so "the process died on SIGKILL" and
/// "the program itself called exit(137)" are indistinguishable at the
/// protocol level. What the caller needs is not certainty but a WARNING that
/// 130 is the classic interrupted shape — so an empty stdout with exit 130
/// is never mistaken for a clean no-output success.
fn exit_code_is_signal(code: u32) -> bool {
    matches!(code, 128..=159)
}

/// JSON value for the `interrupted` field of a result: true only when the
/// exit code has the `128 + signal` shape. Emitted on both the exec paths so
/// `ssh_exec` and `ssh_status` render the same way.
fn interrupted_json(code: u32) -> Value {
    json!(exit_code_is_signal(code))
}

/// Resolve the command argument, accepting either `command` or `command_b64`.
///
/// The base64 form exists because agents that build tool arguments by string
/// interpolation keep mutilating shell commands: every quote, backslash,
/// `$` or regex brace inside the JSON string is a chance to produce invalid
/// JSON, and the resulting parse error names neither the field nor the offset.
fn resolve_command_arg(args: &Value) -> Result<String, String> {
    if let Some(b64) = args["command_b64"].as_str() {
        if !b64.trim().is_empty() {
            return decode_command_b64(b64);
        }
    }
    if let Some(cmd) = args["command"].as_str() {
        return Ok(cmd.to_string());
    }
    Err("缺少 command 参数（或改用 command_b64，base64 编码，免转义）".to_string())
}

/// Machine-readable failure class, so a caller can branch without regex-ing
/// Chinese prose. Every tool error carries one of these.
mod error_kind {
    /// Remote/relay refused for lack of privilege (sudo, polkit, dmesg).
    pub const PERMISSION_DENIED: &str = "permission_denied";
    /// The human clicked Cancel / Deny on a confirmation dialog.
    pub const USER_DENIED: &str = "user_denied";
    /// Our own deadline elapsed; the remote may still be running it.
    pub const TIMEOUT: &str = "timeout";
    /// The connection's single-exec slot is occupied by an earlier command.
    pub const BUSY: &str = "busy";
    /// SSH session dropped, or reconnected but the channel was gone.
    pub const CONNECTION_LOST: &str = "connection_lost";
    /// Could not reach/authenticate the host at all.
    pub const CONNECT_FAILED: &str = "connect_failed";
    /// The vault is locked / not initialised (user action required).
    pub const VAULT_LOCKED: &str = "vault_locked";
    /// Bad arguments (missing field, malformed base64, unknown tool).
    pub const BAD_REQUEST: &str = "bad_request";
    /// Remote path/file missing.
    pub const NOT_FOUND: &str = "not_found";
    /// Anything else.
    pub const INTERNAL: &str = "internal";
}

/// Classify a free-text failure message into an `error_kind`.
///
/// The MCP protocol has no error-code slot in a tool result, and every
/// meaningful failure in this codebase flows through `Err(String)`. Rather
/// than re-plumb hundreds of `?` sites into a typed enum, we map the message
/// once, at the boundary where the result is rendered. Order matters: the
/// more specific patterns are tested first.
fn classify_error(msg: &str) -> &'static str {
    let m = msg;
    if m.contains("用户已拒绝") || m.contains("用户取消") || m.contains("用户通过 ssh_cancel")
    {
        return error_kind::USER_DENIED;
    }
    if m.contains("保险库未解锁") || m.contains("保险库尚未初始化") {
        return error_kind::VAULT_LOCKED;
    }
    if m.contains("Permission denied")
        || m.contains("permission denied")
        || m.contains("Authorization failed")
        || m.contains("polkit")
        || m.contains("Operation not permitted")
        || m.contains("拒绝访问")
    {
        return error_kind::PERMISSION_DENIED;
    }
    if m.contains("上一条命令仍在该服务器") || m.contains("一次只能跑一条命令")
    {
        return error_kind::BUSY;
    }
    if m.contains("超时") || m.contains("timeout") || m.contains("timed out") {
        return error_kind::TIMEOUT;
    }
    if m.contains("会话已断开")
        || m.contains("重连")
        || m.contains("Session command channel closed")
    {
        return error_kind::CONNECTION_LOST;
    }
    if m.contains("连接失败") || m.contains("连接超时") || m.contains("dial") || m.contains("握手")
    {
        return error_kind::CONNECT_FAILED;
    }
    if m.contains("缺少")
        || m.contains("不存在或已过期")
        || m.contains("未知工具")
        || m.contains("不是合法")
    {
        return error_kind::BAD_REQUEST;
    }
    if m.contains("No such file") || m.contains("not found") || m.contains("不存在") {
        return error_kind::NOT_FOUND;
    }
    error_kind::INTERNAL
}

/// Wrap a tool failure as an MCP tool result carrying a machine-readable
/// `error_kind` plus a `hint` telling the caller what to try next.
fn tool_error(kind_override: Option<&str>, msg: String) -> Value {
    let kind = kind_override.unwrap_or_else(|| classify_error(&msg));
    let hint = match kind {
        error_kind::PERMISSION_DENIED => {
            "远端拒绝了该操作（权限/策略原因，不是确认弹窗被取消）。可尝试 `sudo -n <命令>`（非交互式，失败会立刻返回而不是卡住），或换一个有权限的连接。"
        }
        error_kind::USER_DENIED => {
            "用户明确拒绝了该操作，属硬性停止：不要重试、不要换路径绕过，输出当前任务进展后等待用户决定。"
        }
        error_kind::TIMEOUT => {
            "命令可能仍在远端运行。用 `ssh_run` + `ssh_status` 轮询（可 `ssh_cancel` 取消），或在命令里重定向到日志并轮询该文件。"
        }
        error_kind::BUSY => {
            "该连接的终端正被上一条命令占用。等待上面提示的秒数后重试，或改用 `ssh_run`（异步，不受此锁限制）。"
        }
        error_kind::CONNECTION_LOST => {
            "会话已断开。重试一次通常会自动重连；仍失败则调 `test_connection` 确认可达性。"
        }
        error_kind::CONNECT_FAILED => {
            "建议先调 `test_connection` 确认该连接可达（它只做 TCP+握手+认证，不执行任何命令）。"
        }
        error_kind::VAULT_LOCKED => {
            "请在 MyShell 窗口中输入主密码解锁保险库，然后重试同一工具（不要改用其他工具）。"
        }
        error_kind::BAD_REQUEST => {
            "检查参数名与取值；命令若含大量引号/反斜杠，改用 `command_b64`（base64，免转义）。"
        }
        error_kind::NOT_FOUND => "确认远端路径拼写；可用 `sftp_list` 查看目录实际内容。",
        _ => "可查看 MyShell 的 MCP 错误日志（`mcp-error-<日期>.log`）获取完整上下文。",
    };
    json!({
        "content": [{ "type": "text", "text": format!("错误: {}", msg) }],
        "isError": true,
        "error_kind": kind,
        "hint": hint,
    })
}

async fn call_tool(
    state: &Arc<McpState>,
    name: &str,
    args: &Value,
    request_id: Option<&str>,
) -> Result<Value, String> {
    // ── Vault-unlock gate (applies to EVERY tool except task
    // status/cancel) ────────────────────────────────────────────────────
    // Every tool requires the GUI vault to be unlocked — INCLUDING
    // list_connections: without the master password the AI must not even
    // learn WHICH servers exist (connection names/groups are metadata worth
    // protecting too). The gate:
    //   - auto-launches the GUI when it isn't running;
    //   - when locked: focuses the GUI's password gate, then parks up to 20s
    //     IN-CALL waiting for the user to unlock (阶段 198) — unlock makes
    //     this very call proceed; only the expiry returns vault_locked.
    // The three exemptions (ssh_status / ssh_cancel / zmodem_status) never
    // touch credentials and must stay reachable so the AI can observe and
    // clean up tasks that failed ON this very gate.
    match name {
        // `vault_status` joins the exemptions deliberately: the AI needs a
        // way to check the vault state WITHOUT triggering the gate — gating
        // it would make the state unqueryable exactly while locked. With the
        // in-call wait it is a FALLBACK poll (not the first response): use it
        // only when a gated tool failed with vault_locked AND the retry fails
        // the same way. It returns booleans only, never credentials or
        // connection metadata.
        "ssh_status" | "ssh_wait" | "ssh_cancel" | "zmodem_status" | "vault_status"
        | "mcp_health" => {}
        _ => {
            // spawn_blocking: the gate parks on std::thread::sleep for up to
            // 20s (vault-unlock wait) and up to ~27s more in launch paths —
            // blocking a tokio worker for that long stalls other async tasks
            // (ssh_run progress, zmodem transfers) whenever several gated
            // calls park at once.
            let gate = tokio::task::spawn_blocking(ensure_vault_ready)
                .await
                .unwrap_or_else(|e| {
                    Err(VaultGateError::GuiUnavailable(format!(
                        "门禁探测任务失败: {e}"
                    )))
                });
            if let Err(e) = gate {
                // Structured so the caller can branch on `vault_state` and knows
                // retrying the SAME tool after unlocking is the expected move,
                // instead of blind-retrying or switching tools.
                return Ok(json!({
                    "content": [{ "type": "text", "text": format!("错误: {}", e.message()) }],
                    "isError": true,
                    "error_kind": error_kind::VAULT_LOCKED,
                    "vault_state": e.state(),
                    "hint": format!(
                        "{} 解锁后请重试【同一个工具】—— 不要改用其他工具、也不要反复盲调。可先用 `vault_status` 查询状态（{}）。",
                        match e.state() {
                            "locked" => "请在 MyShell 窗口中输入主密码解锁保险库。",
                            "not_initialized" => "请在 MyShell 中设置主密码完成初始化。",
                            "gui_unavailable" => "请先手动打开 MyShell 桌面应用。",
                            _ => "请确认 MyShell 桌面应用正在运行。",
                        },
                        e.state()
                    ),
                }));
            }
        }
    }

    match name {
        "vault_status" => {
            // Read-only state probe for the unlock handshake. Exempt from the
            // gate above (it can never succeed while locked, so gating it would
            // be self-defeating), and it deliberately exposes ONLY two booleans
            // — never connection names, hosts, or anything else gated behind
            // the master password.
            let probe = ensure_gui_running();
            let (gui_up, initialized, unlocked) = match probe {
                Err(_) => (false, false, false),
                Ok(ep) => {
                    let mut st = None;
                    for _ in 0..3 {
                        if let Some(s) = query_gui_vault_status(&ep) {
                            st = Some(s);
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    }
                    match st {
                        Some((i, u)) => (true, i, u),
                        None => (true, false, false),
                    }
                }
            };
            let state = if !gui_up {
                "gui_unavailable"
            } else if !initialized {
                "not_initialized"
            } else if !unlocked {
                "locked"
            } else {
                "unlocked"
            };
            let next = match state {
                "locked" => "请用户在 MyShell 窗口输入主密码解锁，然后重试原工具。",
                "not_initialized" => "请用户在 MyShell 中完成主密码初始化。",
                "gui_unavailable" => "请先打开 MyShell 桌面应用。",
                _ => "保险库已解锁，可直接执行原工具。",
            };
            Ok(json!({
                "content": [{ "type": "text", "text": format!("vault_status = {}；{}", state, next) }],
                "vault_state": state,
                "gui_running": gui_up,
                "initialized": initialized,
                "unlocked": unlocked,
                "hint": "门禁工具会先就地等待解锁（最长 20 秒）；只有工具已返回 vault_locked 后才需要本工具兜底轮询 —— 每 5 秒一次、约 2 分钟上限，期间不要反复重试原工具（会重复弹确认窗）。",
            }))
        }

        "mcp_health" => {
            // Pre-flight probe of the whole tool path. Deliberately mirrors the
            // vault_status discovery sequence (so both tools agree on what
            // "the GUI is up" means) and then adds the two facts a multi-step
            // task actually dies on: the attachment directory (screenshot +
            // batch output land there) and where the logs are.
            //
            // Exempt from the gate above for the same reason vault_status is:
            // a probe that requires an unlocked vault cannot report a locked
            // vault. It exposes no connection metadata.
            let health_started = std::time::Instant::now();
            let probe = ensure_gui_running();
            let gui_connect_ms = health_started.elapsed().as_millis() as u64;
            let mut gui_info = Value::Null;
            let mut health_ep = None;
            let (gui_up, ipc_responsive, initialized, unlocked) = match probe {
                Err(_) => (false, false, false, false),
                Ok(ep) => {
                    health_ep = Some(ep.clone());
                    let mut st = None;
                    for _ in 0..3 {
                        if let Some(s) = query_gui_vault_status(&ep) {
                            st = Some(s);
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    }
                    match st {
                        Some((i, u)) => (true, true, i, u),
                        // Process alive, port file present, but nothing answers
                        // IPC — a wedged GUI. gui_running stays true so the
                        // caller knows NOT to spawn a second instance.
                        None => (true, false, false, false),
                    }
                }
            };
            let state = if !gui_up {
                "gui_unavailable"
            } else if !ipc_responsive {
                "ipc_unresponsive"
            } else if !initialized {
                "not_initialized"
            } else if !unlocked {
                "locked"
            } else {
                "unlocked"
            };
            if let Some(ep) = health_ep.as_ref() {
                if let Some(info) = ipc_request(ep, json!({"action": "health_info"})) {
                    gui_info = info;
                }
            }
            let attachment_started = std::time::Instant::now();
            // Attachment dir: read the same marker file the GUI writes
            // (main.rs attachment_dir_setting_path). Reading the file directly
            // avoids a Tauri command round-trip that would need the GUI awake
            // for something that is pure local disk state.
            let (attach_configured, attach_dir) = match mcp_attachment_dir_setting_path() {
                Some(p) => match std::fs::read_to_string(&p) {
                    Ok(raw) if !raw.trim().is_empty() => (true, Some(raw.trim().to_string())),
                    _ => (false, None),
                },
                None => (false, None),
            };
            let attachment_ms = attachment_started.elapsed().as_millis() as u64;
            let gui_version = gui_info["gui_version"].as_str().unwrap_or("unknown");
            let versions_match =
                gui_info["gui_version"].as_str() == Some(env!("CARGO_PKG_VERSION"));
            let error_log = std::path::PathBuf::from(log_dir_display())
                .join(format!("mcp-error-{}.log", log_day()));
            let ready = state == "unlocked" && attach_configured && versions_match;
            let diagnostic_summary = format!(
                "MCP={} GUI={} match={} vault={} ipc={} mcp_log={} error_log={}",
                env!("CARGO_PKG_VERSION"),
                gui_version,
                versions_match,
                state,
                ipc_responsive,
                log_dir_display(),
                error_log.display()
            );
            let next_action = if !versions_match {
                "GUI 与 MCP 版本不匹配，请更新到同一版本后重试。".to_string()
            } else {
                match state {
                "unlocked" if attach_configured => {
                    "保险库已解锁、附件目录已配置，可以直接执行任务。"
                }
                "unlocked" => {
                    "保险库已解锁，但附件目录未配置 —— screenshot_terminal 与 ssh_exec_many 会失败。请在 MyShell「设置 → MCP 支持」中配置附件目录；若本次任务不截图、不落盘，可继续。"
                }
                "locked" => {
                    "保险库未解锁：请在 MyShell 窗口输入主密码，然后重试原工具（门禁会就地等待 20 秒）。"
                }
                "not_initialized" => "请用户在 MyShell 中完成主密码初始化。",
                "ipc_unresponsive" => {
                    "MyShell GUI 进程在但 IPC 无响应（可能已挂起）。请让用户在任务管理器检查 myshell.exe，必要时重启 MyShell —— 不要启动第二个实例。"
                }
                _ => "请先打开 MyShell 桌面应用（工具会自动尝试启动它）。",
            }.to_string()
            };
            let text = format!(
                "mcp_health：GUI={} IPC={} 保险库={} 附件目录={} MCP={} GUI={}\n{}",
                if gui_up { "运行中" } else { "未运行" },
                if ipc_responsive {
                    "正常"
                } else {
                    "无响应"
                },
                state,
                if attach_configured {
                    "已配置"
                } else {
                    "未配置"
                },
                env!("CARGO_PKG_VERSION"),
                gui_version,
                next_action
            );
            let mut health_payload = json!({
                "content": [{ "type": "text", "text": text }],
                "gui_running": gui_up, "ipc_responsive": ipc_responsive,
                "vault_state": state, "initialized": initialized, "unlocked": unlocked,
                "attachment_dir_configured": attach_configured, "attachment_dir": attach_dir,
                "mcp_version": env!("CARGO_PKG_VERSION"), "gui_version": gui_version,
                "versions_match": versions_match, "mcp_log_dir": log_dir_display(),
                "error_log_path": error_log.to_string_lossy(), "diagnostic_summary": diagnostic_summary,
                "ready": ready, "next_action": next_action,
            });
            if args["detailed"].as_bool() == Some(true) {
                health_payload["detailed"] = json!(true);
                health_payload["stage_timings_ms"] = json!({"gui_connect": gui_connect_ms, "ipc": health_started.elapsed().as_millis() as u64, "attachment": attachment_ms});
                health_payload["gui_capabilities"] = gui_info["capabilities"].clone();
                health_payload["connection_revision"] = gui_info["connection_revision"].clone();
            }
            Ok(health_payload)
        }

        "list_connections" => {
            // SECURITY: the vault gate at the top of call_tool has already
            // verified the GUI is running and the vault is unlocked — without
            // it, the AI must not even see which servers exist. The output is
            // still kept minimal: only name/conn_type/group_path. Host, port,
            // username and passwords are NEVER returned to the AI.
            let cached = cached_connections(state, args["refresh"].as_bool() == Some(true))?;
            let items: Vec<Value> = cached.iter().map(|c| {
                json!({"name": c["name"], "conn_type": c["conn_type"], "group_path": c["group_path"]})
            }).collect();
            Ok(
                json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(&items).unwrap() }], "cache_hit": !args["refresh"].as_bool().unwrap_or(false) && connection_cache_valid(state) }),
            )
        }

        "ssh_exec" => {
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            let command = resolve_command_arg(args)?;
            let command = command.as_str();
            // Default 60s (up from 30s) — gives 2x headroom for typical ops
            // (apt update, system health checks, log scans) without forcing
            // every AI call to override. For genuinely long tasks (>5min) use
            // the `ssh_run` tool (async + poll) instead of raising this.
            // Clamped to 1h max — anything longer should be `ssh_run`.
            let timeout = args["timeout"].as_u64().unwrap_or(60).clamp(1, 3600);

            // Execution channel: `gui` (default) shows the command in a visible
            // terminal tab; `pipe` runs it straight over the SSH exec channel
            // (no PTY, no shell state, no echo parsing). Explicitly requested
            // by callers that hit character corruption on the gui path
            // (P0-1) — the gui path reuses ONE interactive shell, so a bulk
            // write plus the sentinel line can interact badly with the
            // remote's line editor.
            let exec_channel = resolve_exec_channel(args);

            // Command confirmation: read the user's whitelist/blacklist rules
            // (regex) from the config file. Only commands that look dangerous
            // pop the OS confirmation dialog — read-only commands (ps, ls,
            // cat, grep, ...) run freely. See command_rules module for the
            // fail-safe decision order.
            let rules = load_command_rules();

            // ── show_in_gui path: run the command in a visible GUI tab ──
            // When enabled (default), the command is sent to a terminal tab in
            // the MyShell GUI so the user can watch it in real time. The output
            // is captured from the tab's PTY (via sentinel mechanism) and
            // returned to the AI — same result as the headless path, but the
            // user sees everything.
            //
            // GUI-attempted flag: if the GUI path was attempted AND the GUI was
            // reachable (i.e. the confirmation dialog was shown or could have
            // been shown), we must NOT fall back to headless + re-confirm for
            // dangerous commands — that would pop a SECOND confirmation (the OS
            // MessageBoxW) on top of the GUI's React dialog, forcing the user
            // to click twice. So when gui_attempted && needs_confirmation, we
            // return the error directly instead of falling through.
            //
            // exec_channel=pipe skips this block entirely: the caller asked for
            // the direct channel, so neither the rules' show_in_gui default nor
            // a GUI failure may pull the command back into the PTY.
            //
            // 降级留痕：GUI 路径失败后本函数会落到无头执行（用户看不到任何
            // 东西）。这个变量把失败原因带到最终结果里，让调用方知道「这条
            // 命令其实没在终端里跑」。此前降级只写日志，结果里只有一句
            // executed_in:"headless"，与「本来就要无头」完全无法区分 —— 用户
            // 看到的就是「没有新标签页、也没有输出」。
            let mut gui_fallback_reason: Option<String> = None;
            if exec_channel == ExecChannel::Gui && rules.show_in_gui {
                match exec_in_gui_tracked(conn_name, command, timeout, &state, None, 3600, 0).await
                {
                    Ok(result_json) => return Ok(result_json),
                    Err(e) => {
                        gui_fallback_reason = Some(e.message.clone());
                        // A session grant means NO dialog is shown on either path
                        // (GUI skips it, headless short-circuits), so the
                        // double-popup concern below does not apply — treat the
                        // command as no-confirm and let the headless fallback run.
                        let needs_confirm = !session_allowed()
                            && command_rules::command_needs_confirmation(command, &rules);
                        // Whether the GUI was actually reachable comes from
                        // the error TYPE now, not from matching its text.
                        let gui_attempted = e.gui_reachable;

                        // P1-15: the command may ALREADY have run in the visible
                        // tab — the GUI writes it to the PTY first and only then
                        // reports a hard timeout / lost sentinel / IPC teardown.
                        // Falling back to headless would run the SAME command a
                        // second time on a fresh SSH session, invisibly to the
                        // user. Surface the original error instead.
                        if e.command_sent {
                            log_err(&format!(
                                "GUI 已把命令送入终端后才报错（耗时 {}ms），不再无头重跑（避免同一命令执行两次）: {}",
                                e.elapsed_ms, e.message
                            ));
                            return Err(format!(
                                "{}（命令已发送到远端终端，耗时约 {} 秒；它可能仍在运行，请先确认再决定是否重试）",
                                e.message,
                                e.elapsed_ms / 1000
                            ));
                        }

                        if gui_attempted && needs_confirm {
                            // GUI was reachable but the exec failed (user didn't
                            // confirm in time, cancelled, or a session error).
                            // Don't fall through to headless — that would pop a
                            // second confirmation dialog. Surface the error.
                            log_err(&format!(
                                "show_in_gui 失败且命令需确认（耗时 {}ms），不再回退 headless（避免重复弹窗）: {}",
                                e.elapsed_ms, e.message
                            ));
                            return Err(format!(
                                "{}（未在 {} 秒内完成；命令已发送到远端：{}）",
                                e.message,
                                e.elapsed_ms / 1000,
                                if e.command_sent { "是" } else { "否" }
                            ));
                        }
                        // Either the GUI was unreachable (legitimate fallback)
                        // or the command doesn't need confirmation (headless
                        // won't pop anything). Fall through.
                        log(&format!(
                            "show_in_gui 失败（耗时 {}ms），回退到静默模式: {}",
                            e.elapsed_ms, e.message
                        ));
                    }
                }
            }

            // ── Confirmation check (headless path) ──
            if command_rules::command_needs_confirmation(command, &rules) {
                let detail = format!(
                    "在服务器 [{}] 执行命令: {}{}",
                    conn_name,
                    command,
                    danger_reasons_text(command)
                );
                if !confirm_or_session_allowed("ssh_exec（远程命令执行）", &detail) {
                    return Ok(
                        json!({ "content": [{ "type": "text", "text": denied_by_user_text("ssh_exec", &detail) }], "isError": true }),
                    );
                }
            } else {
                log(&format!("ssh_exec 免确认（白名单/非危险）: {}", command));
            }

            let started = std::time::Instant::now();
            let config = state.resolve_via_gui(conn_name, Some("ssh"))?;

            let handle = ssh::dial_and_authenticate(&state.app, &config, false).await?;
            let mut channel = handle
                .channel_open_session()
                .await
                .map_err(|e| format!("打开通道失败: {}", e))?;
            channel
                .exec(true, command)
                .await
                .map_err(|e| format!("exec 失败: {}", e))?;
            let exec_task_id = unique_task_id("exec");
            register_durable_task(
                state,
                &exec_task_id,
                "exec",
                conn_name,
                Some(config.id.clone()),
                "running",
            )?;

            // Per-stream output cap — declared outside the collect block so the
            // `truncated` flag below can compare against it.
            let max_output = ssh_max_output_bytes();
            let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
            state
                .exec_controls
                .lock()
                .map_err(|e| e.to_string())?
                .insert(exec_task_id.clone(), ExecControl { cancel_tx });
            let bg_state = Arc::clone(state);
            let bg_task_id = exec_task_id.clone();
            tokio::spawn(async move {
                use russh::ChannelMsg;
                let mut stdout: Vec<u8> = Vec::new();
                let mut stderr: Vec<u8> = Vec::new();
                let mut exit_code: Option<u32> = None;
                let mut truncated = false;
                let mut cancelled = false;
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel_rx.changed() => { if *cancel_rx.borrow() { cancelled = true; break; } }
                        msg = channel.wait() => match msg {
                            Some(ChannelMsg::Data { ref data }) => {
                                durable_output(&bg_state, &bg_task_id, false, data);
                                if stdout.len() < max_output {
                                    let room = max_output - stdout.len();
                                    stdout.extend_from_slice(&data[..data.len().min(room)]);
                                    if data.len() > room { truncated = true; }
                                } else { truncated = true; }
                            }
                            Some(ChannelMsg::ExtendedData { ref data, ext: 1 }) => {
                                durable_output(&bg_state, &bg_task_id, true, data);
                                if stderr.len() < max_output {
                                    let room = max_output - stderr.len();
                                    stderr.extend_from_slice(&data[..data.len().min(room)]);
                                    if data.len() > room { truncated = true; }
                                } else { truncated = true; }
                            }
                            Some(ChannelMsg::ExitStatus { exit_status }) => exit_code = Some(exit_status),
                            Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                            Some(_) => {}
                        }
                    }
                }
                let _ = handle
                    .disconnect(russh::Disconnect::ByApplication, "done", "en")
                    .await;
                let (status, result, remote_running) = if cancelled {
                    (
                        mcp_tasks::TaskStatus::Cancelled,
                        json!({"exit_code": null, "delivered": true}),
                        true,
                    )
                } else if let Some(code) = exit_code {
                    (
                        if code == 0 {
                            mcp_tasks::TaskStatus::Succeeded
                        } else {
                            mcp_tasks::TaskStatus::Failed
                        },
                        json!({"exit_code": code, "interrupted": interrupted_json(code)}),
                        false,
                    )
                } else {
                    (
                        mcp_tasks::TaskStatus::Unknown,
                        json!({"exit_code": null, "delivered": true}),
                        true,
                    )
                };
                let _ = truncated;
                finish_durable_task(&bg_state, &bg_task_id, status, result, None, remote_running);
                bg_state
                    .exec_controls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&bg_task_id);
            });
            let record = tokio::task::spawn_blocking({
                let store = state.task_store.clone();
                let id = exec_task_id.clone();
                move || store.wait(&id, std::time::Duration::from_secs(timeout))
            })
            .await
            .map_err(|e| e.to_string())??;
            if !record.status.is_terminal() {
                let output =
                    state
                        .task_store
                        .read_output(&exec_task_id, None, ssh_max_output_bytes())?;
                let payload = json!({
                    "error": format!("本地等待超时（{}秒），任务仍在跟踪", timeout),
                    "error_kind": error_kind::TIMEOUT,
                    "hint": "用 ssh_status 查询该 task_id，必要时用 ssh_cancel 终止；查询前不要盲目重试。",
                    "task_id": exec_task_id, "output_file": state.task_store.output_file(&exec_task_id),
                    "stdout": output.stdout, "stderr": output.stderr, "truncated": output.truncated,
                    "total_bytes": output.total_bytes, "stdout_bytes": output.stdout_bytes, "stderr_bytes": output.stderr_bytes,
                    "next_cursor": output.next_cursor, "timed_out": true, "possible_remote_still_running": true,
                    "delivered": true, "command": command, "duration_ms": started.elapsed().as_millis() as u64,
                    "timeout_secs": timeout, "exit_code": serde_json::Value::Null,
                    "executed_in": executed_in_label(exec_channel, gui_fallback_reason.is_some()),
                    "gui_fallback_reason": gui_fallback_reason,
                });
                let _ = state
                    .task_store
                    .patch(&exec_task_id, |r| r.possible_remote_still_running = true);
                let mut response = payload;
                response["content"] = json!([{ "type": "text", "text": serde_json::to_string_pretty(&response).unwrap_or_default() }]);
                response["isError"] = json!(true);
                response["error_kind"] = json!(error_kind::TIMEOUT);
                return Ok(response);
            }
            let output =
                state
                    .task_store
                    .read_output(&exec_task_id, None, ssh_max_output_bytes())?;
            let stdout = strip_ansi(&output.stdout);
            let stderr = strip_ansi(&output.stderr);
            let code = record.result.get("exit_code").and_then(Value::as_u64);
            let truncated = output.truncated;
            let duration_ms = started.elapsed().as_millis() as u64;

            // A missing ExitStatus is NOT exit code 0. It means the channel
            // ended without one: the connection dropped, or the remote process
            // was terminated by a signal. `code.unwrap_or(0)` reported those —
            // along with whatever truncated stdout we managed to capture — as a
            // clean success, which is exactly how an AI ends up building on a
            // result that never happened.
            let Some(code) = code else {
                finish_durable_task(
                    state,
                    &exec_task_id,
                    mcp_tasks::TaskStatus::Unknown,
                    json!({"exit_code": null, "delivered": true}),
                    Some("远端未返回退出码".into()),
                    true,
                );
                let result = json!({
                    "error": "远端未返回退出码：连接中断或进程被信号终止，结果未知（不能视为成功）",
                    "error_kind": error_kind::CONNECTION_LOST,
                    "hint": "不要把这个结果当成成功。重试一次；仍失败则调 `test_connection` 确认连接状态。",
                    "exit_code": serde_json::Value::Null,
                    // Reaching this branch PROVES the exec request was written
                    // to the channel (both `channel_open_session` and `exec()`
                    // returned Ok above). What is unknown is whether the remote
                    // ran it to completion before the link died — so `delivered`
                    // is true and the outcome is genuinely undecidable. The
                    // caller must not treat this as "nothing happened".
                    "delivered": true,
                    "delivered_note": "exec 请求已写入 SSH 通道；远端是否执行完毕无法确认，重试前请先确认该命令是否幂等。",
                    "command": command,
                    "duration_ms": duration_ms,
                    "timed_out": false,
                    "truncated": truncated,
                    "stdout": stdout,
                    "stderr": stderr,
                    // 与成功路径同口径：降级到无头执行时如实标注，调用方才知道
                    // 这条命令没有出现在终端里。
                    "executed_in": executed_in_label(exec_channel, gui_fallback_reason.is_some()),
                    "gui_fallback_reason": gui_fallback_reason,
                });
                return Ok(json!({
                    "content": [{ "type": "text", "text": serde_json::to_string_pretty(&result).unwrap_or_default() }],
                    "isError": true,
                    "error_kind": error_kind::CONNECTION_LOST,
                    "exit_code": serde_json::Value::Null,
                }));
            };

            finish_durable_task(
                state,
                &exec_task_id,
                if code == 0 {
                    mcp_tasks::TaskStatus::Succeeded
                } else {
                    mcp_tasks::TaskStatus::Failed
                },
                json!({"exit_code": code}),
                None,
                false,
            );
            let result = json!({
                "task_id": exec_task_id,
                "output_file": state.task_store.output_file(&exec_task_id),
                "stdout_bytes": stdout.len(),
                "stderr_bytes": stderr.len(),
                "total_bytes": stdout.len() + stderr.len(),
                "exit_code": code,
                "stdout": stdout,
                "stderr": stderr,
                // The caller must be able to tell an exit code the SHELL
                // reported (which is the last pipeline stage's status, not the
                // whole command's verdict) from one the transport produced.
                "exit_code_source": "remote_process",
                // 130 = 128+SIGINT is the classic Ctrl-C shape; without this
                // flag an empty stdout + 130 is indistinguishable from a clean
                // no-output success (P2-4).
                "interrupted": interrupted_json(code as u32),
                // 三个来源必须能区分，否则「为什么没在终端里看到这条命令」无从
                // 判断：exec_channel = 调用方显式要求 pipe；headless_fallback =
                // 调用方要 gui、但 GUI 侧失败后降级（用户看不到任何东西）；
                // headless = 本来就没有可用的 GUI 路径。
                "executed_in": executed_in_label(exec_channel, gui_fallback_reason.is_some()),
                // 仅在降级时出现：告诉调用方「这条命令没有出现在终端里」以及
                // 为什么。AI 需要据此提醒用户，而不是让用户对着空白终端困惑。
                "gui_fallback_reason": gui_fallback_reason,
                "command": command,
                "duration_ms": duration_ms,
                "timed_out": false,
                "truncated": truncated,
            });
            Ok(json!({
                "content": [{ "type": "text", "text": serde_json::to_string_pretty(&result).unwrap_or_default() }],
                "exit_code": code,
                "duration_ms": duration_ms,
                "timed_out": false,
                "truncated": truncated,
            }))
        }

        "ssh_run" => {
            // Async start of a long-running command. Returns task_id immediately
            // (well under the client's call timeout) and a background task does
            // the dial + exec + collect. The AI polls `ssh_status` with the
            // task_id to follow progress. Output accumulation is bounded at 4MB
            // per stream; for tasks with more output, redirect to a file
            // server-side and sftp_download it.
            //
            // Reuses the TransferTask table (McpState.tasks) — same machinery
            // as zmodem_*. direction="exec" tells ssh_status how to render the
            // status text.
            let conn_name = args["connection"]
                .as_str()
                .ok_or("缺少 connection 参数")?
                .to_string();
            let command = resolve_command_arg(args)?;

            // GUI/vault pre-flight has already run at the top of call_tool
            // (auto-launch + fail-fast unlock check), so there is nothing
            // slow left to do here — the confirmation dialog is popped in
            // the BACKGROUND task below so the tool call returns instantly.
            let rules = load_command_rules();
            let needs_confirm = command_rules::command_needs_confirmation(&command, &rules);

            // Build a short description (full command can be very long; truncate).
            let cmd_preview: String = command.chars().take(60).collect();
            let cmd_preview = if command.chars().count() > 60 {
                format!("{}…", cmd_preview)
            } else {
                cmd_preview
            };
            let description = format!("[{}] {}", conn_name, cmd_preview);

            // Resolve the connection id NOW (plaintext lookup, no DEK) so the
            // bg task can address the per-connection GUI badge without a second
            // lookup, and so `ssh_cancel` can clear the badge even if the bg
            // task hasn't noticed the cancel yet. A name that doesn't resolve
            // yields None = no badge, which is fine.
            let conn_id = resolve_connection_id(&state.app, &conn_name, Some("ssh")).ok();

            // Register the task in Confirming phase. If the command doesn't
            // need confirmation, we still leave it in Confirming briefly (the
            // bg task flips to Connecting immediately) — keeping the model
            // consistent means the AI sees the same phases either way.
            let task_id = unique_task_id("ssh");
            register_durable_task(
                state,
                &task_id,
                if rules.show_in_gui {
                    "exec_gui"
                } else {
                    "exec"
                },
                &conn_name,
                conn_id.clone(),
                "confirming",
            )?;
            let max_runtime_secs = args["max_runtime_secs"]
                .as_u64()
                .unwrap_or(24 * 3600)
                .max(1);
            let idle_timeout_secs = args["idle_timeout_secs"].as_u64().unwrap_or(0);
            if rules.show_in_gui {
                let state = Arc::clone(state);
                let tid = task_id.clone();
                let bg_conn = conn_name.clone();
                let bg_command = command.clone();
                tokio::spawn(async move {
                    if let Err(e) = exec_in_gui_tracked(
                        &bg_conn,
                        &bg_command,
                        3600,
                        &state,
                        Some(&tid),
                        max_runtime_secs,
                        idle_timeout_secs,
                    )
                    .await
                    {
                        let message = e.message.clone();
                        finish_durable_task(
                            &state,
                            &tid,
                            mcp_tasks::TaskStatus::Failed,
                            Value::Null,
                            Some(message),
                            false,
                        );
                    }
                });
                return Ok(
                    json!({"task_id": task_id, "status": "started", "poll_with": "ssh_wait"}),
                );
            }
            // Cancel control plane: created here so the task_id is bound to
            // a cancel handle BEFORE the background task starts. If the user
            // hits `ssh_cancel` before the task gets to its select!, the
            // signal sits in the watch channel buffer and fires the moment
            // the loop starts polling it — no race window.
            let (cancel_tx, _cancel_rx_init) = tokio::sync::watch::channel(false);
            {
                let mut tasks = state.tasks.lock().map_err(|e| e.to_string())?;
                tasks.insert(
                    task_id.clone(),
                    TransferTask::with_conn_id("exec", description.clone(), conn_id, 0),
                );
                let mut controls = state.exec_controls.lock().map_err(|e| e.to_string())?;
                controls.insert(task_id.clone(), ExecControl { cancel_tx });
            }

            // Spawn the background driver. cancel_rx is created here (in the
            // spawning task, not in the bg task) so the bg task can move it
            // into its select! without any extra locking — watch::Sender is
            // cheap to clone, and the receiver stays valid for the bg task's
            // entire lifetime.
            let cancel_rx = {
                let controls = state
                    .exec_controls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                controls
                    .get(&task_id)
                    .expect("just inserted")
                    .cancel_tx
                    .subscribe()
            };
            let state = Arc::clone(state);
            let tid = task_id.clone();
            tokio::spawn(async move {
                run_ssh_exec_task(
                    &state,
                    &tid,
                    &conn_name,
                    &command,
                    needs_confirm,
                    max_runtime_secs,
                    idle_timeout_secs,
                    cancel_rx,
                )
                .await;
            });

            log(&format!("ssh_run [{}] 已启动: {}", task_id, cmd_preview));

            Ok(json!({
                "content": [{
                    "type": "text",
                    "text": format!(
                        "⏳ ssh_run 已启动（任务 {}）。\n命令：{}\n请用 ssh_status 查询进度（建议每 10-30 秒轮询一次）。如命令需要确认，会有系统弹窗；如不需要则自动开始。",
                        task_id, description
                    )
                }],
                "task_id": task_id,
                "status": "started",
                "poll_with": "ssh_status"
            }))
        }

        "ssh_exec_many" => {
            // Batch execution: the SAME command on N hosts, concurrently.
            //
            // Why this exists: the caller's per-tool-call budget is ~30s and a
            // 52-host sweep done as one `ssh_exec` per host costs 52 calls. The
            // workaround in the field was an external script with checkpointing
            // plus three files shuttled through the jump host — fragile, and it
            // lost all 52 detail files when a host rebooted mid-run.
            //
            // Two deliberate design choices:
            //   1. Per-host exec channel, NOT the gui terminal path. A batch has
            //      no single terminal to show it in, and reusing one persistent
            //      shell per host would serialize the whole batch behind the
            //      per-connection exec lock. `ssh host 'cmd'` semantics give
            //      real parallelism.
            //   2. ONE confirmation for the whole batch, listing every target.
            //      52 dialogs would make the tool unusable; the tradeoff is that
            //      the user must read the host list, which is why it is spelled
            //      out in the dialog text.
            //
            // Partial failure is the normal outcome, never an abort: an
            // unreachable host reports its own error_kind and the rest finish.
            let raw_list = args["connections"]
                .as_array()
                .cloned()
                .or_else(|| {
                    args["targets"].as_array().map(|list| {
                        list.iter()
                            .filter_map(|t| Some(t["connection"].clone()))
                            .collect()
                    })
                })
                .ok_or("缺少 connections 或 targets 参数")?;
            if raw_list.is_empty() {
                return Err("connections/targets 不能为空数组".to_string());
            }
            // Collapse duplicates while preserving order — running the same
            // command twice on one host is never what the caller meant.
            let mut conn_names: Vec<String> = Vec::new();
            for v in raw_list {
                let name = v
                    .as_str()
                    .ok_or("connections 数组元素必须是字符串")?
                    .trim()
                    .to_string();
                if !name.is_empty() && !conn_names.contains(&name) {
                    conn_names.push(name);
                }
            }
            let per_host: Vec<(String, String)> = if let Some(targets) = args["targets"].as_array()
            {
                let mut list = Vec::new();
                for target in targets {
                    let conn = target["connection"]
                        .as_str()
                        .ok_or("targets 每项必须含 connection")?
                        .trim()
                        .to_string();
                    let command = resolve_command_arg(target)?;
                    if conn.is_empty() || command.trim().is_empty() {
                        return Err("targets 每项 connection/command 不能为空".into());
                    }
                    if !list.iter().any(|(c, _)| c == &conn) {
                        list.push((conn, command));
                    }
                }
                list
            } else {
                let command = resolve_command_arg(args)?;
                conn_names
                    .iter()
                    .map(|c| (c.clone(), command.clone()))
                    .collect()
            };
            if per_host.is_empty() {
                return Err("至少需要一台目标主机".into());
            }
            let timeout = args["timeout"].as_u64().unwrap_or(60).clamp(1, 3600);
            let max_concurrency =
                args["max_concurrency"].as_u64().unwrap_or(4).clamp(1, 32) as usize;
            let retry_only = args["retry_failed_only"].as_bool() == Some(true);
            let batch_id = args["batch_id"].as_str().unwrap_or("");
            let out_root = if retry_only {
                if batch_id.is_empty() {
                    return Err("retry_failed_only 需要 batch_id".into());
                }
                std::path::PathBuf::from(batch_id)
            } else {
                match args["output_dir"].as_str().filter(|s| !s.trim().is_empty()) {
                    Some(dir) => std::path::PathBuf::from(dir),
                    None => match mcp_attachment_dir_setting_path()
                        .and_then(|p| std::fs::read_to_string(p).ok())
                        .map(|raw| raw.trim().to_string())
                        .filter(|s| !s.is_empty())
                    {
                        Some(base) => std::path::PathBuf::from(base)
                            .join("myshell-batch")
                            .join(unique_task_id("batch")),
                        None => return Err(
                            "未配置附件目录，批量结果无处落地。请配置附件目录或指定 output_dir。"
                                .into(),
                        ),
                    },
                }
            };
            let mut previous: std::collections::HashMap<String, Value> =
                std::collections::HashMap::new();
            if retry_only {
                let manifest_path = out_root.join("manifest.json");
                let old: Value = serde_json::from_str(
                    &std::fs::read_to_string(&manifest_path)
                        .map_err(|_| "找不到批次 manifest.json")?,
                )
                .map_err(|e| e.to_string())?;
                let mut kept = Vec::new();
                for item in old["results"].as_array().ok_or("manifest 缺少 results")? {
                    let conn = item["connection"].as_str().unwrap_or("");
                    if item["ok"] == json!(true) || item["skipped"] == json!(true) {
                        kept.push(item.clone());
                    } else {
                        previous.insert(conn.into(), item.clone());
                    }
                }
                for item in kept {
                    previous.insert(item["connection"].as_str().unwrap_or("").into(), item);
                }
            }

            // Confirmation gate — identical rules to ssh_exec, evaluated ONCE
            // for the whole batch. The dialog names every target so the user
            // knows the blast radius before agreeing.
            let rules = load_command_rules();
            if per_host
                .iter()
                .any(|(_, cmd)| command_rules::command_needs_confirmation(cmd, &rules))
            {
                let detail = format!(
                    "在 {} 台服务器上执行批量命令（逐机参数可能不同）:\n{}\n目标列表:\n{}",
                    per_host.len(),
                    per_host
                        .iter()
                        .map(|(c, cmd)| format!("  [{}] {}{}", c, cmd, danger_reasons_text(cmd)))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    per_host
                        .iter()
                        .map(|(c, _)| format!("  - {}", c))
                        .collect::<Vec<_>>()
                        .join("\n")
                );
                if !confirm_or_session_allowed("ssh_exec_many（批量远程命令执行）", &detail)
                {
                    return Ok(
                        json!({ "content": [{ "type": "text", "text": denied_by_user_text("ssh_exec_many", &detail) }], "isError": true }),
                    );
                }
            } else {
                log(&format!(
                    "ssh_exec_many 免确认（白名单/非危险）: {} 台 / {}",
                    per_host.len(),
                    per_host
                        .iter()
                        .map(|(c, cmd)| format!("{c}: {cmd}"))
                        .collect::<Vec<_>>()
                        .join("; ")
                ));
            }

            std::fs::create_dir_all(&out_root)
                .map_err(|e| format!("创建结果目录失败 [{}]: {}", out_root.display(), e))?;

            let started = std::time::Instant::now();
            let max_output = ssh_max_output_bytes();

            // Resolve every host's credentials FIRST, sequentially. Doing this
            // inside the parallel fan-out would hammer the GUI's IPC bridge
            // with N simultaneous decryption requests (and each one can wait on
            // the vault gate). A host that fails to resolve is reported per-host
            // and simply excluded from the fan-out.
            let mut resolved: Vec<(String, ConnectionConfig, String)> = Vec::new();
            let mut results: Vec<Value> = Vec::new();
            for (index, (name, cmd)) in per_host.iter().enumerate() {
                if retry_only
                    && previous
                        .get(name)
                        .map(|r| r["ok"] == json!(true))
                        .unwrap_or(false)
                {
                    let mut old = previous.remove(name).unwrap();
                    old["skipped"] = json!(true);
                    results.push(old);
                    continue;
                }
                match state.resolve_via_gui(name, Some("ssh")) {
                    Ok(cfg) => resolved.push((name.clone(), cfg, cmd.clone())),
                    Err(e) => results.push(json!({"connection": name, "ok": false, "exit_code": null, "bytes": 0, "error": e, "error_kind": classify_error(&e)})),
                }
                let _ = index;
            }
            let semaphore = Arc::new(tokio::sync::Semaphore::new(max_concurrency));
            let app = state.app.clone();
            let mut set = Vec::new();
            for (host_index, (name, cfg, cmd)) in resolved.into_iter().enumerate() {
                let out_dir = out_root.clone();
                let host_app = app.clone();
                let sem = semaphore.clone();
                set.push(tokio::spawn(async move {
                    let _permit = sem.acquire().await.map_err(|e| e.to_string())?;
                    Ok::<_, String>(
                        run_one_batch_host(
                            &host_app, &name, cfg, &cmd, timeout, max_output, &out_dir, host_index,
                        )
                        .await,
                    )
                }));
            }
            for handle in set {
                match handle.await {
                    Ok(Ok(entry)) => results.push(entry),
                    Ok(Err(e)) => results.push(json!({"connection": null, "ok": false, "error": e, "error_kind": error_kind::INTERNAL})),
                    Err(e) => {
                        results.push(json!({
                            "connection": serde_json::Value::Null,
                            "ok": false,
                            "error": format!("任务内部错误: {}", e),
                            "error_kind": error_kind::INTERNAL,
                        }));
                    }
                }
            }

            // Stable ordering: the caller's list order, with unresolvable hosts
            // kept in place. JoinSet completion order is arbitrary.
            results.sort_by_key(|r| {
                r["connection"]
                    .as_str()
                    .and_then(|c| per_host.iter().position(|(n, _)| n == c))
                    .unwrap_or(usize::MAX)
            });

            let ok_count = results.iter().filter(|r| r["ok"] == json!(true)).count();
            let failed_count = results
                .iter()
                .filter(|r| r["ok"] != json!(true) && r.get("skipped") != Some(&json!(true)))
                .count();
            let timed_out_count = results
                .iter()
                .filter(|r| r["timed_out"] == json!(true))
                .count();
            let skipped_count = results
                .iter()
                .filter(|r| r["skipped"] == json!(true))
                .count();
            let duration_ms = started.elapsed().as_millis() as u64;
            let text = format!(
                "ssh_exec_many 完成：{} 台成功 / {} 台失败（共 {} 台，耗时 {} 秒）\n完整输出目录：{}",
                ok_count,
                failed_count,
                results.len(),
                duration_ms / 1000,
                out_root.display()
            );
            let batch_id = out_root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("batch")
                .to_string();
            let manifest = json!({"batch_id": batch_id, "output_dir": out_root, "results": results, "summary": {"total": results.len(), "ok": ok_count, "failed": failed_count, "timed_out": timed_out_count, "skipped": skipped_count, "duration_ms": duration_ms}});
            let _ = std::fs::write(
                out_root.join("manifest.json"),
                serde_json::to_string_pretty(&manifest).unwrap_or_default(),
            );
            let mut csv =
                String::from("connection,ok,exit_code,timed_out,skipped,error_kind,log\n");
            for r in &results {
                let field = |k: &str| match &r[k] {
                    Value::String(s) => format!("\"{}\"", s.replace('"', "\"\"")),
                    v => v.to_string(),
                };
                csv.push_str(&format!(
                    "{},{},{},{},{},{},{}\n",
                    field("connection"),
                    field("ok"),
                    field("exit_code"),
                    r["timed_out"].as_bool().unwrap_or(false),
                    r["skipped"].as_bool().unwrap_or(false),
                    field("error_kind"),
                    field("log")
                ));
            }
            let _ = std::fs::write(out_root.join("summary.csv"), csv);
            log(&format!(
                "ssh_exec_many: {}/{} ok in {}ms -> {}",
                ok_count,
                results.len(),
                duration_ms,
                out_root.display()
            ));
            let mut response = manifest;
            response["content"] = json!([{ "type": "text", "text": text }]);
            response["manifest_file"] = json!(out_root.join("manifest.json"));
            response["csv_file"] = json!(out_root.join("summary.csv"));
            Ok(response)
        }

        "ssh_status" => {
            let task_id = args["task_id"].as_str().ok_or("缺少 task_id 参数")?;
            let cursor = args["cursor"].as_str();
            task_status_payload(state, task_id, cursor)
        }

        "ssh_wait" => {
            let task_id = args["task_id"].as_str().ok_or("缺少 task_id 参数")?;
            let timeout = args["timeout"].as_u64().unwrap_or(25).clamp(1, 120);
            let started_wait = std::time::Instant::now();
            let wait_key = request_id.unwrap_or(task_id);
            let record = loop {
                if state
                    .local_wait_cancels
                    .lock()
                    .map_err(|e| e.to_string())?
                    .contains(wait_key)
                {
                    let mut payload = task_status_payload(state, task_id, None)?;
                    payload["wait_cancelled"] = json!(true);
                    state
                        .local_wait_cancels
                        .lock()
                        .map_err(|e| e.to_string())?
                        .remove(wait_key);
                    return Ok(payload);
                }
                let left = timeout
                    .saturating_sub(started_wait.elapsed().as_secs())
                    .min(1);
                if left == 0 {
                    break state.task_store.get(task_id)?;
                }
                let record = tokio::task::spawn_blocking({
                    let store = state.task_store.clone();
                    let id = task_id.to_string();
                    move || store.wait(&id, std::time::Duration::from_secs(left))
                })
                .await
                .map_err(|e| e.to_string())??;
                if record.status.is_terminal() {
                    break record;
                }
            };
            let mut payload = task_status_payload(state, task_id, None)?;
            payload["wait_timed_out"] = json!(!record.status.is_terminal());
            state
                .local_wait_cancels
                .lock()
                .map_err(|e| e.to_string())?
                .remove(wait_key);
            Ok(payload)
        }

        "ssh_cancel" => {
            if let Ok(record) = state.task_store.get(args["task_id"].as_str().unwrap_or("")) {
                if record.kind == "exec_gui" || record.kind == "exec" && record.session_id.is_some()
                {
                    let _ = state
                        .task_store
                        .patch(&record.task_id, |r| r.cancel_requested = true);
                    let ep = read_gui_ipc_endpoint().ok_or("GUI 未运行，无法转发取消")?;
                    let mut stream = std::net::TcpStream::connect(("127.0.0.1", ep.port))
                        .map_err(|e| e.to_string())?;
                    let cmd = ipc_cmd(
                        &ep,
                        json!({"action": "mcp_task_cancel", "task_id": record.task_id}),
                    );
                    use std::io::Write;
                    writeln!(stream, "{cmd}").map_err(|e| e.to_string())?;
                    stream.flush().map_err(|e| e.to_string())?;
                    return Ok(
                        json!({"task_id": record.task_id, "status": "cancelling", "termination_requested": true, "remote_exit_confirmed": false}),
                    );
                }
            }
            if let Ok(record) = state.task_store.get(args["task_id"].as_str().unwrap_or("")) {
                if record.kind.starts_with("zmodem_") {
                    let sent = state
                        .zmodem_cancels
                        .lock()
                        .map_err(|e| e.to_string())?
                        .get(&record.task_id)
                        .map(|c| c.cancel_tx.send(true).is_ok())
                        .unwrap_or(false);
                    let _ = state
                        .task_store
                        .patch(&record.task_id, |r| r.cancel_requested = true);
                    return Ok(
                        json!({"task_id": record.task_id, "status": "cancelling", "termination_requested": sent, "remote_exit_confirmed": false}),
                    );
                }
            }
            // Cancel a running ssh_run task. Idempotent — second call on the
            // same task_id is harmless (the watch::Sender::send succeeds
            // even if no one's listening). We refuse to cancel a finalized
            // task (Done/Failed) because the bg task has already torn down
            // its control entry — a cancel call at that point would just
            // confuse the operator into thinking something went wrong.
            let task_id = args["task_id"].as_str().ok_or("缺少 task_id 参数")?;

            // First: confirm the task still exists and is in a cancellable
            // phase. We do this BEFORE touching the controls map so a
            // typo'd task_id doesn't silently no-op.
            {
                let tasks = state.tasks.lock().map_err(|e| e.to_string())?;
                match tasks.get(task_id) {
                    Some(t) if matches!(t.phase, TaskPhase::Done | TaskPhase::Failed) => {
                        return Err(format!(
                            "任务 {} 已经结束（phase={:?}），无需取消",
                            task_id, t.phase
                        ));
                    }
                    None => {
                        return Err(format!("任务 {} 不存在或已过期", task_id));
                    }
                    _ => {} // fall through to cancel
                }
            }

            let _ = state
                .task_store
                .patch(task_id, |r| r.cancel_requested = true);
            // Flip the watch channel. The collect loop in run_ssh_exec_task
            // is subscribed via cancel_rx.changed() in its tokio::select!,
            // and will exit on the next iteration. The watch semantics
            // guarantee the signal is delivered even if no one is awaiting
            // it RIGHT NOW — the value sits in the channel until the
            // receiver wakes up.
            {
                let controls = state.exec_controls.lock().map_err(|e| e.to_string())?;
                match controls.get(task_id) {
                    Some(c) => {
                        let _ = c.cancel_tx.send(true);
                        log(&format!("ssh_cancel [{}] signal sent", task_id));
                    }
                    None => {
                        // Race: the bg task already finished between our
                        // existence check and the cancel attempt (the map
                        // entries are torn down in the bg task's Phase 5
                        // cleanup). Surface this as a soft error so the
                        // AI knows the task is gone.
                        return Err(format!(
                            "任务 {} 的控制句柄已被清理（任务可能刚结束），取消信号未发送",
                            task_id
                        ));
                    }
                }
            }

            // Clear the GUI badge immediately rather than waiting for the bg
            // task to notice the cancel: the user just asked to stop this job,
            // and a tab that keeps claiming "执行中" after that is a lie.
            // The bg task's own badge(None) is idempotent, so this is safe.
            //
            // conn_id is read straight off the task entry — parsing it back out
            // of the human-readable `description` would couple a UI string to
            // control flow (rename the description and cancel stops clearing).
            let badge_conn = {
                let tasks = state.tasks.lock().map_err(|e| e.to_string())?;
                tasks.get(task_id).and_then(|t| t.conn_id.clone())
            };
            if let Some(cid) = badge_conn {
                send_gui_task_progress(&cid, None);
            }

            Ok(json!({
                "content": [{
                    "type": "text",
                    "text": format!(
                        "🛑 ssh_cancel 已发送（任务 {}）。后台任务会在下一次循环迭代时检测到并退出，stdout/stderr 截至取消点的部分会被保留。请稍候用 ssh_status 确认 cancelled 状态。",
                        task_id
                    )
                }],
                "task_id": task_id,
                "ok": true,
                "status": "cancelling"
            }))
        }

        "ssh_read_text" => {
            // Escape-free file read. Two paths, picked by what the server
            // offers: SFTP when the subsystem is available (no shell at all,
            // so nothing to quote), else a plain `cat` over an exec channel —
            // which is safe here because the only variable part is the path,
            // and we single-quote it ourselves in `shell_quote`.
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            let remote_path = args["remote_path"]
                .as_str()
                .ok_or("缺少 remote_path 参数")?;
            let max_bytes = args["max_bytes"]
                .as_u64()
                .unwrap_or(1024 * 1024)
                .clamp(1024, 8 * 1024 * 1024) as usize;

            let config = state.resolve_via_gui(conn_name, Some("ssh"));
            let config = match config {
                Ok(c) => c,
                // SFTP-only connections are legitimate targets for a file read.
                Err(e) => match state.resolve_via_gui(conn_name, Some("sftp")) {
                    Ok(c) => c,
                    Err(_) => return Err(e),
                },
            };

            // Same gate as `cat ~/.ssh/id_rsa` through ssh_exec: reading a
            // credential file puts its content straight into the AI
            // conversation. The path list is shared with the command
            // blacklist, so both entrances gate the same files.
            if command_rules::is_secret_remote_path(remote_path) {
                let detail = format!(
                    "读取服务器 [{}] 上的敏感文件: {}\n  内容会直接进入 AI 对话上下文，等同把服务器凭证交给模型",
                    conn_name, remote_path
                );
                if !confirm_or_session_allowed("ssh_read_text（敏感文件读取）", &detail) {
                    return Ok(
                        json!({ "content": [{ "type": "text", "text": denied_by_user_text("ssh_read_text", &detail) }], "isError": true }),
                    );
                }
            }

            let started = std::time::Instant::now();
            let handle = ssh::dial_and_authenticate(&state.app, &config, false).await?;

            // Preferred: SFTP. Falls back to a shell read when the subsystem
            // is unavailable (restricted shells, jump hosts, embedded devices).
            let (bytes, content, method) = match open_sftp(&handle).await {
                Ok(sftp) => match sftp.metadata(remote_path).await {
                    Ok(meta) => {
                        let size = meta.size.unwrap_or(0);
                        match sftp.open(remote_path).await {
                            Ok(mut file) => {
                                use tokio::io::AsyncReadExt;
                                let mut buf = Vec::new();
                                let take = (size as usize).min(max_bytes);
                                let mut chunk = vec![0u8; 32 * 1024];
                                let mut read_total = 0usize;
                                loop {
                                    if read_total >= take {
                                        break;
                                    }
                                    let limit = (take - read_total).min(chunk.len());
                                    match file.read(&mut chunk[..limit]).await {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            buf.extend_from_slice(&chunk[..n]);
                                            read_total += n;
                                        }
                                        Err(e) => {
                                            return Err(format!("读取远端文件失败: {}", e));
                                        }
                                    }
                                }
                                (size, String::from_utf8_lossy(&buf).into_owned(), "sftp")
                            }
                            Err(e) => return Err(format!("打开远端文件失败: {}", e)),
                        }
                    }
                    Err(e) => return Err(format!("读取远端文件信息失败（文件不存在?）: {}", e)),
                },
                Err(_) => {
                    // Shell fallback: `wc -c` for the true size + `head -c` for
                    // the content. The path is the only interpolated value and
                    // it goes through a proper single-quote escape.
                    let quoted = shell_quote(remote_path);
                    let cmd = format!(
                        "wc -c < {q} 2>/dev/null | tr -d ' \\t'; printf '\\n'; head -c {n} {q}",
                        q = quoted,
                        n = max_bytes
                    );
                    let mut channel = handle
                        .channel_open_session()
                        .await
                        .map_err(|e| format!("打开通道失败: {}", e))?;
                    channel
                        .exec(true, cmd.as_str())
                        .await
                        .map_err(|e| format!("exec 失败: {}", e))?;
                    let (out, err, code) =
                        collect_channel_output(&mut channel, ssh_max_output_bytes()).await;
                    if code != Some(0) && out.is_empty() {
                        return Err(format!(
                            "读取失败（shell 回退路径）: {}",
                            if err.trim().is_empty() {
                                "文件不存在或无读取权限".to_string()
                            } else {
                                err
                            }
                        ));
                    }
                    // First line is the true size from wc; the rest is content.
                    let (size_line, body) = match out.split_once('\n') {
                        Some((a, b)) => (a.trim().to_string(), b.to_string()),
                        None => (String::new(), out.clone()),
                    };
                    let size: u64 = size_line.parse().unwrap_or(body.len() as u64);
                    (size, strip_ansi(&body), "shell")
                }
            };

            let truncated = (bytes as usize) > content.len();
            let lines = content.lines().count();
            let payload = json!({
                "content": content,
                "bytes": bytes,
                "truncated": truncated,
                "lines": lines,
                "method": method,
                "duration_ms": started.elapsed().as_millis() as u64,
                "remote_path": remote_path,
            });
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;
            Ok(json!({
                "content": [{ "type": "text", "text": serde_json::to_string_pretty(&payload).unwrap_or_default() }],
                "bytes": bytes,
                "truncated": truncated,
            }))
        }

        "ssh_write_text" => {
            // Write-side mirror of ssh_read_text: content travels as base64
            // bytes over the SFTP channel, so the remote shell never parses
            // it. This is the answer to the reported P0-1 corruption — a
            // heredoc/echo write puts every byte through the remote line
            // editor, which is where credentials were observed being mangled.
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            let remote_path = args["remote_path"]
                .as_str()
                .ok_or("缺少 remote_path 参数")?;
            let append = args["mode"].as_str() == Some("append");

            // Resolve the content: base64 wins over plain text (same rule as
            // resolve_command_arg) so a caller can send either form.
            let content: Vec<u8> = if let Some(b64) = args["content_b64"].as_str() {
                if !b64.trim().is_empty() {
                    use base64::Engine as _;
                    let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
                    base64::engine::general_purpose::STANDARD
                        .decode(cleaned.as_bytes())
                        .map_err(|e| format!("content_b64 不是合法 base64（原始内容无引号/反斜杠，无需转义）: {}", e))?
                } else {
                    Vec::new()
                }
            } else if let Some(text) = args["content"].as_str() {
                text.as_bytes().to_vec()
            } else {
                return Err(
                    "缺少 content 参数（或改用 content_b64，base64 编码，免转义）".to_string(),
                );
            };

            // Same secret-path gate as ssh_read_text — writing a credential
            // file is at least as sensitive as reading one, and the path list
            // is shared so both entrances agree.
            if command_rules::is_secret_remote_path(remote_path) {
                let detail = format!(
                    "向服务器 [{}] 写入敏感文件: {}\n  内容将直接落盘为服务器凭证，后续任何本地进程都可读取",
                    conn_name, remote_path
                );
                if !confirm_or_session_allowed("ssh_write_text（敏感文件写入）", &detail) {
                    return Ok(
                        json!({ "content": [{ "type": "text", "text": denied_by_user_text("ssh_write_text", &detail) }], "isError": true }),
                    );
                }
            }

            let started = std::time::Instant::now();
            // sftp-typed first, then ssh — the subsystem rides on SSH anyway
            // (same fallback the sftp_* tools use, P2-3).
            let config = state.resolve_via_gui_sftp(conn_name)?;
            let handle = ssh::dial_and_authenticate(&state.app, &config, false).await?;
            // 已内置一次超时重试（open_sftp）。仍失败时给出指向 zmodem 的结构化
            // 错误，而不是一句「SFTP 会话失败」让调用方无从下手 —— 这正是反馈里
            // 「同一连接 ssh_exec 一秒响应、ssh_write_text 连续两次超时」的堵点。
            // 刻意不做 shell 降级：本工具的存在意义就是「凭据字节绝不经过远端
            // shell 的行编辑器」，降级会把那个承诺变成假话。
            let sftp = open_sftp(&handle).await.map_err(|e| {
                format!(
                    "{}（SFTP 子系统不可用。可改用 `zmodem_upload`（rz/sz 通道，先在本地写临时文件）或 `ssh_exec` + `exec_channel:\"pipe\"` 的 base64/printf 写法；不要用 heredoc/echo 写凭据）",
                    e
                )
            })?;

            let written = if append {
                // Append: the SFTP APPEND flag makes the server position the
                // write at EOF, so no client-side size query or seek is
                // needed (and a seek would be a wasted round-trip).
                use russh_sftp::protocol::OpenFlags;
                use tokio::io::AsyncWriteExt;
                let mut f = sftp
                    .open_with_flags(
                        remote_path,
                        OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::APPEND,
                    )
                    .await
                    .map_err(|e| format!("打开远端文件失败（append）: {}", e))?;
                f.write_all(&content)
                    .await
                    .map_err(|e| format!("写入失败: {}", e))?;
                f.flush()
                    .await
                    .map_err(|e| format!("远端落盘失败（磁盘空间或配额?）: {}", e))?;
                content.len() as u64
            } else {
                // Overwrite: fresh file, write, flush. The flush is load-bearing
                // — without it a full remote disk still reports success.
                use tokio::io::AsyncWriteExt;
                let mut f = sftp
                    .create(remote_path)
                    .await
                    .map_err(|e| format!("创建远端文件失败: {}", e))?;
                f.write_all(&content)
                    .await
                    .map_err(|e| format!("写入失败: {}", e))?;
                f.flush()
                    .await
                    .map_err(|e| format!("远端落盘失败（磁盘空间或配额?）: {}", e))?;
                content.len() as u64
            };
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            let payload = json!({
                "written_bytes": written,
                "mode": if append { "append" } else { "overwrite" },
                "remote_path": remote_path,
                "duration_ms": started.elapsed().as_millis() as u64,
                "verify_hint": "如内容关键（凭据/配置），用 ssh_read_text 读回校验字节是否一致。",
            });
            Ok(json!({
                "content": [{ "type": "text", "text": serde_json::to_string_pretty(&payload).unwrap_or_default() }],
                "written_bytes": written,
            }))
        }

        "sftp_list" => {
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            let path = args["path"].as_str().unwrap_or("~");

            let config = state.resolve_via_gui_sftp(conn_name)?;
            let handle = ssh::dial_and_authenticate(&state.app, &config, false).await?;
            let sftp = open_sftp_or_zmodem_hint(&handle).await?;
            let entries = sftp_list_dir(&sftp, path).await?;
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            Ok(
                json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(&entries).unwrap() }] }),
            )
        }

        "sftp_download" => {
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            let remote = args["remote_path"]
                .as_str()
                .ok_or("缺少 remote_path 参数")?;
            let local = args["local_path"].as_str().ok_or("缺少 local_path 参数")?;

            let config = state.resolve_via_gui_sftp(conn_name)?;
            let handle = ssh::dial_and_authenticate(&state.app, &config, false).await?;
            let sftp = open_sftp_or_zmodem_hint(&handle).await?;
            sftp_download_file(&sftp, remote, local).await?;
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            Ok(
                json!({ "content": [{ "type": "text", "text": format!("已下载 {} → {}", remote, local) }] }),
            )
        }

        "sftp_upload" => {
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            let local = args["local_path"].as_str().ok_or("缺少 local_path 参数")?;
            let remote = args["remote_dir"]
                .as_str()
                .or_else(|| args["remote_path"].as_str())
                .ok_or("缺少 remote_dir 参数")?;
            let remote_name = args["remote_name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    std::path::Path::new(local)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                });
            crate::path_safety::validate_component(remote_name)
                .map_err(|e| format!("remote_name 无效: {e}"))?;
            if remote_name.contains(':') || remote_name.contains('/') || remote_name.contains('\\')
            {
                return Err("remote_name 只能是单个文件名".into());
            }
            let remote_path = format!("{}/{}", remote.trim_end_matches('/'), remote_name);

            // 高危操作：上传可能覆盖远程文件；冲突检测与确认均在连接关闭前完成。
            let config = state.resolve_via_gui_sftp(conn_name)?;
            let handle = ssh::dial_and_authenticate(&state.app, &config, false).await?;
            let sftp_result = open_sftp_or_zmodem_hint(&handle).await;
            let exists = match &sftp_result {
                Ok(sftp) => sftp.metadata(&remote_path).await.is_ok(),
                Err(_) => false,
            };
            let detail = format!(
                "上传本地文件 [{}] → 服务器 [{}] 路径: {}；目标{}",
                local,
                conn_name,
                remote_path,
                if exists {
                    "已存在，确认覆盖"
                } else {
                    "不存在，确认上传"
                }
            );
            if !confirm_or_session_allowed("sftp_upload（上传文件）", &detail) {
                let _ = handle
                    .disconnect(russh::Disconnect::ByApplication, "denied", "en")
                    .await;
                return Ok(
                    json!({ "content": [{ "type": "text", "text": denied_by_user_text("sftp_upload", &detail) }], "isError": true }),
                );
            }
            let sftp = sftp_result?;
            sftp_upload_file_exact(&sftp, local, &remote_path).await?;
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            Ok(
                json!({ "content": [{ "type": "text", "text": format!("已上传 {} → {}", local, remote_path) }], "remote_path": remote_path }),
            )
        }

        "transfer_preflight" => {
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            let remote_dir = args["remote_dir"].as_str().ok_or("缺少 remote_dir 参数")?;
            let required = args["required_bytes"].as_u64().unwrap_or(0);
            let config = state.resolve_via_gui_sftp(conn_name)?;
            let handle = ssh::dial_and_authenticate(&state.app, &config, false).await?;
            let sftp_result = open_sftp(&handle).await;
            let (sftp_available, sftp_reason) = match &sftp_result {
                Ok(_) => (Some(true), String::new()),
                Err(e) => (Some(false), e.clone()),
            };
            let probe_cmd = "command -v rz >/dev/null 2>&1 && echo HAS_RZ; command -v sz >/dev/null 2>&1 && echo HAS_SZ; command -v rsync >/dev/null 2>&1 && echo HAS_RSYNC";
            let probe = exec_collect(&handle, probe_cmd, "传输能力预检", 10).await;
            let (out, zmodem_available, rsync_available) = match probe {
                Ok((_, out)) => {
                    let z = out.contains("HAS_RZ") && out.contains("HAS_SZ");
                    let rsync = Some(out.contains("HAS_RSYNC"));
                    (String::new(), Some(z), rsync)
                }
                Err(e) => (e, None, None),
            };
            let target_meta = match &sftp_result {
                Ok(sftp) => sftp.metadata(remote_dir).await.ok(),
                Err(_) => None,
            };
            let shell_target = exec_collect(&handle, &format!("if [ -d {} ]; then echo TARGET_DIR; elif [ -e {} ]; then echo TARGET_OTHER; else echo TARGET_MISSING; fi", shell_quote(remote_dir), shell_quote(remote_dir)), "目标目录预检", 10).await.ok().map(|(_, out)| out);
            let target_exists = target_meta.is_some()
                || shell_target
                    .as_deref()
                    .map(|s| s.contains("TARGET_DIR") || s.contains("TARGET_OTHER"))
                    .unwrap_or(false);
            let free_cmd = format!(
                "df -Pk {} 2>/dev/null | awk 'NR==2 {{print $4}}'",
                shell_quote(remote_dir)
            );
            let free_bytes = match exec_collect(&handle, &free_cmd, "空间预检", 10).await {
                Ok((0, out)) => out
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .map(|n| n.saturating_mul(1024)),
                _ => None,
            };
            let writable = match &sftp_result {
                Ok(_) => None,
                Err(_) => Some(false),
            };
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;
            let probe = mcp_transfer::TransferProbe {
                zmodem_available,
                sftp_available,
                rsync_available,
                target_exists,
                target_writable: writable,
                free_bytes,
                required_bytes: required,
                zmodem_reason: if zmodem_available == Some(false) {
                    "rz 或 sz 不存在".into()
                } else if out.is_empty() {
                    "无法确认 rz/sz 可用性".into()
                } else {
                    out
                },
                sftp_reason: sftp_reason.clone(),
                rsync_reason: if rsync_available == Some(true) {
                    "rsync 可用".into()
                } else {
                    "无法确认 rsync 可用性".into()
                },
            }
            .evaluate();
            let mut payload = probe.clone();
            payload["zmodem_available"] = json!(zmodem_available);
            payload["sftp_available"] = json!(sftp_available);
            payload["rsync_available"] = json!(rsync_available);
            payload["target_exists"] = json!(target_exists);
            payload["target_writable"] = json!(writable);
            payload["free_bytes"] = json!(free_bytes);
            payload["required_bytes"] = json!(required);
            payload["diagnostics"] = json!({
                "zmodem": if zmodem_available == Some(false) { "rz 或 sz 不存在" } else if zmodem_available.is_none() { "无法确认 rz/sz 可用性" } else { "rz/sz 可用" },
                "sftp": sftp_reason,
                "rsync": if rsync_available == Some(true) { "rsync 可用" } else if rsync_available == Some(false) { "rsync 不存在" } else { "无法确认 rsync 可用性" }
            });
            payload["content"] =
                json!([{"type": "text", "text": serde_json::to_string_pretty(&payload).unwrap()}]);
            Ok(payload)
        }

        "sftp_mkdir" => {
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            let path = args["path"].as_str().ok_or("缺少 path 参数")?;

            let config = state.resolve_via_gui_sftp(conn_name)?;
            let handle = ssh::dial_and_authenticate(&state.app, &config, false).await?;
            let sftp = open_sftp_or_zmodem_hint(&handle).await?;
            sftp.create_dir(path)
                .await
                .map_err(|e| format!("创建目录失败: {}", e))?;
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            Ok(json!({ "content": [{ "type": "text", "text": format!("已创建目录 {}", path) }] }))
        }

        "sftp_remove" => {
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            let path = args["path"].as_str().ok_or("缺少 path 参数")?;

            // 高危操作：删除不可恢复
            let detail = format!("删除服务器 [{}] 上的: {}", conn_name, path);
            if !confirm_or_session_allowed("sftp_remove（删除文件/目录）", &detail) {
                return Ok(
                    json!({ "content": [{ "type": "text", "text": denied_by_user_text("sftp_remove", &detail) }], "isError": true }),
                );
            }

            let config = state.resolve_via_gui_sftp(conn_name)?;
            let handle = ssh::dial_and_authenticate(&state.app, &config, false).await?;
            let sftp = open_sftp_or_zmodem_hint(&handle).await?;
            if sftp.remove_file(path).await.is_err() {
                sftp.remove_dir(path)
                    .await
                    .map_err(|e| format!("删除失败: {}", e))?;
            }
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            Ok(json!({ "content": [{ "type": "text", "text": format!("已删除 {}", path) }] }))
        }

        "sftp_rename" => {
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            let old = args["old_path"].as_str().ok_or("缺少 old_path 参数")?;
            let new = args["new_path"].as_str().ok_or("缺少 new_path 参数")?;

            // 高危操作：重命名/移动可能覆盖目标
            let detail = format!("服务器 [{}] 上: {} → {}", conn_name, old, new);
            if !confirm_or_session_allowed("sftp_rename（重命名/移动）", &detail) {
                return Ok(
                    json!({ "content": [{ "type": "text", "text": denied_by_user_text("sftp_rename", &detail) }], "isError": true }),
                );
            }

            let config = state.resolve_via_gui_sftp(conn_name)?;
            let handle = ssh::dial_and_authenticate(&state.app, &config, false).await?;
            let sftp = open_sftp_or_zmodem_hint(&handle).await?;
            sftp.rename(old, new)
                .await
                .map_err(|e| format!("重命名失败: {}", e))?;
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            Ok(
                json!({ "content": [{ "type": "text", "text": format!("已重命名 {} → {}", old, new) }] }),
            )
        }

        "upload_project" => {
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            let local_dir = args["local_dir"].as_str().ok_or("缺少 local_dir 参数")?;
            let remote_dir = args["remote_dir"].as_str().ok_or("缺少 remote_dir 参数")?;

            // 高危操作：上传可能覆盖远程文件
            let detail = format!(
                "打包本地目录 [{}] → 服务器 [{}] 路径: {}",
                local_dir, conn_name, remote_dir
            );
            if !confirm_or_session_allowed("upload_project（上传项目目录）", &detail) {
                return Ok(
                    json!({ "content": [{ "type": "text", "text": denied_by_user_text("upload_project", &detail) }], "isError": true }),
                );
            }

            // 1. 验证本地目录存在
            let local_path = std::path::Path::new(local_dir);
            if !local_path.is_dir() {
                return Err(format!("本地目录不存在: {}", local_dir));
            }
            let dir_name = local_path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("无法提取目录名")?;

            // 2. 创建 tar.gz（排除常见不必要的目录）
            log(&format!(
                "[upload_project] 打包 {} → {}.tar.gz",
                local_dir, dir_name
            ));
            let tar_output = std::process::Command::new("tar")
                .args([
                    "-czf",
                    "-",
                    "--exclude=.venv",
                    "--exclude=venv",
                    "--exclude=.env",
                    "--exclude=__pycache__",
                    "--exclude=*.pyc",
                    "--exclude=.git",
                    "--exclude=.svn",
                    "--exclude=node_modules",
                    "--exclude=.next",
                    "--exclude=dist",
                    "--exclude=build",
                    "--exclude=target",
                    "--exclude=.idea",
                    "--exclude=.vscode",
                    "-C",
                    local_dir,
                    ".",
                ])
                .output()
                .map_err(|e| format!("打包失败: {}（确保系统有 tar 命令）", e))?;

            if !tar_output.status.success() {
                let stderr = String::from_utf8_lossy(&tar_output.stderr);
                return Err(format!("tar 打包失败: {}", stderr));
            }

            let tar_bytes = tar_output.stdout;
            let tar_size = tar_bytes.len();
            log(&format!("[upload_project] 打包完成: {} bytes", tar_size));

            // 3. 写入本地临时文件（sftp_upload_file 需要文件路径）
            let tmp_tar = std::env::temp_dir().join(format!("_ul_project_{}.tar.gz", dir_name));
            let tmp_tar_str = tmp_tar.to_str().ok_or("临时路径无效")?;
            std::fs::write(&tmp_tar, &tar_bytes).map_err(|e| format!("写入临时文件失败: {}", e))?;

            // 4. 用 SFTP 上传到 home 目录（可靠），再 sudo 移动到目标位置
            let remote_target = format!("{}/{}", remote_dir.trim_end_matches('/'), dir_name);

            // 先获取连接配置（需要 username 构造 home 路径）
            let config = state.resolve_via_gui(conn_name, None)?;
            let home_dir = format!("/home/{}", config.username);
            let remote_tar_name = format!("_ul_project_{}.tar.gz", dir_name);
            let remote_tar_path = format!("{}/{}", home_dir, remote_tar_name);

            let handle = ssh::dial_and_authenticate(&state.app, &config, false).await?;
            let sftp = open_sftp_or_zmodem_hint(&handle).await?;
            log(&format!(
                "[upload_project] SFTP 上传 {} → {}",
                tmp_tar_str, home_dir
            ));
            sftp_upload_file(&sftp, tmp_tar_str, &home_dir).await?;
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            // 5. 清理本地临时文件
            std::fs::remove_file(&tmp_tar).ok();

            // 4. 在服务器上：创建目标目录 + sudo 移动 + 解压 + 清理。
            // SECURITY: every interpolated path goes through shell_quote() —
            // they contain user/AI-controlled segments (remote_dir, the local
            // dir basename) and run under sudo, so an unescaped quote would
            // mean arbitrary command execution as root.
            let ssh_config2 = state.resolve_via_gui(conn_name, Some("ssh"))?;
            let ssh_handle2 = ssh::dial_and_authenticate(&state.app, &ssh_config2, false).await?;
            let extract_cmd = format!(
                "sudo mkdir -p {} && sudo mv {} {} && cd {} && sudo tar -xzf {} && sudo rm -f {} && echo 'UPLOAD_OK'",
                shell_quote(&remote_target),
                shell_quote(&remote_tar_path),
                shell_quote(&remote_target),
                shell_quote(&remote_target),
                shell_quote(&remote_tar_name),
                shell_quote(&remote_tar_name),
            );
            // Read the exit status AND the sentinel the command prints. The old
            // sleep(3)-and-drop-channel version reported success even when
            // sudo was waiting for a password or the filesystem was read-only,
            // so the AI would report a deployment that never happened.
            let (code, out) = exec_collect(&ssh_handle2, &extract_cmd, "远端解压", 300).await?;
            let _ = ssh_handle2
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;
            if code != 0 || !out.contains("UPLOAD_OK") {
                return Err(format!(
                    "远端解压失败（退出码 {code}）——项目**未**部署到 {remote_target}。\n远端输出：\n{}",
                    out.trim()
                ));
            }

            log(&format!(
                "[upload_project] 完成! {} → {}",
                local_dir, remote_target
            ));

            Ok(
                json!({ "content": [{ "type": "text", "text": format!("✅ 项目上传成功！\n本地: {}\n远程: {}\n大小: {} bytes (tar.gz)", local_dir, remote_target, tar_size) }] }),
            )
        }

        "download_project" => {
            // Refuse an obviously non-empty destination before doing remote work.
            if let Ok(mut entries) = std::fs::read_dir(args["local_dir"].as_str().unwrap_or("")) {
                if entries.next().is_some() {
                    return Err("本地目标目录非空，已拒绝覆盖".into());
                }
            }
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            let remote_dir = args["remote_dir"].as_str().ok_or("缺少 remote_dir 参数")?;
            let local_dir = args["local_dir"].as_str().ok_or("缺少 local_dir 参数")?;

            let detail = format!(
                "从服务器 [{}] 下载目录 {} → 本地 {}",
                conn_name, remote_dir, local_dir
            );
            if !confirm_or_session_allowed("download_project（下载项目目录）", &detail) {
                return Ok(
                    json!({ "content": [{ "type": "text", "text": denied_by_user_text("download_project", &detail) }], "isError": true }),
                );
            }

            // 1. 验证远程目录存在（通过 SFTP，支持 ssh/sftp 连接）
            let config = state.resolve_via_gui(conn_name, None)?;
            let handle = ssh::dial_and_authenticate(&state.app, &config, false).await?;
            let sftp = open_sftp_or_zmodem_hint(&handle).await?;
            let remote_path = std::path::Path::new(remote_dir);
            let dir_name = remote_path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("无法提取远程目录名")?;

            // 验证远程目录存在（通过 SFTP canonicalize）
            let _ = sftp
                .canonicalize(remote_dir)
                .await
                .map_err(|e| format!("远程目录不存在: {} ({})", remote_dir, e))?;

            // 2. 在服务器上打包到临时文件（用 Python tarfile 处理中文文件名）。
            // SECURITY: paths are passed via environment variables instead of
            // string interpolation — remote_dir can contain quotes/backslashes
            // that would otherwise break out of the old inline Python literal
            // into arbitrary code execution. The Python body itself uses only
            // double quotes so it can sit inside a single-quoted shell string.
            let tmp_tar = format!("/tmp/_dl_project_{}.tar.gz", dir_name);
            let tar_cmd = format!(
                // Delete any leftover from a previous run FIRST. The temp path
                // is deterministic, so without this a failed tar leaves the
                // previous run's archive in place — and since the download step
                // simply fetches whatever sits at that path, the user silently
                // gets a stale directory tree with a success message.
                "rm -f {} && MYTAR={} MYDIR={} python3 -c '{}' 2>&1",
                shell_quote(&tmp_tar),
                shell_quote(&tmp_tar),
                shell_quote(remote_dir),
                "import tarfile, os\n\
                 exclude = {\".venv\", \"venv\", \"__pycache__\", \".git\", \"node_modules\", \"dist\", \"build\", \"target\"}\n\
                 with tarfile.open(os.environ[\"MYTAR\"], \"w:gz\") as tf:\n\
                     for root, dirs, files in os.walk(os.environ[\"MYDIR\"]):\n\
                         dirs[:] = [d for d in dirs if d not in exclude and not d.startswith(\".\")]\n\
                         for f in files:\n\
                             if f.endswith(\".pyc\"): continue\n\
                             full = os.path.join(root, f)\n\
                             arcname = os.path.relpath(full, os.environ[\"MYDIR\"])\n\
                             tf.add(full, arcname=arcname)\n\
                 print(\"TAR_OK\")"
            );
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            // 用 ssh_exec 执行打包
            let ssh_config = state.resolve_via_gui(conn_name, Some("ssh"))?;
            let ssh_handle = ssh::dial_and_authenticate(&state.app, &ssh_config, false).await?;
            // Verify the remote tar actually succeeded before downloading it.
            // The old code slept 3s and moved on, so a missing python3, an
            // unreadable directory, or a tar slower than 3s still produced a
            // "✅ 下载成功" — over a stale or absent archive.
            let (code, out) = exec_collect(&ssh_handle, &tar_cmd, "远端打包", 600).await?;
            if code != 0 || !out.contains("TAR_OK") {
                let _ = ssh_handle
                    .disconnect(russh::Disconnect::ByApplication, "done", "en")
                    .await;
                return Err(format!(
                    "远端打包失败（退出码 {code}）——已中止下载，未解压任何内容。\n远端输出：\n{}",
                    out.trim()
                ));
            }
            let _ = ssh_handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            // 3. 用 SFTP 下载 tar.gz 到本地临时文件
            let local_tar = std::env::temp_dir().join(format!("_dl_project_{}.tar.gz", dir_name));
            let local_tar_str = local_tar.to_str().ok_or("临时路径无效")?;

            let sftp_config = state.resolve_via_gui(conn_name, None)?;
            let sftp_handle = ssh::dial_and_authenticate(&state.app, &sftp_config, false).await?;
            let sftp2 = open_sftp_or_zmodem_hint(&sftp_handle).await?;
            let remote_tar_size = sftp2.metadata(&tmp_tar).await.map(|m| m.len()).unwrap_or(0);
            let local_path = std::path::Path::new(local_dir);
            let parent = local_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            let parent = if parent.is_absolute() {
                parent.to_path_buf()
            } else {
                std::env::current_dir()
                    .map_err(|e| e.to_string())?
                    .join(parent)
            };
            std::fs::create_dir_all(&parent).map_err(|e| format!("创建父目录失败: {e}"))?;
            if let Some(free) = fs2_available_bytes(&parent) {
                if free < remote_tar_size.saturating_mul(2) {
                    let _ = sftp2.remove_file(&tmp_tar).await;
                    let _ = sftp_handle
                        .disconnect(russh::Disconnect::ByApplication, "done", "en")
                        .await;
                    return Err("本地可用空间不足（至少需要归档大小的两倍），未开始下载".into());
                }
            }
            sftp_download_file(&sftp2, &tmp_tar, local_tar_str).await?;
            let _ = sftp_handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            // 4. 清理服务器上的临时文件（dir_name 来自远端路径，需转义）
            let cleanup_config = state.resolve_via_gui(conn_name, Some("ssh"))?;
            let cleanup_handle =
                ssh::dial_and_authenticate(&state.app, &cleanup_config, false).await?;
            {
                let channel = cleanup_handle
                    .channel_open_session()
                    .await
                    .map_err(|e| format!("打开通道失败: {}", e))?;
                channel
                    .exec(true, format!("sudo rm -f {}", shell_quote(&tmp_tar)))
                    .await
                    .ok();
            }
            let _ = cleanup_handle
                .disconnect(russh::Disconnect::ByApplication, "done", "en")
                .await;

            // 5. 再检查本地目标与下载后的归档空间，然后逐条目校验并原子发布。
            let local_path = std::path::Path::new(local_dir);
            if local_path.exists() {
                let mut entries =
                    std::fs::read_dir(local_path).map_err(|e| format!("检查本地目录失败: {e}"))?;
                if entries.next().is_some() {
                    let _ = std::fs::remove_file(&local_tar);
                    return Err("本地目标目录非空，已拒绝覆盖。请选择新的空目录。".into());
                }
            }
            let tar_size = std::fs::metadata(&local_tar)
                .map_err(|e| format!("读取归档失败: {e}"))?
                .len();
            let free = fs2_available_bytes(&parent);
            if free.is_some_and(|n| n < tar_size.saturating_mul(2)) {
                let _ = std::fs::remove_file(&local_tar);
                return Err("本地可用空间不足（至少需要归档大小的两倍）".into());
            }
            let report = match mcp_transfer::extract_project_archive(
                std::path::Path::new(local_tar_str),
                local_path,
                100_000,
                10 * 1024 * 1024 * 1024,
                1024 * 1024 * 1024,
            ) {
                Ok(report) => report,
                Err(e) => {
                    let _ = std::fs::remove_file(&local_tar);
                    return Err(format!("安全解压失败: {e}"));
                }
            };
            let _ = std::fs::remove_file(&local_tar);
            Ok(
                json!({ "content": [{"type": "text", "text": format!("✅ 项目下载成功！\n远程: {}\n本地: {}\nSHA-256: {}", remote_dir, local_dir, report.sha256)}],
                "files": report.files, "directories": report.directories, "compressed_bytes": report.compressed_bytes,
                "uncompressed_bytes": report.uncompressed_bytes, "sha256": report.sha256, "local_dir": local_dir }),
            )
        }

        "zmodem_download" => zmodem_download_tool(state, args).await,

        "zmodem_upload" => zmodem_upload_tool(state, args).await,

        "zmodem_status" => {
            let task_id = args["task_id"].as_str().ok_or("缺少 task_id 参数")?;
            if state.task_store.get(task_id).is_ok() {
                return task_status_payload(state, task_id, args["cursor"].as_str());
            }
            // The doc on `evict_stale_tasks` says it runs "lazily on each
            // ssh_status/zmodem_status call", but only ssh_status actually
            // called it. A session that used ONLY zmodem_* — the documented
            // preferred transfer path — therefore kept every completed task,
            // including its full result payload, resident for the whole
            // process lifetime. Mirrors the ssh_status call site.
            evict_stale_tasks(&state.tasks);
            let task = {
                let tasks = state.tasks.lock().map_err(|e| e.to_string())?;
                tasks.get(task_id).cloned().ok_or_else(|| {
                    format!(
                        "未找到任务 {}。任务可能在 MCP 进程重启后丢失，或 task_id 错误。",
                        task_id
                    )
                })?
            };
            Ok(task.to_status_text(task_id))
        }

        "test_connection" => {
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            // Prefer an SSH connection for reachability probing: ssh exercises
            // the full dial + auth + channel path and is the most common probe
            // target. This also auto-disambiguates hosts saved as BOTH ssh and
            // sftp (e.g. "135.32.64.30") — the ssh entry wins instead of
            // erroring with "匹配到 2 条". If no ssh connection matches the
            // query, fall back to any type so ftp / local / sftp-only hosts
            // still work. A genuine ambiguity WITHIN the ssh type (two ssh
            // connections, same host) is still surfaced to the caller.
            let config = match state.resolve_via_gui(conn_name, Some("ssh")) {
                Ok(c) => c,
                Err(e) if e.contains("未找到") => state.resolve_via_gui(conn_name, None)?,
                Err(e) => return Err(e),
            };

            let result = match config.conn_type.as_str() {
                "ssh" | "sftp" => ssh::test_connection(&state.app, &config).await,
                "ftp" => ftp::test_connection(&config).await,
                "local" => local::test_connection(&config).await,
                _ => Err(format!("未知类型: {}", config.conn_type)),
            };

            match result {
                Ok(msg) => Ok(json!({ "content": [{ "type": "text", "text": msg }] })),
                Err(e) => Err(e),
            }
        }

        "screenshot_terminal" => {
            // The GUI owns the only thing that can capture a terminal screen:
            // the xterm DOM. This MCP process cannot reach it, so the capture
            // is delegated over the localhost IPC bridge — the same channel
            // exec_in_tab already uses. The GUI's `screenshot_terminal`
            // action emits an event to the frontend, which captures the tab's
            // xterm buffer to a PNG and saves it to the attachment directory,
            // then answers with the file path. Blocks until then (GUI-side
            // timeout 45s, ours 50s so we always read a real response).
            //
            // This used to return a "please click 📷 yourself" instruction —
            // the tool could not capture anything, which is exactly what the
            // user reported as "no return, no success signal".
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            // Optional filename tag. Sanitized + trimmed on the Rust side
            // (save_screenshot); here we only forward it, treating an empty
            // string as absent so the IPC payload stays a plain string.
            let label = args["label"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            // Any connection type is acceptable: a terminal tab exists for
            // ssh / sftp / local connections alike (the frontend picks one).
            let conn_id = state.find_connection_id(conn_name, None)?;
            let ep = read_gui_ipc_endpoint().ok_or_else(|| {
                "MyShell GUI 未运行（找不到 IPC 端口文件）。请先打开 MyShell 桌面应用，然后重试。".to_string()
            })?;
            let screenshot = send_gui_screenshot_command(&ep, &conn_id, label)?;
            let path = screenshot["path"].as_str().unwrap_or("").to_string();
            if args["return_image"].as_bool() == Some(true) {
                use base64::Engine as _;
                let bytes = std::fs::read(&path).map_err(|e| format!("读取截图失败: {e}"))?;
                let image = base64::engine::general_purpose::STANDARD.encode(bytes);
                let captured_at = std::fs::metadata(&path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| {
                        chrono::DateTime::<chrono::Utc>::from(std::time::UNIX_EPOCH + d)
                            .to_rfc3339()
                    })
                    .unwrap_or_else(|| "未知".into());
                return Ok(json!({
                    "content": [
                        {"type": "text", "text": format!("连接 [{conn_name}] 的终端截图，采集时间 {captured_at}，文件 {path}")},
                        {"type": "image", "data": image, "mimeType": "image/png"}
                    ],
                    "path": path, "connection": conn_name, "connection_id": conn_id,
                    "tab_id": screenshot["tab_id"], "captured_at": screenshot["captured_at"].as_str().unwrap_or(&captured_at),
                }));
            }
            Ok(json!({
                "content": [{ "type": "text", "text": format!("✅ 已为连接 [{conn_name}] 完成截图并保存：{path}") }],
                "path": path, "connection": conn_name, "connection_id": conn_id,
                "tab_id": screenshot["tab_id"], "captured_at": screenshot["captured_at"],
            }))
        }

        "open_in_gui" => {
            // Resolve the connection id via plaintext lookup — NO DEK needed.
            let conn_name = args["connection"].as_str().ok_or("缺少 connection 参数")?;
            let conn_id = state.find_connection_id(conn_name, None)?;
            // Also grab the plaintext record for the success message (name/conn_type).
            let db = state.app.db.lock().map_err(|e| e.to_string())?;
            let conns = db::get_all_connections_plaintext(&db).map_err(|e| e.to_string())?;
            drop(db);
            let info = conns.iter().find(|c| c.id == conn_id);

            // tab_type: "auto" (default) | "terminal" | "sftp".
            let tab_type = match args["tab_type"].as_str().unwrap_or("auto") {
                "terminal" => "terminal",
                "sftp" => "sftp",
                _ => "auto",
            };

            // Discover the GUI's IPC endpoint (port + auth token).
            let ep = read_gui_ipc_endpoint().ok_or_else(|| {
                "MyShell GUI 未运行（找不到 IPC 端口文件）。请先打开 MyShell 桌面应用，然后重试。".to_string()
            })?;

            // Send the open command over localhost TCP. The GUI focuses an
            // existing matching tab if one is open (focus_existing=true),
            // otherwise opens a new tab of the requested type.
            let result = send_gui_open_command(&ep, &conn_id, tab_type, true).map_err(|e| {
                format!(
                    "无法与 MyShell GUI 通信（{}）。请确认 MyShell 桌面应用正在运行。",
                    e
                )
            })?;

            if result {
                let conn_type = info.map(|c| c.conn_type.as_str()).unwrap_or("");
                let display_name = info.map(|c| c.name.as_str()).unwrap_or(conn_name);
                let kind = match tab_type {
                    "sftp" => "SFTP 文件浏览标签页",
                    "terminal" => "终端标签页",
                    _ => {
                        if conn_type == "sftp" {
                            "SFTP 文件浏览标签页"
                        } else {
                            "终端标签页"
                        }
                    }
                };
                Ok(json!({ "content": [{ "type": "text", "text": format!(
                    "✅ 已在 MyShell GUI 中打开连接 [{}] 的{}，窗口已聚焦到前台。若该连接已有打开的标签页，则直接切换过去（不重复打开）。用户现在可以直接交互操作。",
                    display_name, kind
                ) }] }))
            } else {
                Err("GUI 收到了命令但未能打开连接（可能连接配置有误）。".to_string())
            }
        }

        _ => {
            log_err(&format!("未知工具: {}", name));
            Err(format!("未知工具: {}", name))
        }
    }
}

/// Read the command confirmation rules from the JSON config file written by
/// the GUI (`<config_dir>/myshell/mcp-command-rules.json`). Returns the
/// built-in defaults if the file is missing or unparseable, so the MCP server
/// always has sane rules even on first run.
fn load_command_rules() -> command_rules::CommandRules {
    let mut path = match dirs::config_dir() {
        Some(d) => d,
        None => return command_rules::CommandRules::default(),
    };
    path.push("myshell");
    path.push("mcp-command-rules.json");
    match std::fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
        Err(_) => command_rules::CommandRules::default(),
    }
}

/// Run `channel` to completion, returning (stdout, stderr, exit_code).
/// (`shell_quote`, defined near the zmodem helpers, is the one canonical
/// quoting helper — reuse it, don't add a second one.)
/// Output is capped at `max` bytes per stream; the cap is reported by the
/// caller via its own `truncated` computation where it matters.
async fn collect_channel_output(
    channel: &mut russh::Channel<russh::client::Msg>,
    max: usize,
) -> (String, String, Option<u32>) {
    use russh::ChannelMsg;
    let mut stdout: Vec<u8> = Vec::new();
    let mut stderr: Vec<u8> = Vec::new();
    let mut exit_code: Option<u32> = None;
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Data { ref data }) => {
                if stdout.len() < max {
                    let room = max - stdout.len();
                    stdout.extend_from_slice(&data[..data.len().min(room)]);
                }
            }
            Some(ChannelMsg::ExtendedData { ref data, ext: 1 }) => {
                if stderr.len() < max {
                    let room = max - stderr.len();
                    stderr.extend_from_slice(&data[..data.len().min(room)]);
                }
            }
            Some(ChannelMsg::ExitStatus { exit_status }) => exit_code = Some(exit_status),
            Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
            Some(_) => {}
        }
    }
    (
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
        exit_code,
    )
}

// ============ GUI IPC client (open_in_gui) ============
//
// The GUI writes its IPC listener port to `<config_dir>/myshell/gui-ipc-port`
// on startup and deletes it on exit. We read that file to discover the port,
// then open a localhost TCP connection and send a one-line JSON command.

/// GUI IPC endpoint discovered from `<config_dir>/myshell/gui-ipc-port`.
/// File format: `"<port>\n<token>"` — the per-session random token the GUI
/// requires on every command (auth for the machine-reachable localhost
/// listener; the file itself is protected by user-profile ACLs). The token
/// line is absent in pre-token GUI versions — requests then omit the field,
/// which an old GUI accepts.
#[derive(Clone)]
struct GuiIpcEndpoint {
    port: u16,
    token: Option<String>,
}

/// Attach the auth token (when the GUI wrote one) to an IPC request.
fn ipc_cmd(ep: &GuiIpcEndpoint, mut v: Value) -> Value {
    if let Some(t) = &ep.token {
        v["token"] = Value::String(t.clone());
    }
    v
}

/// Render a failed `TcpStream::connect` to the GUI as an actionable message.
///
/// The raw error the caller used to see was Windows'
/// 「由于目标计算机积极拒绝，无法连接。(os error 10061)」 — with no hint that
/// this means the GUI died mid-session, and no `error_kind`, so a client that
/// branches on machine-readable codes classified it as `internal`.
///
/// `ensure_gui_running` already handles the stale-port-file case (delete +
/// relaunch). These four call sites connect DIRECTLY to an endpoint that was
/// validated moments earlier, so a refusal here means the GUI died between
/// the two connections — a crash, not a config problem. The message must say
/// that, name the symptom the user can verify (tasklist), and classify as
/// `connect_failed` so callers can retry once after reopening MyShell.
///
/// SECURITY: the classification comes from the error KIND, never from the
/// prose — same invariant as `GuiLaunchError::gui_reachable()`.
fn gui_ipc_connect_error(what: &str, e: &std::io::Error) -> String {
    use std::io::ErrorKind;
    let detail = match e.kind() {
        ErrorKind::ConnectionRefused => {
            "MyShell GUI 已退出或崩溃（IPC 连接被拒绝，os error 10061）。工具会自动尝试重启 GUI；若持续失败，请手动打开 MyShell 桌面应用后重试。"
        }
        ErrorKind::TimedOut => {
            "MyShell GUI 无响应（IPC 连接超时）——进程可能已挂起。请在任务管理器检查 myshell.exe，必要时重启 MyShell 后重试；不要启动第二个实例。"
        }
        ErrorKind::AddrNotAvailable | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => {
            "MyShell GUI 的 IPC 连接中断（进程可能在通信中途退出）。请重试一次；持续失败请重启 MyShell。"
        }
        _ => "无法连接 MyShell GUI 的 IPC 端口。请确认 MyShell 桌面应用正在运行后重试。",
    };
    format!("{}: {}", what, detail)
}

/// `error_kind` for a failed GUI IPC connect. Kept separate from the message
/// so the wire contract never depends on wording.
fn gui_ipc_connect_error_kind(e: &std::io::Error) -> &'static str {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::ConnectionRefused
        | ErrorKind::TimedOut
        | ErrorKind::AddrNotAvailable
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted => error_kind::CONNECT_FAILED,
        _ => error_kind::INTERNAL,
    }
}

fn read_gui_ipc_endpoint() -> Option<GuiIpcEndpoint> {
    let mut path = dirs::config_dir()?;
    path.push("myshell");
    path.push("gui-ipc-port");
    let raw = std::fs::read_to_string(&path).ok()?;
    let mut parts = raw.split_whitespace();
    let port = parts.next()?.parse::<u16>().ok()?;
    let token = parts.next().map(|s| s.to_string());
    Some(GuiIpcEndpoint { port, token })
}

/// Send an "open_connection" command to the GUI over localhost TCP and wait
/// for the one-line JSON response. Returns true if the GUI acknowledged
/// success (`{"ok":true}`), false otherwise.
///
/// `tab_type` is "auto" | "terminal" | "sftp". `focus_existing` tells the GUI
/// to switch to an already-open matching tab instead of opening a duplicate.
fn send_gui_open_command(
    ep: &GuiIpcEndpoint,
    connection_id: &str,
    tab_type: &str,
    focus_existing: bool,
) -> Result<bool, String> {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;

    let mut stream = TcpStream::connect(("127.0.0.1", ep.port))
        .map_err(|e| gui_ipc_connect_error("打开 MyShell GUI 连接失败", &e))?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .map_err(|e| format!("设置超时失败: {}", e))?;

    // Send the command as one NDJSON line.
    let cmd = ipc_cmd(
        ep,
        serde_json::json!({
            "action": "open_connection",
            "connection_id": connection_id,
            "tab_type": tab_type,
            "focus_existing": focus_existing,
        }),
    );
    writeln!(stream, "{}", cmd).map_err(|e| format!("发送命令失败: {}", e))?;
    stream.flush().map_err(|e| format!("flush 失败: {}", e))?;

    // Read the one-line response.
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader
        .read_line(&mut resp_line)
        .map_err(|e| format!("读取响应失败: {}", e))?;

    let resp: serde_json::Value = serde_json::from_str(resp_line.trim())
        .map_err(|e| format!("响应解析失败: {} (raw: {})", e, resp_line.trim()))?;

    Ok(resp["ok"].as_bool().unwrap_or(false))
}

/// Ask the GUI to capture a PNG screenshot of a connection's terminal tab and
/// save it to the attachment directory. Returns the absolute file path.
///
/// Timeout budget (both sides must agree, and ours must be the LARGER one):
///   frontend ≤30s to open a new tab + wait for the SSH connection
///   GUI IPC handler waits 45s for the frontend's answer
///   ours: 50s — so a healthy-but-slow capture always yields a REAL response
///   (`{ok:false,error}` or `{ok:true,path}`) instead of a socket timeout,
///   which the caller could not distinguish from a failure.
fn send_gui_screenshot_command(
    ep: &GuiIpcEndpoint,
    connection_id: &str,
    label: Option<&str>,
) -> Result<Value, String> {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;

    let mut stream = TcpStream::connect(("127.0.0.1", ep.port))
        .map_err(|e| gui_ipc_connect_error("截图时连接 MyShell GUI 失败", &e))?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(50)))
        .map_err(|e| format!("设置超时失败: {e}"))?;

    let cmd = ipc_cmd(
        &ep,
        serde_json::json!({
            "action": "screenshot_terminal",
            "connection_id": connection_id,
            // Optional filename tag (jump-host captures name the TARGET machine).
            // Empty string = absent; the frontend treats it as no label.
            "label": label.unwrap_or(""),
        }),
    );
    writeln!(stream, "{}", cmd).map_err(|e| format!("发送命令失败: {e}"))?;
    stream.flush().map_err(|e| format!("flush 失败: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader
        .read_line(&mut resp_line)
        .map_err(|e| format!("读取响应失败: {e}"))?;

    let resp: serde_json::Value = serde_json::from_str(resp_line.trim())
        .map_err(|e| format!("响应解析失败: {e} (raw: {})", resp_line.trim()))?;

    if resp["ok"].as_bool() == Some(true) {
        Ok(resp)
    } else {
        Err(resp["error"]
            .as_str()
            .unwrap_or("截图失败（未知错误）")
            .to_string())
    }
}

/// Ask the GUI to decrypt a connection's credentials and return the full
/// decrypted ConnectionConfig. The MCP server no longer holds the DEK or a
/// stored passphrase — this is the ONLY way to obtain credentials for
/// headless SFTP operations. Requires the GUI to be running and the vault
/// to be unlocked (user must have entered the master password in the GUI).
fn get_config_from_gui(conn_id: &str) -> Result<ConnectionConfig, String> {
    let ep = read_gui_ipc_endpoint().ok_or_else(|| {
        "MyShell GUI 未运行。请先打开 MyShell 桌面应用并输入主密码解锁保险库，然后重试。"
            .to_string()
    })?;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;
    let mut stream = TcpStream::connect(("127.0.0.1", ep.port))
        .map_err(|e| gui_ipc_connect_error("获取连接凭证时连接 MyShell GUI 失败", &e))?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .map_err(|e| format!("设置超时失败: {}", e))?;
    let cmd = ipc_cmd(
        &ep,
        serde_json::json!({
            "action": "get_connection_secrets",
            "connection_id": conn_id,
        }),
    );
    writeln!(stream, "{}", cmd).map_err(|e| format!("发送命令失败: {e}"))?;
    stream.flush().map_err(|e| format!("flush 失败: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader
        .read_line(&mut resp_line)
        .map_err(|e| format!("读取响应失败: {e}"))?;
    let resp: Value = serde_json::from_str(resp_line.trim())
        .map_err(|e| format!("响应解析失败: {e} (raw: {})", resp_line.trim()))?;
    if resp["ok"].as_bool() == Some(true) {
        let config: ConnectionConfig = serde_json::from_value(resp["config"].clone())
            .map_err(|e| format!("配置反序列化失败: {e}"))?;
        Ok(config)
    } else {
        let err = resp["error"].as_str().unwrap_or("未知错误");
        Err(err.to_string())
    }
}

// ============ GUI exec_in_tab (show_in_gui mode) ============

/// Ensure the MyShell GUI is running. If the IPC port file exists, VERIFY the
/// port actually responds (a crashed / force-killed GUI leaves a stale port
/// file behind, which used to make every tool call die with a confusing IPC
/// timeout). Otherwise, spawn `myshell.exe` from the same directory as this
/// MCP binary and poll for the port file to appear (up to 30s).
fn ensure_gui_running() -> Result<GuiIpcEndpoint, GuiLaunchError> {
    // Serialize the whole discover-or-launch sequence. Tool calls now run
    // concurrently, so three parallel calls on a not-yet-running GUI used to
    // each observe "no port file" and each spawn their own myshell.exe — the
    // later two hit the single-instance "覆盖启动?" dialog. One lock, one
    // launch; the others re-enter and find the file the winner just wrote.
    static GUI_LAUNCH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = GUI_LAUNCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    ensure_gui_running_locked()
}

/// Why the GUI could not be reached.
///
/// SECURITY: the caller uses `gui_reachable()` to decide whether the visible
/// confirmation dialog was ever on screen — which decides whether falling
/// back to a headless run is legitimate. That decision used to be made by
/// substring-matching the Chinese error text, which makes the *wording* of an
/// error message a load-bearing part of the confirmation gate: reword a string
/// and a dangerous command silently stops asking for confirmation. The
/// property now travels in the type instead of the prose.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GuiLaunchError {
    /// `myshell.exe` not found next to `myshell-mcp.exe` (not installed).
    NotInstalled(std::path::PathBuf),
    /// Could not resolve our own path / install directory.
    LocateFailed(String),
    /// The process exists but could not be spawned.
    SpawnFailed(String),
    /// Launched, but no IPC port file appeared within 30s.
    StartupTimeout,
    /// A listener is bound on the recorded port but does not answer IPC.
    /// The GUI may be alive-but-wedged; we must NOT start a second one.
    IpcUnresponsive,
    /// A myshell.exe process is alive, but there is no usable port file, so
    /// we have no IPC endpoint to talk to. Spawning another GUI would only
    /// trigger the single-instance guard and exit — so this is reported
    /// rather than retried in a loop.
    NoPortFile,
}

impl GuiLaunchError {
    /// True when a GUI process was confirmed up and answering IPC, i.e. the
    /// frontend was reachable and any confirmation dialog it would have shown
    /// actually got a chance to appear.
    fn gui_reachable(&self) -> bool {
        match self {
            // A bound-but-wedged GUI: nothing was shown, but we also must not
            // relaunch — treat as reachable so the headless fallback asks the
            // user rather than proceeding silently.
            //
            // NoPortFile is the same call: a GUI process exists (so we must
            // not start a second one), and no IPC dialog was shown — so the
            // headless fallback must not be taken either. Unreachable from
            // the caller's perspective but never silently executable.
            GuiLaunchError::IpcUnresponsive | GuiLaunchError::NoPortFile => true,
            // Everything else means we never got a working GUI.
            GuiLaunchError::NotInstalled(_)
            | GuiLaunchError::LocateFailed(_)
            | GuiLaunchError::SpawnFailed(_)
            | GuiLaunchError::StartupTimeout => false,
        }
    }
}

impl std::fmt::Display for GuiLaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GuiLaunchError::NotInstalled(p) => write!(
                f,
                "未找到 myshell.exe（期望位置: {}）。请手动打开 MyShell。",
                p.display()
            ),
            GuiLaunchError::LocateFailed(e) => write!(f, "无法定位自身路径或安装目录: {}", e),
            GuiLaunchError::SpawnFailed(e) => write!(f, "启动 myshell.exe 失败: {}", e),
            GuiLaunchError::StartupTimeout => {
                write!(f, "GUI 启动超时（30 秒内未就绪）。请手动打开 MyShell 后重试。")
            }
            GuiLaunchError::IpcUnresponsive => write!(
                f,
                "MyShell GUI 正在运行但 IPC 无响应（进程可能已挂起）。请在任务管理器中检查 myshell.exe，必要时手动重启 MyShell 后重试。"
            ),
            GuiLaunchError::NoPortFile => write!(
                f,
                "MyShell GUI 正在运行，但 IPC 端口文件（gui-ipc-port）缺失，无法建立连接。请完全退出 MyShell 后重新打开（任务管理器结束 myshell.exe 亦可），然后重试。"
            ),
        }
    }
}

fn ensure_gui_running_locked() -> Result<GuiIpcEndpoint, GuiLaunchError> {
    if let Some(ep) = read_gui_ipc_endpoint() {
        // Distinguish two failure modes by whether ANYTHING is listening:
        //
        //   connect refused  → the listener is gone, so the GUI process is
        //     gone too (its exit cleanup never ran — crash / task-manager
        //     kill). The port file is stale: remove it and relaunch. This
        //     is safe — a live GUI always has its listener bound.
        //
        //   connect ok but no IPC response → a process IS listening but not
        //     answering. Do NOT relaunch: blindly starting a second GUI would
        //     pop the "覆盖启动?" dialog and could force-kill the (possibly
        //     just busy) running instance, losing the user's open sessions.
        //     Surface an error and let the user decide.
        let listener_alive = std::net::TcpStream::connect(("127.0.0.1", ep.port)).is_ok();
        if listener_alive {
            if query_gui_vault_status(&ep).is_some() {
                return Ok(ep);
            }
            return Err(GuiLaunchError::IpcUnresponsive);
        }
        // No listener on the recorded port. Before deleting the file and
        // spawning, check whether a GUI process is actually alive: a live GUI
        // whose port file went missing (deleted externally, or lost to a
        // crash-race) must NOT get a second instance launched at it — the new
        // process would hit the single-instance guard and exit, so this call
        // would burn its whole 30s budget and report a misleading timeout
        // while the real cause is an unreachable port file.
        if gui_process_running() {
            log(&format!(
                "[gui] myshell.exe 正在运行但端口 {} 无监听，端口文件不可用 — 不重复启动 GUI",
                ep.port
            ));
            remove_gui_ipc_port_file(Some(ep.port));
            if let Some(ep) = wait_for_port_file_republish() {
                return Ok(ep);
            }
            return Err(GuiLaunchError::NoPortFile);
        }
        log(&format!(
            "[gui] 陈旧的 gui-ipc-port 文件（端口 {} 无监听）— 删除并重新启动 GUI",
            ep.port
        ));
        remove_gui_ipc_port_file(Some(ep.port));
    }

    // No port file at all (or it was just deleted as stale). A GUI process
    // may still be alive and healthy on a port nobody recorded — spawning a
    // second one in that state can only produce a single-instance rejection
    // that exits instantly, so this call would sit out the full 30s and then
    // report StartupTimeout while the user actually has a running GUI.
    // Report the real condition instead.
    if gui_process_running() {
        log("[gui] myshell.exe 正在运行但缺少 gui-ipc-port 文件 — 不重复启动 GUI");
        if let Some(ep) = wait_for_port_file_republish() {
            return Ok(ep);
        }
        return Err(GuiLaunchError::NoPortFile);
    }

    // Find myshell.exe — it lives in the same directory as myshell-mcp.exe.
    let mcp_exe =
        std::env::current_exe().map_err(|e| GuiLaunchError::LocateFailed(e.to_string()))?;
    let gui_exe = mcp_exe
        .parent()
        .ok_or_else(|| GuiLaunchError::LocateFailed("无法定位安装目录".to_string()))?
        .join("myshell.exe");

    if !gui_exe.exists() {
        return Err(GuiLaunchError::NotInstalled(gui_exe));
    }

    log(&format!("启动 GUI: {}", gui_exe.display()));
    std::process::Command::new(&gui_exe)
        .spawn()
        .map_err(|e| GuiLaunchError::SpawnFailed(e.to_string()))?;

    // Poll for the port file (GUI writes it on startup once the IPC listener
    // binds). Cap at 20s — the slowest observed cold start (WebView2 init) is
    // ~14s, and polling any longer would run into the ~30s budget most MCP
    // clients give a request, turning a diagnosable StartupTimeout into an
    // opaque client-side transport timeout.
    for _ in 0..40 {
        std::thread::sleep(std::time::Duration::from_millis(500));
        if let Some(ep) = read_gui_ipc_endpoint() {
            log(&format!("GUI 就绪，IPC port = {}", ep.port));
            return Ok(ep);
        }
    }
    Err(GuiLaunchError::StartupTimeout)
}

/// Compare a NUL-terminated wide process name from `PROCESSENTRY32W` against
/// a target name. Exact match only — `myshell.exe` must not match
/// `myshell-mcp.exe` (which is this very binary).
#[cfg(windows)]
fn exe_name_eq(a: *const u16, b: &[u16]) -> bool {
    if a.is_null() {
        return false;
    }
    // SAFETY: two bounds on the scan. (1) szExeFile is NUL-terminated inside
    // its [u16; 260] buffer per the API contract; test buffers passed here
    // are NUL-terminated too. (2) Regardless, we stop as soon as the name is
    // longer than `b` (such a name can never compare equal), so the deepest
    // index ever read is b.len() — 11 for our target — far inside the buffer.
    unsafe {
        let mut n = 0usize;
        while *a.add(n) != 0 {
            n += 1;
            if n > b.len() {
                return false;
            }
        }
        n == b.len() && (0..n).all(|i| *a.add(i) == b[i])
    }
}

/// Is a MyShell GUI process running right now?
///
/// The port file is the only channel we have to reach the GUI, and it is
/// written once at startup — so a live GUI whose file went missing is
/// invisible to us while the process itself is still detectable. Checking the
/// process table lets us tell "no GUI, safe to launch one" apart from "GUI is
/// up, but unreachable", which the old code conflated and answered by
/// launching a second instance that the single-instance guard instantly
/// rejects. That made every tool call burn its full 30s budget and then
/// report a misleading startup timeout.
///
/// Non-Windows: false (always launch) — same convention as the other
/// Windows-only probes in this file.
#[cfg(windows)]
fn gui_process_running() -> bool {
    use std::os::windows::ffi::OsStrExt;
    use winapi::um::tlhelp32::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    let target: Vec<u16> = std::ffi::OsStr::new("myshell.exe").encode_wide().collect();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == winapi::um::handleapi::INVALID_HANDLE_VALUE {
            // Can't tell — assume a GUI may be running so we never launch a
            // duplicate on an unknown state.
            return true;
        }
        // SAFETY: PROCESSENTRY32W is an all-zero-valid POD struct (pointers
        // are not dereferenced until Process32FirstW fills them); dwSize is
        // set immediately after, as the API requires.
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = false;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                if exe_name_eq(entry.szExeFile.as_ptr(), &target) {
                    found = true;
                    break;
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        winapi::um::handleapi::CloseHandle(snap);
        found
    }
}

#[cfg(not(windows))]
fn gui_process_running() -> bool {
    false
}

/// Delete the GUI's IPC port-discovery file — but ONLY if it still holds the
/// exact endpoint we judged stale.
///
/// The check is a compare-and-delete, not an unconditional remove. Between
/// "I read the file and found port P dead" and "I delete the file", the
/// GUI's watchdog may have re-published a FRESH, LIVE port (P2) — e.g. the
/// GUI was merely slow to bind, or another MCP instance raced us. An
/// unconditional delete would then destroy a healthy GUI's discovery file:
/// every later MCP call finds no port file, spawns a doomed second instance
/// and burns its whole budget. Deleting only the file that still names the
/// port we proved dead cannot touch a newer publication.
///
/// `stale_port` = the port we found with no listener. `None` means "no
/// endpoint to compare against" — then the file is left alone and the caller
/// reports the real condition (NoPortFile).
fn remove_gui_ipc_port_file(stale_port: Option<u16>) {
    let mut path = match dirs::config_dir() {
        Some(d) => d,
        None => return,
    };
    path.push("myshell");
    path.push("gui-ipc-port");
    remove_port_file_if_stale(&path, stale_port);
}

/// Compare-and-delete core of [`remove_gui_ipc_port_file`], with the target
/// path injected so the behavior can be tested against a temp dir instead of
/// the real `<config>/myshell/gui-ipc-port`.
fn remove_port_file_if_stale(path: &std::path::Path, stale_port: Option<u16>) {
    if let Some(port) = stale_port {
        // Re-read: if the file now names a DIFFERENT port, a newer
        // publication replaced ours — leave it untouched.
        if let Ok(raw) = std::fs::read_to_string(path) {
            let current = raw
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u16>().ok());
            if current != Some(port) {
                log(&format!(
                    "[gui] 端口文件已被更新（现为 {:?}，判定陈旧的为 {}）— 不删除",
                    current, port
                ));
                return;
            }
        }
    }
    let _ = std::fs::remove_file(path);
}

/// Wait briefly for a live GUI's port-file watchdog to re-publish
/// `gui-ipc-port`, then hand back the endpoint once it actually answers IPC.
///
/// GUI builds with the watchdog re-assert their port file every ~5s whenever
/// it is missing or no longer carries their token, so "GUI alive, file gone"
/// is a TRANSIENT state for them — waiting one watchdog cycle here recovers
/// it with no user action and no second instance. GUI builds without the
/// watchdog (e.g. installed 2.18.0) never republish, the ~7s wait simply
/// expires, and the caller reports NoPortFile exactly as before: degraded to
/// the pre-existing error, never worse.
fn wait_for_port_file_republish() -> Option<GuiIpcEndpoint> {
    for _ in 0..7 {
        std::thread::sleep(std::time::Duration::from_secs(1));
        if let Some(ep) = read_gui_ipc_endpoint() {
            if std::net::TcpStream::connect(("127.0.0.1", ep.port)).is_ok()
                && query_gui_vault_status(&ep).is_some()
            {
                log(&format!(
                    "[gui] 端口文件已由 GUI 看门狗重新发布（端口 {}）— 复用现有 GUI",
                    ep.port
                ));
                return Some(ep);
            }
        }
    }
    None
}

/// Query the GUI's vault state via localhost IPC. Returns:
///   Some((initialized, unlocked)) — got a valid response
///   None                           — GUI unreachable or malformed response
///
/// `initialized` = a vault salt file exists on disk (user has set up a master
/// password before). `unlocked` = the DEK is currently loaded in the GUI's
/// AppState (user has entered the master password this session).
fn ipc_request(ep: &GuiIpcEndpoint, cmd: Value) -> Option<Value> {
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", ep.port)).ok()?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(6)))
        .ok()?;
    writeln!(stream, "{}", ipc_cmd(ep, cmd)).ok()?;
    stream.flush().ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    serde_json::from_str(line.trim()).ok()
}

fn query_gui_vault_status(ep: &GuiIpcEndpoint) -> Option<(bool, bool)> {
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", ep.port)).ok()?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .ok()?;
    let cmd = ipc_cmd(ep, serde_json::json!({ "action": "vault_status" }));
    writeln!(stream, "{}", cmd).ok()?;
    stream.flush().ok()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    // The GUI always sets `ok=true` for vault_status (it can't fail short of
    // the IPC itself failing, which we handle via None above).
    let initialized = v["initialized"].as_bool().unwrap_or(false);
    let unlocked = v["unlocked"].as_bool().unwrap_or(false);
    Some((initialized, unlocked))
}

/// Path of the marker file that stores the user's chosen attachment directory.
///
/// Mirrors `main.rs::attachment_dir_setting_path` exactly — the GUI writes
/// this file, and the MCP server reads the same one. A separate copy of the
/// path logic is deliberate: the MCP binary must not depend on the GUI binary
/// being awake to learn a pure-local-disk fact, and a Tauri command round-trip
/// for a one-line file read would be strictly more machinery.
fn mcp_attachment_dir_setting_path() -> Option<std::path::PathBuf> {
    let mut path = dirs::config_dir()?;
    path.push("myshell");
    path.push("attachment-dir");
    Some(path)
}

/// Human-readable log directory for `mcp_health`. Never creates anything:
/// when logging is disabled this reports the intended path with a note, so the
/// user still learns where to look.
fn log_dir_display() -> String {
    match LOG_DIR.as_ref() {
        Some(d) => d.to_string_lossy().to_string(),
        None => dirs::config_dir()
            .map(|d| d.join("myshell").join("logs").to_string_lossy().to_string())
            .unwrap_or_else(|| "<无法定位配置目录>".to_string()),
    }
}

/// Ask the GUI to show a background `ssh_run` task's progress as a badge on
/// that connection's terminal tab.
///
/// WHY: `ssh_run` exists because a client's per-call budget is ~30s while the
/// job itself runs for minutes. The AI polls `ssh_status`, but the USER has no
/// window into it — they see an idle MyShell and no sign a 5-minute install is
/// in flight. The badge puts the phase (and byte count) on the tab they can
/// already see, which is the cheapest honest answer that doesn't fake a
/// terminal stream.
///
/// Fire-and-forget by design: a badge is a nicety, never a reason to fail a
/// task that is otherwise running fine. Any IPC failure is logged and dropped.
/// `clear` removes the badge (task finished / failed / cancelled).
///
/// SECURITY: the payload carries only a phase label and a byte count — no
/// command text, no host, no credentials. The connection id is already known
/// to the GUI (it owns the tab).
fn send_gui_task_progress(connection_id: &str, label: Option<&str>) {
    let Some(ep) = read_gui_ipc_endpoint() else {
        return;
    };
    use std::io::{BufRead, BufReader, Write};
    let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", ep.port)) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
    let cmd = ipc_cmd(
        &ep,
        serde_json::json!({
            "action": "exec_task_progress",
            "connection_id": connection_id,
            // null = clear the badge; a short phase string otherwise.
            "label": label,
        }),
    );
    if writeln!(stream, "{}", cmd).is_ok() {
        let _ = stream.flush();
        // Drain the one-line ack so the connection closes cleanly.
        let mut buf = String::new();
        let _ = BufReader::new(stream).read_line(&mut buf);
    }
}

/// Ask the GUI to bring its window (and thus the master-password gate) to the
/// front. Fire-and-forget: any failure is ignored — the error text we return
/// to the AI already tells the user what to do, focusing is just a courtesy.
fn send_gui_focus_unlock(ep: &GuiIpcEndpoint) {
    use std::io::{BufRead, BufReader, Write};
    let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", ep.port)) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
    let cmd = ipc_cmd(ep, serde_json::json!({ "action": "focus_unlock" }));
    if writeln!(stream, "{}", cmd).is_ok() {
        let _ = stream.flush();
        // Drain the one-line {"ok":true} response so the connection closes cleanly.
        let mut buf = String::new();
        let _ = BufReader::new(stream).read_line(&mut buf);
    }
}

/// How many times a parked tool call re-checks the vault while waiting for
/// the user to type the master password. 10 × 2s = 20s total — deliberately
/// UNDER the ~30s budget most MCP clients give one request, so the failure
/// path still returns a structured `vault_locked` error in time instead of
/// dying to a transport timeout (the failure mode that made the original
/// 30s poll, removed in 阶段 187, unrecoverable).
const VAULT_UNLOCK_WAIT_PROBES: usize = 10;
const VAULT_UNLOCK_WAIT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Outcome of the in-call unlock wait. Three states, not a bool: if the GUI
/// died mid-wait (every probe unreachable), reporting "still locked" would
/// send the user to type a password in a window that no longer exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnlockWaitOutcome {
    /// The vault got unlocked while we waited — this very call proceeds.
    Unlocked,
    /// Probes exhausted; the GUI stayed reachable and locked the whole time.
    StillLocked,
    /// Not one probe reached the GUI — it likely died mid-wait.
    Unreachable,
}

/// Sleep, then ask `probe` for the vault state; repeat until it reports
/// unlocked or `probes` runs out. `probe` is injected so the loop itself is
/// unit-testable without a live GUI (the GUI-backed closure is a one-liner
/// at the call site).
fn wait_for_unlock(
    probes: usize,
    interval: std::time::Duration,
    mut probe: impl FnMut() -> Option<(bool, bool)>,
) -> UnlockWaitOutcome {
    let mut ever_reachable = false;
    for _ in 0..probes {
        std::thread::sleep(interval);
        match probe() {
            Some((_, true)) => return UnlockWaitOutcome::Unlocked,
            Some(_) => ever_reachable = true,
            None => {}
        }
    }
    if ever_reachable {
        UnlockWaitOutcome::StillLocked
    } else {
        UnlockWaitOutcome::Unreachable
    }
}

/// Fail-fast-with-a-grace-period vault gate. Called at the top of every tool
/// handler that needs anything beyond task-status polling (ssh_exec, sftp_*,
/// list_connections, open_in_gui, screenshot_terminal, and the async
/// starters' pre-flight).
///
/// Behavior:
///   1. Ensure the GUI is running — AUTO-LAUNCH myshell.exe if it isn't
///      (waits up to 30s for the IPC port file while it boots).
///   2. Query the GUI's vault state ONCE (a few retries only to cover a
///      freshly launched GUI still binding its IPC listener).
///   3. Unlocked → Ok, proceed with the tool.
///      Not initialized → immediate actionable error (first-run setup is a
///      long flow; waiting for it inside the call is pointless).
///      Locked → focus the GUI so the password gate is in the user's face,
///      then WAIT IN-CALL for them to type the master password (up to
///      [VAULT_UNLOCK_WAIT_PROBES] probes). If they unlock, this very call
///      proceeds — the AI does not need to relay a "now retry" round-trip,
///      and the user never has to announce "我已经解锁了" (阶段 198).
///      If the wait expires, return the same structured error as before.
///
/// Why an in-call wait is now safe when 阶段 187 removed the old 30s poll:
/// the old poll was UNBOUNDED-in-spirit (30s) and burned the client's whole
/// request budget, so the outcome was always a transport timeout. The wait
/// below is capped at 20s — under the ~30s clients allow — so the failure
/// path still returns a structured `vault_locked` error in time, while the
/// success path (user unlocks while the AI's request is parked) now closes
/// the whole flow in ONE call. Each tools/call runs on its own tokio task
/// (阶段 185), so parked calls never block ssh_status or other connections.
fn ensure_vault_ready() -> Result<(), VaultGateError> {
    let ep = ensure_gui_running().map_err(|e| VaultGateError::GuiUnavailable(e.to_string()))?;

    // Right after auto-launch the IPC listener may need a moment; retry the
    // status query briefly before concluding the GUI is unreachable.
    let mut status = None;
    for _ in 0..5 {
        if let Some(s) = query_gui_vault_status(&ep) {
            status = Some(s);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }

    match status {
        Some((_, true)) => Ok(()),
        Some((false, _)) => Err(VaultGateError::NotInitialized),
        Some((true, false)) => {
            send_gui_focus_unlock(&ep);
            log("[vault] 保险库锁定 — 调用内等待用户解锁（最长 20 秒）");
            match wait_for_unlock(VAULT_UNLOCK_WAIT_PROBES, VAULT_UNLOCK_WAIT_INTERVAL, || {
                query_gui_vault_status(&ep)
            }) {
                UnlockWaitOutcome::Unlocked => {
                    log("[vault] 等待期间已解锁 — 继续执行本次调用");
                    return Ok(());
                }
                UnlockWaitOutcome::StillLocked => Err(VaultGateError::Locked),
                // GUI died mid-wait: "locked" would point the user at a
                // password window that no longer exists.
                UnlockWaitOutcome::Unreachable => Err(VaultGateError::IpcUnresponsive),
            }
        }
        None => Err(VaultGateError::IpcUnresponsive),
    }
}

/// Outcome of the vault gate, as a type rather than prose.
///
/// The `error_kind` returned to the caller (`vault_locked`) and the
/// `vault_state` hint are both derived from this variant, so a rewording can
/// never silently reclassify a gate failure — and `vault_status` can report
/// the same state to a polling caller without re-deriving it from text.
#[derive(Debug, Clone, PartialEq, Eq)]
enum VaultGateError {
    /// No working GUI at all (not installed / won't launch / wedged).
    GuiUnavailable(String),
    /// The GUI is up but has no vault configured yet.
    NotInitialized,
    /// Vault exists and the user has not entered the master password.
    Locked,
    /// GUI reachable at launch, then IPC stopped answering.
    IpcUnresponsive,
}

impl VaultGateError {
    /// Machine-readable state for the caller. `error_kind` stays `vault_locked`
    /// for all variants — from the caller's perspective the fix is always
    /// "the user must unlock in MyShell, then retry".
    fn state(&self) -> &'static str {
        match self {
            VaultGateError::Locked => "locked",
            VaultGateError::NotInitialized => "not_initialized",
            VaultGateError::GuiUnavailable(_) => "gui_unavailable",
            VaultGateError::IpcUnresponsive => "ipc_unresponsive",
        }
    }

    fn message(&self) -> String {
        match self {
            VaultGateError::GuiUnavailable(e) => format!(
                "MyShell GUI 未运行且无法自动启动：{}。请手动打开 MyShell 桌面应用，然后重试。",
                e
            ),
            VaultGateError::NotInitialized =>
                "保险库尚未初始化：请先在 MyShell GUI 中设置主密码（首次启动时会引导设置），然后重新调用此工具。"
                    .to_string(),
            VaultGateError::Locked =>
                "保险库未解锁：MyShell 窗口已置顶，本次调用已就地等待 20 秒仍未解锁。请在 MyShell 中输入主密码，然后重新调用此工具。"
                    .to_string(),
            VaultGateError::IpcUnresponsive =>
                "无法查询 MyShell GUI 的保险库状态（IPC 无响应）。请确认 MyShell 桌面应用正在运行后重试。"
                    .to_string(),
        }
    }
}

impl std::fmt::Display for VaultGateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message())
    }
}

/// Tracked variant: the GUI acknowledges immediately and owns execution
/// updates. `None` means ssh_exec's original bounded wait; `Some` is an
/// already registered ssh_run task id.
async fn exec_in_gui_tracked(
    conn_name: &str,
    command: &str,
    timeout: u64,
    state: &McpState,
    task_id: Option<&str>,
    max_runtime_secs: u64,
    idle_timeout_secs: u64,
) -> Result<Value, GuiExecError> {
    let task_id = match task_id {
        Some(id) => id.to_string(),
        None => unique_task_id("gui"),
    };
    let conn_id = state.find_connection_id(conn_name, Some("ssh"))?;
    if task_id.starts_with("gui-") {
        register_durable_task(
            state,
            &task_id,
            "exec_gui",
            conn_name,
            Some(conn_id.clone()),
            "confirming",
        )?;
    }
    let ep = ensure_gui_running()?;
    let started = std::time::Instant::now();
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", ep.port))
        .map_err(|e| gui_ipc_connect_error("连接 GUI 失败", &e))?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    let cmd = ipc_cmd(
        &ep,
        json!({
            "action": "exec_in_tab", "connection_id": conn_id, "command": command,
            "timeout": timeout, "task_id": task_id, "session_allowed": session_allowed(),
            "max_runtime_secs": max_runtime_secs, "idle_timeout_secs": idle_timeout_secs,
            "client_pid": std::process::id(),
        }),
    );
    {
        use std::io::Write;
        writeln!(stream, "{cmd}").map_err(|e| GuiExecError {
            message: e.to_string(),
            command_sent: false,
            elapsed_ms: 0,
            gui_reachable: true,
        })?;
        stream.flush().map_err(|e| GuiExecError {
            message: e.to_string(),
            command_sent: true,
            elapsed_ms: 0,
            gui_reachable: true,
        })?;
    }
    use std::io::BufRead;
    let mut line = String::new();
    std::io::BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|e| GuiExecError {
            message: e.to_string(),
            command_sent: true,
            elapsed_ms: started.elapsed().as_millis() as u64,
            gui_reachable: true,
        })?;
    let ack: Value = serde_json::from_str(line.trim()).map_err(|e| GuiExecError {
        message: e.to_string(),
        command_sent: true,
        elapsed_ms: started.elapsed().as_millis() as u64,
        gui_reachable: true,
    })?;
    if ack["ok"].as_bool() != Some(true) {
        return Err(GuiExecError {
            message: ack["error"].as_str().unwrap_or("GUI 拒绝任务").into(),
            command_sent: false,
            elapsed_ms: started.elapsed().as_millis() as u64,
            gui_reachable: true,
        });
    }
    if task_id.starts_with("gui-") {
        let record = state
            .task_store
            .wait(&task_id, std::time::Duration::from_secs(timeout))
            .map_err(|e| GuiExecError {
                message: e,
                command_sent: true,
                elapsed_ms: started.elapsed().as_millis() as u64,
                gui_reachable: true,
            })?;
        if !record.status.is_terminal() {
            let mut payload =
                task_status_payload(state, &task_id, None).map_err(|e| GuiExecError {
                    message: e,
                    command_sent: true,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    gui_reachable: true,
                })?;
            let _ = state
                .task_store
                .patch(&task_id, |r| r.possible_remote_still_running = true);
            payload["timed_out"] = json!(true);
            payload["wait_timed_out"] = json!(true);
            payload["possible_remote_still_running"] = json!(true);
            payload["isError"] = json!(true);
            payload["error_kind"] = json!(error_kind::TIMEOUT);
            return Ok(payload);
        }
        return task_status_payload(state, &task_id, None).map_err(|e| GuiExecError {
            message: e,
            command_sent: true,
            elapsed_ms: started.elapsed().as_millis() as u64,
            gui_reachable: true,
        });
    }
    Ok(json!({"task_id": task_id, "status": "running"}))
}

/// Send an "exec_in_tab" command to the GUI: run `command` in a visible
/// terminal tab for `connection_id`, block until the GUI returns the result
/// (stdout + exit_code), and format it as an MCP tool response.
///
/// This is the "show_in_gui" path for ssh_exec. The GUI opens a tab, sends the
/// command + a sentinel marker to the PTY, captures the output, and sends it
/// back over the IPC connection.

/// Failure from the GUI-side exec path, carrying whether the command had
/// ALREADY been written to the terminal when it failed.
///
/// This distinction is load-bearing: the GUI sends `sshSend(command + "\n")`
/// first and only then can report failure (hard timeout, lost sentinel, IPC
/// teardown). Re-running the command headlessly in that case executes it a
/// SECOND time, invisibly — the user watches one command in the visible tab
/// while an identical one runs behind their back.
#[derive(Debug)]
struct GuiExecError {
    message: String,
    command_sent: bool,
    /// Wall-clock time spent inside `exec_in_gui_tab` before the failure —
    /// lets the caller tell "failed instantly" from "failed after burning the
    /// whole timeout", which decides whether retrying is worthwhile.
    elapsed_ms: u64,
    /// Whether a working GUI was confirmed up when this failed. SECURITY:
    /// this gates the headless fallback — `false` means the visible
    /// confirmation dialog could not have appeared, so falling back is only
    /// legitimate for commands that would not have needed one. Derived from
    /// the error TYPE (never from its wording).
    gui_reachable: bool,
}

impl From<GuiLaunchError> for GuiExecError {
    fn from(e: GuiLaunchError) -> Self {
        let gui_reachable = e.gui_reachable();
        GuiExecError {
            message: e.to_string(),
            command_sent: false,
            elapsed_ms: 0,
            gui_reachable,
        }
    }
}

impl From<String> for GuiExecError {
    /// Every `?` inside `exec_in_gui_tab` fails BEFORE the command can reach
    /// the terminal (connection lookup, GUI auto-start, TCP connect, write,
    /// response read). `command_sent` therefore stays false — which is exactly
    /// what keeps a headless retry legitimate for those paths.
    fn from(message: String) -> Self {
        GuiExecError {
            message,
            command_sent: false,
            elapsed_ms: 0,
            // Every `?` that produces a plain String runs AFTER
            // ensure_gui_running succeeded, so the frontend was reachable and
            // could have shown its dialog.
            gui_reachable: true,
        }
    }
}

// ============ ZMODEM (lrzsz) helpers ============
//
// These two tools (zmodem_download / zmodem_upload) provide ZMODEM file
// transfers against the remote `sz` / `rz` programs — useful when the SFTP
// subsystem isn't available (restricted shells, jump hosts, embedded devices).
// They open a real interactive SSH session (PTY), invoke `sz`/`rz`, and drive
// the ZMODEM protocol via the core library's `zmodem_rx` (download) /
// `zmodem_tx` (upload) state machines.
//
// Both reuse the GUI-vault credential flow: the MCP server never holds the DEK;
// `resolve_via_gui` asks the running GUI to decrypt the connection config.

/// A captured terminal event used to coordinate the ZMODEM state machines with
/// the SSH channel reader (`ssh::connect`'s background task, which emits events
/// via the `EventSink`).
#[derive(Clone, Debug)]
#[allow(dead_code)]
enum ZmodemEvent {
    /// Raw bytes produced by the remote (sz/rz) — feed into the state machine.
    Raw(Vec<u8>),
    /// `zmodem_start`: the reader detected ZRINIT (upload) or a sz offer
    /// (download). For uploads this is the cue to hand the local file to the
    /// reader's NATIVE pump (the fast path the GUI uses).
    Start { direction: String },
    /// A file offer from remote `sz` (download): { name, size }.
    Offer { name: String, size: u64 },
    /// Progress: { bytes_transferred, bytes_total }. Currently informational
    /// only — the driver loops don't act on it (throughput comes back via the
    /// sender's own Progress events for uploads). Kept for future surfacing.
    #[allow(dead_code)]
    Progress { transferred: u64, total: u64 },
    /// A file finished downloading.
    FileComplete { name: String, bytes: u64 },
    /// The remote signaled the ZMODEM session has ended.
    End,
    /// A protocol error.
    Error(String),
    /// Plain terminal output (sz/rz error text, shell noise). Captured so we
    /// can include it in a diagnostic on failure (e.g. "lrzsz not installed").
    Terminal(Vec<u8>),
    /// The underlying SSH session closed.
    Closed,
}

/// `EventSink` that funnels every ssh.rs event into an mpsc channel as a
/// `ZmodemEvent`. Built per-tool-invocation; dropped when the tool returns.
struct McpZmodemSink {
    tx: std::sync::Mutex<tokio::sync::mpsc::UnboundedSender<ZmodemEvent>>,
}

impl McpZmodemSink {
    fn new(tx: tokio::sync::mpsc::UnboundedSender<ZmodemEvent>) -> Self {
        Self {
            tx: std::sync::Mutex::new(tx),
        }
    }
}

impl EventSink for McpZmodemSink {
    fn emit_raw(&self, event: &str, payload: Value) {
        // Only low-frequency, decision-bearing events are logged. The byte
        // firehose (zmodem_raw / ssh_output) and per-chunk progress used to be
        // logged verbatim — 1332 progress lines in one session, and a
        // `bytesTransferred` line per network chunk on top; that noise is what
        // made the old mcp.log unreadable when diagnosing a failure. Start /
        // offer / file-complete / end / error still land, and those are the
        // ones a transfer post-mortem actually needs.
        match event {
            "zmodem_raw" | "ssh_output" | "zmodem_progress" => {}
            _ => {
                let preview = format!("{}", payload);
                log(&format!("[McpZmodemSink] event={} {}", event, preview));
            }
        }

        let parsed = match event {
            "zmodem_raw" => payload["data"].as_array().map(|arr| {
                let bytes: Vec<u8> = arr
                    .iter()
                    .filter_map(|v| v.as_u64().map(|n| n as u8))
                    .collect();
                ZmodemEvent::Raw(bytes)
            }),
            "zmodem_start" => Some(ZmodemEvent::Start {
                direction: payload["direction"].as_str().unwrap_or("").to_string(),
            }),
            "zmodem_offer" => Some(ZmodemEvent::Offer {
                name: payload["fileName"]
                    .as_str()
                    .unwrap_or("unknown")
                    .to_string(),
                size: payload["fileSize"].as_u64().unwrap_or(0),
            }),
            "zmodem_progress" => Some(ZmodemEvent::Progress {
                transferred: payload["bytesTransferred"].as_u64().unwrap_or(0),
                total: payload["bytesTotal"].as_u64().unwrap_or(0),
            }),
            "zmodem_file_complete" => Some(ZmodemEvent::FileComplete {
                name: payload["fileName"].as_str().unwrap_or("").to_string(),
                bytes: payload["bytesWritten"].as_u64().unwrap_or(0),
            }),
            "zmodem_end" => Some(ZmodemEvent::End),
            "zmodem_error" => Some(ZmodemEvent::Error(
                payload["message"]
                    .as_str()
                    .unwrap_or("zmodem error")
                    .to_string(),
            )),
            "ssh_output" => payload["data"].as_array().map(|arr| {
                let bytes: Vec<u8> = arr
                    .iter()
                    .filter_map(|v| v.as_u64().map(|n| n as u8))
                    .collect();
                ZmodemEvent::Terminal(bytes)
            }),
            "ssh_closed" => Some(ZmodemEvent::Closed),
            _ => None,
        };
        if let Some(ev) = parsed {
            // best-effort send — if the receiver was dropped (tool returned),
            // there's nobody to handle the event anyway.
            let _ = self.tx.lock().map(|tx| tx.send(ev));
        }
    }
}

/// Sanitize an untrusted `sz -r` offer name ("dir/sub/file.txt") into a safe
/// RELATIVE path under the local dir. Each segment is cleaned of characters
/// illegal on Windows (':' → '_', so drive letters and NTFS alternate data
/// streams are neutralized); traversal (".", "..", absolute prefixes, empty)
/// segments are dropped so the tree can never escape `local_dir`. Returns
/// None if nothing usable remains.
fn sanitize_relative_path(name: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for raw in name.split(['/', '\\']) {
        let cleaned: String = raw
            .chars()
            .map(|c| match c {
                '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
                c if (c as u32) < 0x20 => '_',
                c => c,
            })
            .collect();
        // Trim edges (Windows quirk: trailing dots/spaces are ignored by the
        // filesystem but defeat the ".." check below).
        let cleaned = cleaned.trim().trim_end_matches(['.', ' ']);
        if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
            continue;
        }
        parts.push(cleaned.to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(std::path::MAIN_SEPARATOR_STR))
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_relative_path;
    use super::TransferProgress;
    use super::{
        compose_line, open_log, prune_old_logs, strip_ansi, write_line, LogFiles, LOG_LINE_MAX,
    };
    use serde_json::Value;

    /// 调用方反馈的头号问题：JSON 转义。`command_b64` 必须能在不破坏任何字符的
    /// 前提下还原 shell 命令 —— 尤其是引号、反斜杠、`$` 与花括号。
    #[test]
    fn base64_command_round_trips_awkward_shell() {
        use super::decode_command_b64;
        use base64::Engine as _;
        let original = r#"grep -n 'HeartbeatThread\|Controller' /x.conf; awk '{for(i=2;i<=NF;i++) print $i}' | sed 's/\$$//'"#;
        let b64 = base64::engine::general_purpose::STANDARD.encode(original.as_bytes());
        assert_eq!(decode_command_b64(&b64).unwrap(), original);
        // 空白/换行容错（调用方常按 76 列折行）
        let wrapped = format!("{}\n{}", &b64[..10], &b64[10..]);
        assert_eq!(decode_command_b64(&wrapped).unwrap(), original);
        // 非法输入必须报错而不是静默给空串
        assert!(decode_command_b64("not base64!!!").is_err());
    }

    /// 采集层剥 ANSI：CSI 颜色、OSC 标题/超链接、裸 ESC 全清掉，中文与
    /// 制表/换行必须原样保留（AI 读的是内容，不是终端渲染）。
    #[test]
    fn strip_ansi_removes_escapes_but_keeps_text() {
        let cases = [
            ("\u{1b}]0;ustc@bigdata62:~\u{7}$ ls", "$ ls"),
            ("\u{1b}[01;31m\u{1b}[K60018\u{1b}[m\u{1b}[K", "60018"),
            ("\u{1b}]8;;http://x/y\u{1b}\\link\u{1b}]8;;\u{1b}\\", "link"),
            ("中文\t保留\n第二行", "中文\t保留\n第二行"),
            ("no escapes at all", "no escapes at all"),
        ];
        for (input, want) in cases {
            assert_eq!(strip_ansi(input), want, "input={input:?}");
        }
    }

    fn tool<'a>(defs: &'a Value, name: &str) -> &'a Value {
        defs["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("{name} 未定义"))
    }

    fn required(schema: &Value) -> Vec<&str> {
        schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect()
    }

    fn assert_one_of(schema: &Value, expected: &[&str]) {
        let alternatives = schema["anyOf"].as_array().unwrap();
        assert_eq!(
            alternatives.len(),
            expected.len(),
            "anyOf 分支数不符: {schema}"
        );
        for required_keys in expected {
            assert!(
                alternatives.iter().any(|branch| {
                    required(branch)
                        .into_iter()
                        .collect::<std::collections::BTreeSet<_>>()
                        == required_keys.split_whitespace().collect()
                }),
                "anyOf 缺少分支 [{required_keys}]: {schema}"
            );
        }
    }

    /// `mcp_health` 必须是「调用方可预检」的探针，而不是又一个需要保险库
    /// 解锁才能用的工具 —— 锁定时恰恰最需要它。detailed 只能扩大诊断信息，
    /// 不能变成调用方必须提供的连接信息；豁免必须覆盖实际调用路径。
    #[test]
    fn mcp_health_is_a_gate_exempt_preflight_probe() {
        let defs = super::tool_definitions();
        let t = tool(&defs, "mcp_health");
        let schema = &t["inputSchema"];
        assert!(required(schema).is_empty(), "mcp_health 不得有必填参数");
        let props = schema["properties"].as_object().unwrap();
        let detailed = &props["detailed"];
        assert_eq!(detailed["type"], "boolean", "detailed 必须是布尔开关");
        assert_eq!(detailed["default"], false, "详细诊断不得成为默认行为");
        let desc = t["description"].as_str().unwrap_or("");
        for needle in [
            "gui_running",
            "ipc_responsive",
            "vault_state",
            "attachment_dir_configured",
            "detailed=true",
            "WHEN TO USE",
            "WHEN NOT TO USE",
        ] {
            assert!(desc.contains(needle), "mcp_health 描述缺少 {needle}");
        }
        // 不得泄漏连接元数据的承诺要写在描述里
        assert!(
            desc.contains("NO connection names"),
            "应声明不暴露连接元数据"
        );
    }

    /// 附件目录未配置时 mcp_health 的 ready 必须为 false，且不得把不存在的
    /// 路径当成已配置上报（截图与批量落盘都依赖它）。
    #[test]
    fn mcp_health_reports_unconfigured_attachment_dir() {
        use super::mcp_attachment_dir_setting_path;
        // 只验证读取契约：路径形态稳定（GUI 写、MCP 读同一个文件），以及
        // 「文件缺失 ⇒ 未配置」不会被误判成已配置。
        let p = mcp_attachment_dir_setting_path();
        if let Some(p) = p {
            assert!(
                p.ends_with("attachment-dir"),
                "附件目录标记文件路径应与 GUI 一致: {}",
                p.display()
            );
        }
        // 一个必然不存在的临时文件：读出来必须走「未配置」分支
        let missing =
            std::env::temp_dir().join(format!("myshell-mcp-noattach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        let configured = std::fs::read_to_string(&missing)
            .ok()
            .map(|raw| !raw.trim().is_empty())
            .unwrap_or(false);
        assert!(!configured, "缺失/空文件不得判为已配置");
    }

    /// SFTP 握手重试的判据：只有超时形态重试，权限拒绝/子系统不存在一律不重试
    /// （重试只会把同样的答案晚一倍时间送回，白耗调用预算）。
    #[test]
    fn sftp_retry_only_on_timeout_shaped_failures() {
        use super::sftp_open_failure_is_retryable;
        // 用户实测的那条：SFTP 会话失败: Timeout
        assert!(sftp_open_failure_is_retryable("SFTP 会话失败: Timeout"));
        assert!(sftp_open_failure_is_retryable(
            "SFTP session init failed: Timed out"
        ));
        assert!(sftp_open_failure_is_retryable("连接超时"));
        // 这些是确定性拒绝：主机没有 sftp-server、或策略禁止 —— 不该重试
        for msg in [
            "SFTP 子系统失败: subsystem request failed",
            "Permission denied",
            "Connection refused",
            "SFTP 通道失败: channel open failed",
        ] {
            assert!(!sftp_open_failure_is_retryable(msg), "{msg} 不应触发重试");
        }
    }

    /// GUI 崩溃时（IPC 连接被拒绝）必须给出可读原因 + 可机器读取的分类，
    /// 而不是把 Windows 的 `os error 10061` 原样抛给调用方。
    /// 分类必须来自错误**种类**而非文案 —— 与 gui_reachable 同一条不变量。
    #[test]
    fn gui_ipc_connect_errors_are_actionable_and_typed() {
        use super::{error_kind, gui_ipc_connect_error, gui_ipc_connect_error_kind};
        use std::io::ErrorKind;

        let refused = std::io::Error::from(ErrorKind::ConnectionRefused);
        let msg = gui_ipc_connect_error("打开连接失败", &refused);
        // 必须点名「GUI 已退出或崩溃」，并给出用户可验证的动作
        assert!(msg.contains("GUI 已退出或崩溃"), "应说明根因: {msg}");
        assert!(
            msg.contains("任务管理器") || msg.contains("重启"),
            "应给可执行动作: {msg}"
        );
        // 10061 是 Windows 用户已经见过的错误码，作为可自查锚点保留；
        // 但不允许它成为**唯一**信息（那正是修复前的形态）。
        assert!(
            msg.contains("10061") && msg.len() > 40,
            "应带错误码锚点且附原因与动作: {msg}"
        );
        assert_eq!(
            gui_ipc_connect_error_kind(&refused),
            error_kind::CONNECT_FAILED
        );

        // 挂起（连上但不应答）与拒绝必须给不同指引
        let timed_out = std::io::Error::from(ErrorKind::TimedOut);
        let msg2 = gui_ipc_connect_error("x", &timed_out);
        assert!(msg2.contains("挂起"), "超时应提示挂起: {msg2}");
        assert_ne!(msg, msg2, "两种失败模式不得共用同一段文案");
        assert_eq!(
            gui_ipc_connect_error_kind(&timed_out),
            error_kind::CONNECT_FAILED
        );

        // 其它 IO 错误归 internal，不得冒充 connect_failed
        let other = std::io::Error::from(ErrorKind::PermissionDenied);
        assert_eq!(gui_ipc_connect_error_kind(&other), error_kind::INTERNAL);
    }

    /// `ssh_run` 的 GUI 角标要靠 task entry 上的 conn_id 寻址 —— 从人可读的
    /// `description`（"[连接名] 命令…"）反解析连接名会把展示字符串变成控制流：
    /// 改一下描述格式，ssh_cancel 就清不掉角标了。这里锁住「conn_id 独立于
    /// description 存储」这件事。
    #[test]
    fn exec_task_carries_conn_id_independent_of_description() {
        let with = super::TransferTask::with_conn_id(
            "exec",
            "[prod-db] apt upgrade".to_string(),
            Some("conn-uuid-1".to_string()),
            0,
        );
        assert_eq!(with.conn_id.as_deref(), Some("conn-uuid-1"));
        // 描述怎么改都不影响寻址
        assert_eq!(with.description, "[prod-db] apt upgrade");

        // zmodem 任务没有 conn_id（本阶段不给传输任务上角标）—— 必须能表达
        // 「没有」，而不是被迫塞个空串进去。
        let without = super::TransferTask::new("download", "x → y".to_string(), 0);
        assert!(without.conn_id.is_none(), "zmodem 任务不应带 conn_id");
    }

    /// 批量工具允许两种形态：connections + 统一 command/command_b64，或
    /// targets + 每台自己的命令。两种都不能被 required 误拒；timeout 仍是
    /// **每台**预算，而不是整批预算。
    #[test]
    fn exec_many_schema_contract() {
        let defs = super::tool_definitions();
        let t = tool(&defs, "ssh_exec_many");
        let schema = &t["inputSchema"];
        assert!(
            schema.get("required").is_none(),
            "connections 只属于统一命令分支，不得成为全局必填: {schema}"
        );
        assert_one_of(
            schema,
            &["connections command", "connections command_b64", "targets"],
        );
        let props = schema["properties"].as_object().unwrap();
        assert_eq!(
            props["connections"]["type"], "array",
            "connections 必须是数组"
        );
        assert_eq!(props["connections"]["items"]["type"], "string");
        assert_eq!(props["targets"]["type"], "array");
        let target = &props["targets"]["items"];
        assert_eq!(target["type"], "object");
        assert_eq!(required(target), vec!["connection"]);
        assert_one_of(target, &["command", "command_b64"]);
        assert_eq!(target["properties"]["connection"]["type"], "string");
        assert_eq!(target["properties"]["command"]["type"], "string");
        assert_eq!(target["properties"]["command_b64"]["type"], "string");
        let timeout_desc = props["timeout"]["description"].as_str().unwrap_or("");
        assert!(
            timeout_desc.contains("PER HOST") || timeout_desc.contains("每台"),
            "timeout 说明必须点明按单台计: {timeout_desc}"
        );
        // 部分失败是正常结果，必须在描述里说清，否则调用方会把「一台连不上」
        // 当成整个批次失败而重跑全部。
        let desc = t["description"].as_str().unwrap_or("");
        assert!(
            desc.contains("PARTIAL FAILURE IS NORMAL"),
            "应说明部分失败是正常结果"
        );
        assert!(desc.contains("ONE confirmation"), "应说明一次确认覆盖整批");
    }

    /// 文件名段清洗：连接名带 `user@host` 与组路径，Windows 禁字符必须被替换，
    /// 且空结果必须有兜底（不能生成一个空文件名）。
    #[test]
    fn batch_log_filenames_are_safe_and_readable() {
        use super::sanitize_filename_segment;
        // 可读性优先：不是哈希，人能认出是哪台
        assert_eq!(
            sanitize_filename_segment("ias@135.32.64.34"),
            "ias@135.32.64.34"
        );
        assert_eq!(
            sanitize_filename_segment("/production/prod-db"),
            "_production_prod-db"
        );
        // Windows 禁字符逐个替换，不是整段丢弃
        assert_eq!(sanitize_filename_segment("a:b*c?d"), "a_b_c_d");
        // 空 / 纯禁字符必须有兜底名
        assert_eq!(sanitize_filename_segment(""), "unnamed");
        assert_eq!(sanitize_filename_segment("///"), "___");
        // 超长组路径要截断，避免超出文件系统单段长度上限
        let long = "x".repeat(300);
        assert!(sanitize_filename_segment(&long).chars().count() <= 80);
    }

    /// 错误分类要落在正确的机器可读类别上 —— 调用方靠它分支，不靠中文散文。
    #[test]
    fn classify_error_maps_known_failures() {
        use super::{classify_error, error_kind};
        assert_eq!(
            classify_error("⛔ 用户已拒绝高危操作：ssh_exec"),
            error_kind::USER_DENIED
        );
        assert_eq!(
            classify_error("保险库未解锁：..."),
            error_kind::VAULT_LOCKED
        );
        assert_eq!(
            classify_error("bash: dmesg: Permission denied"),
            error_kind::PERMISSION_DENIED
        );
        assert_eq!(
            classify_error("Interactive authentication required. polkit"),
            error_kind::PERMISSION_DENIED
        );
        assert_eq!(
            classify_error("命令超时（60秒未完成）"),
            error_kind::TIMEOUT
        );
        assert_eq!(classify_error("exec timeout (60s)"), error_kind::TIMEOUT);
        assert_eq!(
            classify_error("上一条命令仍在该服务器的终端中执行。"),
            error_kind::BUSY
        );
        assert_eq!(
            classify_error("会话已断开且重连失败：..."),
            error_kind::CONNECTION_LOST
        );
        assert_eq!(
            classify_error("缺少 connection 参数"),
            error_kind::BAD_REQUEST
        );
        assert_eq!(classify_error("无法提取文件名"), error_kind::INTERNAL);
        // 顺序敏感：权限拒绝消息里若也含「超时」二字，必须仍判成权限类别
        assert_eq!(
            classify_error("Permission denied（读取超时）"),
            error_kind::PERMISSION_DENIED
        );
    }

    /// `screenshot_terminal` 必须真的是 IPC 背书的截图工具，而不是「回一段
    /// 文字让用户自己点 📷」的假实现 —— 后者真实存在过（阶段 63 的诚实告知
    /// 方案），用户反馈「没有任何返回、没有成功提示」，阶段 253 接通了 GUI
    /// IPC 链路。这个测试锁住新语义，防止有人把 description 改回指令式措辞
    /// （那会让 AI 以为还需要人工介入），也防止工具被从定义里摘掉。
    #[test]
    fn screenshot_tool_is_ipc_backed_not_instructional() {
        let defs = super::tool_definitions();
        let t = defs["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "screenshot_terminal")
            .unwrap_or_else(|| panic!("screenshot_terminal 未定义"));
        let desc = t["description"].as_str().unwrap_or("");
        // 旧语义的痕迹：任何一条出现都说明退化成了「转告用户手动操作」
        for stale in [
            "Ask the user to capture",
            "click 📷",
            "点击 📷",
            "ARCHITECTURE LIMITATION",
            "relay it to the user",
        ] {
            assert!(
                !desc.contains(stale),
                "screenshot_terminal 描述仍含旧指令式措辞「{stale}」—— \
                 该工具现在是 IPC 背书的真实截图，不是让用户手动点的指引"
            );
        }
        // 新语义的锚点：声明了保存路径与「GUI 内捕获」这两件事
        assert!(
            desc.contains("attachment directory"),
            "应说明保存到附件目录"
        );
        assert!(
            desc.contains("file path") || desc.contains("path"),
            "应说明返回保存路径"
        );
        assert!(desc.contains("return_image=true"), "应说明如何请求内联图像");
        assert!(
            desc.contains("MCP image content"),
            "应说明 return_image 会返回 MCP image content"
        );
        // 输入契约：connection 必填，label / return_image 可选（不得进
        // required —— 严格校验的客户端会拒掉不带它们的合法调用）。
        assert_eq!(required(&t["inputSchema"]), vec!["connection"]);
        let props = t["inputSchema"]["properties"].as_object().unwrap();
        let return_image = &props["return_image"];
        assert_eq!(
            return_image["type"], "boolean",
            "return_image 必须是布尔开关"
        );
        assert_eq!(return_image["default"], false, "默认仍返回保存路径而非大图");
        assert!(
            props.contains_key("label"),
            "screenshot_terminal 应暴露可选 label（跳转采集时表达目标机）"
        );
        // label 的说明必须讲清「连接身份仍保留」—— 否则调用方会以为它被替换掉，
        // 从而丢掉「这张图本来在哪台上截的」这个信息。
        let label_desc = props["label"]["description"].as_str().unwrap_or("");
        assert!(
            label_desc.contains("connection identity") || label_desc.contains("连接身份"),
            "label 说明应声明连接身份仍会保留: {label_desc}"
        );
    }

    /// schema 与实现必须一致：服务端接受 `command_b64`，因此 `ssh_exec` /
    /// `ssh_run` 的 required 不能写死 `command` —— 否则做严格校验的客户端会
    /// 拒掉一个完全合法的调用。（这个不一致真实存在过，见阶段 186。）
    #[test]
    fn command_tools_accept_either_command_form() {
        let defs = super::tool_definitions();
        for name in ["ssh_exec", "ssh_run"] {
            let schema = &tool(&defs, name)["inputSchema"];
            let props = &schema["properties"];
            assert!(
                props.get("command").is_some() && props.get("command_b64").is_some(),
                "{name} 应同时暴露 command 与 command_b64"
            );
            assert_eq!(required(schema), vec!["connection"]);
            assert_one_of(schema, &["command", "command_b64"]);
        }

        let run = &tool(&defs, "ssh_run")["inputSchema"];
        let props = run["properties"].as_object().unwrap();
        let runtime = &props["max_runtime_secs"];
        assert_eq!(runtime["type"], "integer");
        assert_eq!(runtime["default"], 86400);
        assert_eq!(runtime["minimum"], 1);
        assert!(
            runtime["description"]
                .as_str()
                .unwrap()
                .contains("Maximum remote runtime"),
            "max_runtime_secs 必须说明是远端运行上限"
        );
        let idle = &props["idle_timeout_secs"];
        assert_eq!(idle["type"], "integer");
        assert_eq!(idle["default"], 0);
        assert_eq!(idle["minimum"], 0);
        assert!(
            idle["description"].as_str().unwrap().contains("0 disables"),
            "idle_timeout_secs 必须说明 0 表示关闭"
        );
    }

    /// 增量轮询必须把游标作为可选参数暴露出去；七态必须与持久任务层
    /// 的消费者契约完全一致，等待超时也不能伪装成取消。
    #[test]
    fn task_status_cursor_and_seven_state_contract() {
        use super::mcp_tasks::{TaskRecord, TaskStatus};
        use std::time::Duration;

        let defs = super::tool_definitions();
        let status = &tool(&defs, "ssh_status")["inputSchema"];
        assert_eq!(required(status), vec!["task_id"]);
        assert_eq!(status["properties"]["task_id"]["type"], "string");
        let cursor = &status["properties"]["cursor"];
        assert_eq!(cursor["type"], "string");
        assert!(
            cursor["description"]
                .as_str()
                .unwrap()
                .contains("next_cursor"),
            "cursor 必须说明来自上一次调用的 next_cursor"
        );

        let expected = [
            (TaskStatus::Running, "running", false),
            (TaskStatus::Confirming, "confirming", false),
            (TaskStatus::Succeeded, "succeeded", true),
            (TaskStatus::Failed, "failed", true),
            (TaskStatus::Cancelled, "cancelled", true),
            (TaskStatus::TimedOut, "timed_out", true),
            (TaskStatus::Unknown, "unknown", true),
        ];
        for (status, wire, terminal) in expected {
            assert_eq!(status.to_string(), wire);
            assert_eq!(status.is_terminal(), terminal, "{wire} 的终止性不一致");
            assert_eq!(
                serde_json::json!(status),
                serde_json::json!(wire),
                "{wire} 的序列化不一致"
            );
            assert_eq!(
                serde_json::from_value::<TaskStatus>(serde_json::json!(wire)).unwrap(),
                status
            );
        }

        let root = std::env::temp_dir().join(format!(
            "myshell-mcp-task-contract-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = super::mcp_tasks::TaskStore::new(&root);
        store
            .put(TaskRecord::new(
                "ssh-contract".into(),
                "exec",
                "prod".into(),
                "running",
            ))
            .unwrap();
        store.append_output("ssh-contract", false, b"abc").unwrap();
        store.append_output("ssh-contract", true, b"err").unwrap();
        let first = store.read_output("ssh-contract", None, 2).unwrap();
        assert_eq!((first.stdout.as_str(), first.stderr.as_str()), ("ab", "er"));
        assert!(first.truncated);
        let second = store
            .read_output("ssh-contract", Some(&first.next_cursor), 10)
            .unwrap();
        assert_eq!((second.stdout.as_str(), second.stderr.as_str()), ("c", "r"));
        assert!(!second.truncated);
        assert!(store
            .read_output("ssh-contract", Some("not a cursor"), 10)
            .is_err());

        let record = store.get("ssh-contract").unwrap();
        let payload = store
            .public_json_from(&record, Some(&first.next_cursor))
            .unwrap();
        assert_eq!(payload["next_cursor"], second.next_cursor);
        assert_eq!(payload["stdout"], "c");
        assert_eq!(payload["stderr"], "r");
        assert_eq!(payload["status"], "running");

        let started = std::time::Instant::now();
        let waited = store
            .wait("ssh-contract", Duration::from_millis(1))
            .unwrap();
        assert_eq!(waited.status, TaskStatus::Running, "等待超时不得取消任务");
        assert!(
            started.elapsed() >= Duration::from_millis(1),
            "必须实际等待到截止时间"
        );
        for status in [
            TaskStatus::Succeeded,
            TaskStatus::Failed,
            TaskStatus::Cancelled,
            TaskStatus::TimedOut,
            TaskStatus::Unknown,
        ] {
            store.patch("ssh-contract", |r| r.status = status).unwrap();
            assert_eq!(
                store.wait("ssh-contract", Duration::ZERO).unwrap().status,
                status
            );
            store
                .patch("ssh-contract", |r| r.status = TaskStatus::Running)
                .unwrap();
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// ssh_wait 是本地有界等待，不是取消：只要求 task_id，等待预算有明确
    /// 上下界，超时后仍能继续用 ssh_status 查询原任务。
    #[test]
    fn ssh_wait_schema_is_bounded_and_non_cancelling() {
        let defs = super::tool_definitions();
        let t = tool(&defs, "ssh_wait");
        let schema = &t["inputSchema"];
        assert_eq!(required(schema), vec!["task_id"]);
        let props = schema["properties"].as_object().unwrap();
        assert_eq!(props["task_id"]["type"], "string");
        let timeout = &props["timeout"];
        assert_eq!(timeout["type"], "integer");
        assert_eq!(timeout["default"], 25);
        assert_eq!(timeout["minimum"], 1);
        assert_eq!(timeout["maximum"], 120);
        let desc = t["description"].as_str().unwrap();
        assert!(
            desc.contains("never cancels"),
            "必须声明等待超时不会取消任务"
        );
        assert!(desc.contains("ZMODEM"), "等待工具应支持 ZMODEM 任务");
    }

    /// 单文件上传的目录与文件名必须分开表达；旧 remote_path 只能作为
    /// remote_dir 的兼容别名，不能重新变成必填的完整文件路径。
    #[test]
    fn sftp_upload_schema_separates_directory_and_filename() {
        let defs = super::tool_definitions();
        let t = tool(&defs, "sftp_upload");
        let schema = &t["inputSchema"];
        assert_eq!(required(schema), vec!["connection", "local_path"]);
        assert_one_of(schema, &["remote_dir", "remote_path"]);
        let props = schema["properties"].as_object().unwrap();
        assert_eq!(props["connection"]["type"], "string");
        assert_eq!(props["local_path"]["type"], "string");
        let dir = &props["remote_dir"];
        assert_eq!(dir["type"], "string");
        assert!(dir["description"].as_str().unwrap().contains("DIRECTORY"));
        let name = &props["remote_name"];
        assert_eq!(name["type"], "string");
        assert!(!required(schema).contains(&"remote_name"));
        assert!(
            name["description"]
                .as_str()
                .unwrap()
                .contains("defaults to local basename"),
            "remote_name 必须说明默认沿用本地文件名"
        );
        assert!(
            props["remote_path"]["description"]
                .as_str()
                .unwrap()
                .contains("Deprecated alias"),
            "remote_path 必须明确标为已弃用的目录别名"
        );
        assert!(t["description"]
            .as_str()
            .unwrap()
            .contains("transfer_preflight"));
    }

    /// 传输协议预检是独立只读工具：调用方不必先猜 ZMODEM/SFTP，也不必
    /// 提供本地文件或协议选择。
    #[test]
    fn transfer_preflight_schema_is_read_only_and_protocol_agnostic() {
        let defs = super::tool_definitions();
        let t = tool(&defs, "transfer_preflight");
        let schema = &t["inputSchema"];
        assert_eq!(required(schema), vec!["connection", "remote_dir"]);
        let props = schema["properties"].as_object().unwrap();
        assert_eq!(props["connection"]["type"], "string");
        assert_eq!(props["remote_dir"]["type"], "string");
        let bytes = &props["required_bytes"];
        assert_eq!(bytes["type"], "integer");
        assert_eq!(bytes["minimum"], 0);
        assert_eq!(bytes["default"], 0);
        let desc = t["description"].as_str().unwrap_or("");
        for word in ["Read-only", "ZMODEM", "SFTP", "rsync", "free space"] {
            assert!(desc.contains(word), "transfer_preflight 描述缺少 {word}");
        }
        assert!(desc.contains("Does not create or overwrite files"));
    }

    /// 刷新连接列表是可选开关，不能破坏原有无参数调用，也不能把刷新
    /// 变成每次轮询连接列表的默认动作。
    #[test]
    fn list_connections_refresh_is_an_optional_cache_bypass() {
        let defs = super::tool_definitions();
        let schema = &tool(&defs, "list_connections")["inputSchema"];
        assert!(required(schema).is_empty());
        let refresh = &schema["properties"]["refresh"];
        assert_eq!(refresh["type"], "boolean");
        assert_eq!(refresh["default"], false);
        assert!(
            refresh["description"]
                .as_str()
                .unwrap()
                .contains("5-second connection cache"),
            "refresh 必须说明绕过的是连接列表缓存"
        );
    }

    /// 编码规范必须真的出现在下发给客户端的 instructions 里 —— 规范写进
    /// 文档但没写进 instructions，对运行时 agent 等于不存在。
    #[test]
    fn instructions_state_the_encoding_norm() {
        let text = super::SERVER_INSTRUCTIONS;
        for needle in [
            "command_b64",
            "ARGUMENT ENCODING",
            "ssh_read_text",
            "ssh_write_text",
            "error_kind",
            "exec_channel",
        ] {
            assert!(text.contains(needle), "instructions 缺少 {needle}");
        }
        // 「客户端抛出、服务端收不到」这一事实必须写明，否则接入方会去找服务端日志
        assert!(text.contains("before the request reaches this server") || text.contains("CLIENT"));
        // GUI 通道复用同一 shell 这件事必须写明：文档承诺「fresh session」而
        // 实现复用 PTY，是反馈里最刺眼的一条不一致。
        assert!(text.contains("REUSES one persistent shell"));
        // 写凭据必须指向 ssh_write_text，而不是 heredoc/echo
        assert!(text.contains("NEVER write credentials via `ssh_exec`"));
    }

    /// `exec_channel` 必须只出现在 ssh_exec 上，且默认值不得改变既有行为：
    /// 只有字面量 "pipe" 选直连通道，缺省/未知值一律回退 gui。
    /// ssh_run 本身就始终走 exec 通道，加这个参数只会误导调用方。
    #[test]
    fn exec_channel_defaults_to_gui_and_lives_only_on_ssh_exec() {
        use super::{resolve_exec_channel, ExecChannel};
        assert_eq!(
            resolve_exec_channel(&serde_json::json!({})),
            ExecChannel::Gui
        );
        assert_eq!(
            resolve_exec_channel(&serde_json::json!({"exec_channel": "gui"})),
            ExecChannel::Gui
        );
        assert_eq!(
            resolve_exec_channel(&serde_json::json!({"exec_channel": "pipe"})),
            ExecChannel::Pipe
        );
        // 未知值不得静默变成 pipe（那会改变用户可见的执行位置）
        assert_eq!(
            resolve_exec_channel(&serde_json::json!({"exec_channel": "PIPE"})),
            ExecChannel::Gui
        );

        let defs = super::tool_definitions();
        let tools = defs["tools"].as_array().unwrap();
        let exec_props = |name: &str| -> Vec<String> {
            tools
                .iter()
                .find(|t| t["name"] == name)
                .unwrap_or_else(|| panic!("{name} 未定义"))["inputSchema"]["properties"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        };
        assert!(
            exec_props("ssh_exec").contains(&"exec_channel".to_string()),
            "ssh_exec 必须暴露 exec_channel（gui_terminal 路径的字符损坏反馈需要它）"
        );
        assert!(
            !exec_props("ssh_run").contains(&"exec_channel".to_string()),
            "ssh_run 已始终走 exec 通道，不得再暴露 exec_channel"
        );
    }

    /// 128+signal 形状才标 interrupted：Ctrl-C 的 130 必须为 true，
    /// 普通非零退出（1、2、127）必须为 false —— 否则「空输出 + 非零码」会被
    /// 一律误读成被中断（P2-4 的反向误报）。
    #[test]
    fn interrupted_flags_only_the_signal_shape() {
        use super::{exit_code_is_signal, interrupted_json};
        for code in [128u32, 129, 130, 137, 143, 159] {
            assert!(exit_code_is_signal(code), "{code} 应判为信号终止");
            assert_eq!(interrupted_json(code), serde_json::json!(true));
        }
        for code in [0u32, 1, 2, 127, 126, 160, 255] {
            assert!(!exit_code_is_signal(code), "{code} 不应判为信号终止");
            assert_eq!(interrupted_json(code), serde_json::json!(false));
        }
    }

    /// `ssh_write_text` 的 schema：content 与 content_b64 二选一（anyOf），
    /// 都不进 required —— 与 ssh_exec 的 command 形态保持一致，否则严格校验的
    /// 客户端会拒掉合法调用。
    #[test]
    fn write_text_accepts_either_content_form() {
        let defs = super::tool_definitions();
        let t = defs["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "ssh_write_text")
            .unwrap_or_else(|| panic!("ssh_write_text 未定义"));
        let schema = &t["inputSchema"];
        let props = schema["properties"].as_object().unwrap();
        for key in [
            "connection",
            "remote_path",
            "content",
            "content_b64",
            "mode",
        ] {
            assert!(props.contains_key(key), "ssh_write_text 缺少 {key}");
        }
        assert_eq!(required(schema), vec!["connection", "remote_path"]);
        assert_one_of(schema, &["content", "content_b64"]);
    }

    /// 阶段 198：调用内等待解锁的循环语义 —— 迟到解锁要能等到，
    /// 全程锁定返回 StillLocked；GUI 中途死亡（全程 None）必须与「锁定」
    /// 区分开，否则会把用户指向一个已经不存在的密码窗口。
    #[test]
    fn unlock_wait_polls_until_unlocked() {
        use super::{wait_for_unlock, UnlockWaitOutcome};
        use std::time::Duration;
        let tick = Duration::from_millis(1);

        // 第 3 次探测时用户解锁
        let mut calls = 0;
        let unlocked_late = || {
            calls += 1;
            if calls >= 3 {
                Some((true, true))
            } else {
                Some((true, false))
            }
        };
        assert_eq!(
            wait_for_unlock(10, tick, unlocked_late),
            UnlockWaitOutcome::Unlocked
        );
        assert_eq!(calls, 3, "解锁后应立即停止探测");

        // 始终未解锁：耗尽次数后如实返回 StillLocked
        let mut probes = 0;
        let never = || {
            probes += 1;
            Some((true, false))
        };
        assert_eq!(
            wait_for_unlock(5, tick, never),
            UnlockWaitOutcome::StillLocked
        );
        assert_eq!(probes, 5, "应恰好探测满次数");

        // GUI 中途死亡（全程 None）：不得误报 StillLocked
        assert_eq!(
            wait_for_unlock(2, tick, || None),
            UnlockWaitOutcome::Unreachable
        );

        // 先可达后失联（GUI 在等待中崩溃）：以最后已知状态 StillLocked 报告
        let mut seq_calls = 0;
        let flaky = || {
            seq_calls += 1;
            if seq_calls == 1 {
                Some((true, false))
            } else {
                None
            }
        };
        assert_eq!(
            wait_for_unlock(3, tick, flaky),
            UnlockWaitOutcome::StillLocked
        );
    }

    /// 审计不变量（阶段 187）：GUI 可达性必须来自错误**类型**，不能来自
    /// 错误**文案**。这条闸门锁住「改一个字就可能让高危命令静默执行」的结构。
    #[test]
    fn gui_reachability_comes_from_type_not_wording() {
        use super::{GuiExecError, GuiLaunchError};
        // 不可达 ⇒ 可见确认框从未出现 ⇒ headless 回退是合法的
        for e in [
            GuiLaunchError::NotInstalled("C:\\x\\myshell.exe".into()),
            GuiLaunchError::LocateFailed("boom".into()),
            GuiLaunchError::SpawnFailed("boom".into()),
            GuiLaunchError::StartupTimeout,
        ] {
            assert!(!e.gui_reachable(), "{e:?} 应判定为 GUI 不可达");
            let ge: GuiExecError = e.into();
            assert!(!ge.gui_reachable, "转换后仍应为不可达: {ge:?}");
        }
        // 监听存在但无响应 ⇒ 也算「可达」：绝不能因为无响应就静默改走无头
        assert!(GuiLaunchError::IpcUnresponsive.gui_reachable());
        // 进程在但端口文件丢失同理：不能启动第二个实例，更不能静默执行
        assert!(GuiLaunchError::NoPortFile.gui_reachable());
        // 普通字符串错误全部发生在 GUI 就绪之后
        assert!(GuiExecError::from("whatever".to_string()).gui_reachable);
    }

    /// 用户在确认框点「本轮会话均允许」后，后续高危命令不得再弹窗。
    ///
    /// 回归的是实测 bug：`"session"` 曾被和 `"allow"` 并进同一个 match 分支，
    /// 于是那次点击只放行**一条**命令，下一条继续弹。原因是授权只在
    /// `exec_in_gui_tab` 里根据 exec 结果的 `session_allowed` 字段 grant，
    /// 而 `pipe` 通道与全部文件类工具根本不走那条路径 —— 用户看到的正是
    /// 「明明放通了，还是每条都问」。
    ///
    /// SESSION_ALLOWED 是进程级静态，测试之间会串，故进出都显式重置。
    #[test]
    fn session_decision_grants_and_allow_does_not() {
        use super::{apply_confirm_decision, revoke_session_allowed, session_allowed};

        revoke_session_allowed();
        assert!(!session_allowed(), "前置：授权应已清空");

        // 「本轮会话均允许」→ 放行本次 **且** 记住授权
        assert!(apply_confirm_decision(Some("session")));
        assert!(
            session_allowed(),
            "session 决策必须留下会话授权，否则后续每条高危命令都会重复弹窗"
        );

        revoke_session_allowed();
        assert!(!session_allowed(), "撤销后应回到未授权");

        // 「允许」→ 只放行本次，不产生会话授权
        assert!(apply_confirm_decision(Some("allow")));
        assert!(!session_allowed(), "allow 决策不得产生会话授权");

        // 拒绝 / 超时（未知值）/ 字段缺失 → 一律按拒绝处理
        for d in [Some("deny"), Some(""), Some("timeout"), None] {
            assert!(!apply_confirm_decision(d), "{d:?} 必须读作拒绝");
        }
        assert!(!session_allowed(), "拒绝不得产生会话授权");
    }

    /// 「这条命令到底在哪儿跑的」必须能区分三种来源。
    ///
    /// 回归的是实测症状：调用方要 `gui`（默认），GUI 侧失败后代码静默改走
    /// 无头执行，结果里只写 `executed_in:"headless"` —— 与「本来就没走 GUI」
    /// 一模一样。用户侧看到的就是「没有新标签页、也没有输出」，而 AI 完全
    /// 无从解释。现在降级单独成一档，并附带 `gui_fallback_reason`。
    #[test]
    fn executed_in_distinguishes_headless_fallback_from_plain_headless() {
        use super::{executed_in_label, ExecChannel};

        assert_eq!(executed_in_label(ExecChannel::Pipe, false), "exec_channel");
        // pipe 通道不会「降级」，标志位不该影响它
        assert_eq!(executed_in_label(ExecChannel::Pipe, true), "exec_channel");

        assert_eq!(
            executed_in_label(ExecChannel::Gui, true),
            "headless_fallback"
        );
        assert_eq!(executed_in_label(ExecChannel::Gui, false), "headless");
    }

    /// 端口文件丢失时必须能通过进程表发现「GUI 还活着」——否则
    /// ensure_gui_running_locked 会启动第二个 myshell.exe，被单实例守卫
    /// 立刻拒绝退出，于是每次调用都耗尽 30s 并报 StartupTimeout
    /// （阶段 192 观测到的 MCP 工具全部 30s 超时的直接原因）。
    ///
    /// 这里锁住名称匹配规则而非结果：进程表里有无 myshell.exe 取决于
    /// 跑测试的机器，断言它等于 true/false 都会让测试不稳定。
    #[test]
    #[cfg(windows)]
    fn gui_process_probe_matches_only_the_gui() {
        use super::exe_name_eq;
        use std::os::windows::ffi::OsStrExt;

        // 模拟 PROCESSENTRY32W.szExeFile 的 NUL 终止形态
        fn cstr(s: &str) -> Vec<u16> {
            let mut v: Vec<u16> = std::ffi::OsStr::new(s).encode_wide().collect();
            v.push(0);
            v
        }
        fn chars(s: &str) -> Vec<u16> {
            std::ffi::OsStr::new(s).encode_wide().collect()
        }

        let gui = cstr("myshell.exe");
        let mcp = cstr("myshell-mcp.exe");
        let cli = cstr("myshell-cli.exe");
        let target = chars("myshell.exe");
        assert!(exe_name_eq(gui.as_ptr(), &target));
        // 关键：不能把 MCP/CLI 自身误判成 GUI，否则永远不会去启动 GUI
        assert!(!exe_name_eq(mcp.as_ptr(), &target));
        assert!(!exe_name_eq(cli.as_ptr(), &target));
        assert!(!exe_name_eq(std::ptr::null(), &target));
    }

    /// 门禁状态必须能脱离文案被机器读取（vault_status 轮询契约的基础）。
    #[test]
    fn vault_gate_states_are_machine_readable() {
        use super::VaultGateError;
        assert_eq!(VaultGateError::Locked.state(), "locked");
        assert_eq!(VaultGateError::NotInitialized.state(), "not_initialized");
        assert_eq!(
            VaultGateError::GuiUnavailable("x".into()).state(),
            "gui_unavailable"
        );
        assert_eq!(VaultGateError::IpcUnresponsive.state(), "ipc_unresponsive");
        // 四种状态的消息都必须是可行动的中文提示，而非内部代号
        for e in [
            VaultGateError::Locked,
            VaultGateError::NotInitialized,
            VaultGateError::GuiUnavailable("x".into()),
            VaultGateError::IpcUnresponsive,
        ] {
            let m = e.message();
            assert!(m.chars().count() > 10, "message 太短: {m}");
        }
    }

    /// 每个 error_kind 都要有非空 hint —— 只说「失败了」的错误等于没信息。
    #[test]
    fn every_error_kind_carries_a_hint() {
        use super::{error_kind, tool_error};
        for kind in [
            error_kind::PERMISSION_DENIED,
            error_kind::USER_DENIED,
            error_kind::TIMEOUT,
            error_kind::BUSY,
            error_kind::CONNECTION_LOST,
            error_kind::CONNECT_FAILED,
            error_kind::VAULT_LOCKED,
            error_kind::BAD_REQUEST,
            error_kind::NOT_FOUND,
            error_kind::INTERNAL,
        ] {
            let v = tool_error(Some(kind), "boom".to_string());
            assert_eq!(v["error_kind"], kind);
            assert_eq!(v["isError"], true);
            let hint = v["hint"].as_str().unwrap_or("");
            assert!(hint.len() > 10, "kind {kind} 的 hint 太短: {hint:?}");
        }
    }

    /// 基础日志与错误日志必须落到两个文件，且互不串写 —— 用户拿到报障时
    /// 只需要给 error 文件，base 文件仍是干净的会话轨迹。
    #[test]
    fn base_and_error_go_to_separate_files() {
        let dir = std::env::temp_dir().join(format!("myshell-mcp-logtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut files = LogFiles::default();
        write_line(&mut files, &dir, false, "正常流程：MCP server starting");
        write_line(&mut files, &dir, true, "错误：数据库初始化失败");
        drop(files);

        let day = super::log_day();
        let base = std::fs::read_to_string(dir.join(format!("mcp-{}.log", day))).unwrap();
        let err = std::fs::read_to_string(dir.join(format!("mcp-error-{}.log", day))).unwrap();
        assert!(base.contains("正常流程"), "base 应含普通日志: {base}");
        assert!(
            !base.contains("数据库初始化失败"),
            "base 不得混入错误: {base}"
        );
        assert!(
            err.contains("数据库初始化失败"),
            "error 文件应含错误: {err}"
        );
        assert!(
            !err.contains("正常流程"),
            "error 文件不得混入普通日志: {err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 超过保留窗口的 mcp*.log 要被清掉，窗口内的必须留下；非 mcp 日志
    /// （GUI 的 myshell-<day>.log）绝不能被 MCP 删。
    #[test]
    fn prune_removes_only_expired_mcp_logs() {
        let dir =
            std::env::temp_dir().join(format!("myshell-mcp-prunetest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let stale = dir.join("mcp-1.log");
        let stale_err = dir.join("mcp-error-1.log");
        let fresh = dir.join("mcp-999999.log");
        let gui = dir.join("myshell-999999.log");
        for p in [&stale, &stale_err, &fresh, &gui] {
            std::fs::write(p, "x").unwrap();
        }
        // 把两个 mcp 文件的时间戳推到 30 天前。
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 24 * 60 * 60);
        for p in [&stale, &stale_err] {
            let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
            f.set_modified(old).unwrap();
        }

        prune_old_logs(&dir);

        assert!(!stale.exists(), "超期基础日志应被清理");
        assert!(!stale_err.exists(), "超期错误日志应被清理");
        assert!(fresh.exists(), "保留窗口内的日志不得删除");
        assert!(gui.exists(), "GUI 的日志不归 MCP 清理");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 超长行必须被截断且不撕裂多字节字符 —— 旧实现会把整条 heredoc 命令
    /// 原样写盘，一次会话就能把日志撑到数 MB。
    #[test]
    fn long_line_is_truncated_on_char_boundary() {
        let msg = format!("命令：{}", "中文".repeat(LOG_LINE_MAX));
        let line = compose_line(&msg);
        assert!(
            line.contains("truncated"),
            "应标注截断: {}",
            &line[..80.min(line.len())]
        );
        assert!(
            line.len() < LOG_LINE_MAX + 200,
            "截断后长度应受控，实际 {}",
            line.len()
        );
        // 仍是合法 UTF-8（String 保证），且保留原文开头。
        assert!(line.contains("命令：中"));
    }

    /// 目录不可写时不能 panic 也不能卡住：log 是 best-effort 的旁路。
    #[test]
    fn unwritable_dir_disables_logging_without_panic() {
        let missing =
            std::env::temp_dir().join(format!("myshell-mcp-nodir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        let mut files = LogFiles::default();
        write_line(&mut files, &missing, false, "这条无法写盘");
        write_line(&mut files, &missing, false, "第二条也应被静默跳过");
        assert!(files.disabled, "打开失败后应闩死，避免每行都做一次系统调用");
        assert!(open_log(&missing, super::log_day(), false).is_none());
    }

    /// 真机验证抓到的那个 bug 的最小复现：单文件、2 MiB，走
    /// Offer → Progress → FileComplete → End。
    ///
    /// 修复前，FileComplete 分支把 `bytes_total` 写成字面量 0，完成后又
    /// 没有补回，于是 zmodem_status 按 0/0 算出 **0%**——一次成功的下载
    /// 被报成"传输 0%"。2 MiB / 32665 个转义字节，真机双向 md5 一致，
    /// 但进度是 0。
    #[test]
    fn single_file_download_reports_100_percent_when_done() {
        let mut p = TransferProgress::default();

        assert_eq!(p.offer(2_097_152), (0, 2_097_152));
        assert_eq!(p.progress(1_048_576, 2_097_152), (1_048_576, 2_097_152));
        // 关键：FileComplete 之后 total 仍然是 2 MiB，不能变成 0。
        assert_eq!(p.file_complete(2_097_152), (2_097_152, 2_097_152));
        assert_eq!(p.finish(2_097_152), (2_097_152, 2_097_152));
    }

    /// 多文件（`sz -r` 传目录）：第二个 offer 不能把进度条清零。
    /// 修复前每个 Offer 都会 `mark(0, size)`，于是每来一个新文件，
    /// 已完成的前一个文件就从分子里消失了。
    #[test]
    fn multi_file_download_accumulates_across_offers() {
        let mut p = TransferProgress::default();

        p.offer(100);
        p.progress(50, 100);
        p.file_complete(100);
        // 文件 B 到来 —— 进度应保留 A 的 100 字节。
        assert_eq!(p.offer(200), (100, 300), "新 offer 不能把已完成的部分清零");
        p.progress(200, 200);
        p.file_complete(200);

        assert_eq!(p.finish(300), (300, 300));
    }

    /// 每个文件的 Progress 只代表**它自己**，所以 total 只能用来**放大**
    /// 总量，绝不能替换——否则先传的大文件会被后传的小文件挤出分母。
    #[test]
    fn per_file_progress_total_cannot_shrink_the_total() {
        let mut p = TransferProgress::default();
        p.offer(5_000);
        // 第二个文件的 total 只有 10，若直接替换总量就会变成 10。
        let (d, t) = p.progress(10, 10);
        assert_eq!(t, 5_000, "per-file total 不得缩小整个传输的总量");
        assert_eq!(d, 10);
    }

    /// 从没收到过 offer（对端一个文件都没发）时不能除零——`finish`
    /// 退回到实际字节数。
    #[test]
    fn finish_without_any_offer_falls_back_to_actual() {
        let p = TransferProgress::default();
        assert_eq!(p.finish(0), (0, 0));
        assert_eq!(p.finish(42), (42, 42));
    }

    fn sep() -> char {
        std::path::MAIN_SEPARATOR
    }

    #[test]
    fn preserves_subpath() {
        let got = sanitize_relative_path("dir/sub/file.txt").unwrap();
        let want = format!("dir{}sub{}file.txt", sep(), sep());
        assert_eq!(got, want);
    }

    #[test]
    fn plain_file_stays_flat() {
        assert_eq!(sanitize_relative_path("a.bin").unwrap(), "a.bin");
    }

    #[test]
    fn drops_traversal_segments() {
        // ".." anywhere in the chain is dropped — never escapes local_dir.
        let got = sanitize_relative_path("a/../../etc/passwd").unwrap();
        let want = format!("a{}etc{}passwd", sep(), sep());
        assert_eq!(got, want);
        // Trailing dots/spaces (Windows quirk) must not smuggle a "..".
        assert_eq!(
            sanitize_relative_path("x/.. ./y").unwrap(),
            format!("x{}y", sep())
        );
    }

    #[test]
    fn drops_absolute_prefix_and_drive() {
        // Absolute path → leading separator yields an empty first segment
        // which is dropped; "C:" maps to "C_" (illegal-char rule).
        let got = sanitize_relative_path("/var/log/app.log").unwrap();
        let want = format!("var{}log{}app.log", sep(), sep());
        assert_eq!(got, want);
        let got = sanitize_relative_path("C:/evil").unwrap();
        assert_eq!(got, format!("C_{}evil", sep()));
    }

    #[test]
    fn nothing_usable_returns_none() {
        assert!(sanitize_relative_path("").is_none());
        assert!(sanitize_relative_path("/").is_none());
        assert!(sanitize_relative_path("..").is_none());
        assert!(sanitize_relative_path("./..\\").is_none());
    }

    /// 端口文件的删除必须是「比对后删」：只有仍写着我们判定为陈旧的那个端口
    /// 时才删。GUI 看门狗（或另一个 MCP 实例）刚重写的新端口文件必须毫发无损
    /// —— 否则一次误删就让活着的 GUI 彻底不可发现，之后每次调用都去拉起
    /// 一个注定被单实例拦下的第二实例，把 30 秒预算耗光。
    #[test]
    fn stale_port_file_removal_preserves_a_newer_publication() {
        use super::remove_port_file_if_stale;

        let dir = std::env::temp_dir().join("myshell_port_file_stale_test");
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("gui-ipc-port");

        // 文件现在写着 5555，而我们判定陈旧的是 1234 → 不得删除。
        std::fs::write(&f, "5555\ntok-new").unwrap();
        remove_port_file_if_stale(&f, Some(1234));
        assert!(
            f.exists(),
            "端口文件已被更新为新端口时，删除陈旧判定必须放行（不得删除活实例的发现文件）"
        );

        // 文件仍是我们判定陈旧的那个端口 → 应当删除。
        std::fs::write(&f, "1234\ntok-old").unwrap();
        remove_port_file_if_stale(&f, Some(1234));
        assert!(
            !f.exists(),
            "文件仍是判定为陈旧的那份时必须删除，否则 MCP 永远读不到新端口"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Join a directory and a basename into an absolute local path, producing a
/// platform-appropriate separator.
fn join_local_path(dir: &str, name: &str) -> String {
    let sep = if dir.contains('\\') && !dir.contains('/') {
        '\\'
    } else {
        std::path::MAIN_SEPARATOR
    };
    let dir = dir.trim_end_matches(['/', '\\']);
    format!("{}{}{}", dir, sep, name)
}

/// Single-quote `s` for safe interpolation into a POSIX shell command.
/// Anything inside single quotes is literal; an embedded quote uses the
/// standard close-quote/escaped-quote/reopen dance (`'\''`).
///
/// SECURITY: every remote path that ends up inside a shell command string
/// (upload_project's sudo chain, download_project's tar/cleanup, zmodem's
/// sz/rz/cd) MUST go through this — the paths originate from the AI/user and
/// may contain quotes, which would otherwise break out into arbitrary command
/// execution (with sudo in the worst case). Note the older `replace('\'',
/// "'\"\"'")` trick used elsewhere DROPPED the apostrophe instead of escaping
/// it — this helper replaces it everywhere.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// zmodem_download: run `sz <remote_path>` on the server, receive the file via
/// the native ZMODEM receiver, and write it to `local_dir`.
///
/// ASYNC: returns immediately with a task_id. The actual transfer runs in a
/// background task. Poll progress with `zmodem_status(task_id)`.
async fn zmodem_download_tool(state: &Arc<McpState>, args: &Value) -> Result<Value, String> {
    let conn_name = args["connection"]
        .as_str()
        .ok_or("缺少 connection 参数")?
        .to_string();
    let remote_path = args["remote_path"]
        .as_str()
        .ok_or("缺少 remote_path 参数")?
        .to_string();
    let local_dir = args["local_dir"]
        .as_str()
        .ok_or("缺少 local_dir 参数")?
        .to_string();
    let timeout = args["timeout"].as_u64().unwrap_or(120);

    // Validate the local destination directory exists (fail fast, before spawn).
    std::fs::metadata(&local_dir)
        .map_err(|e| format!("本地目录不存在或不可访问 [{}]: {}", local_dir, e))?;

    // NOTE: the GUI/vault gate has already run synchronously at the top of
    // call_tool (auto-launch + fail-fast unlock check), so by the time we get
    // here the vault is unlocked. Only the credential decryption and the
    // actual transfer are deferred to the background task — doing THOSE here
    // would block the tool-call path and risk the client's 30s timeout. The
    // background task re-checks the vault as a race guard (auto-lock may fire
    // mid-flight) and reports failures via the task table.

    // Create the task entry.
    let task_id = unique_task_id("zm-dl");
    register_durable_task(
        state,
        &task_id,
        "zmodem_download",
        &conn_name,
        None,
        "confirming",
    )?;
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    state
        .zmodem_cancels
        .lock()
        .map_err(|e| e.to_string())?
        .insert(task_id.clone(), ExecControl { cancel_tx });
    let description = format!("下载 {} 的 {} → {}", conn_name, remote_path, local_dir);
    {
        let mut tasks = state.tasks.lock().map_err(|e| e.to_string())?;
        tasks.insert(
            task_id.clone(),
            TransferTask::new("download", description.clone(), 0),
        );
    }

    let state = Arc::clone(state);
    let tid = task_id.clone();
    let bg_conn = conn_name.clone();
    let bg_remote = remote_path.clone();
    let bg_local = local_dir.clone();
    tokio::spawn(async move {
        run_download_task(
            &state, &tid, &bg_conn, &bg_remote, &bg_local, timeout, cancel_rx,
        )
        .await;
    });

    // Return immediately with the task handle so the client's 30s window is
    // never exceeded.
    Ok(json!({
        "content": [{
            "type": "text",
            "text": format!(
                "⏳ ZMODEM 下载已启动（任务 {}）。正在后台传输：{} → {}\n请用 zmodem_status 查询进度（建议每 5-10 秒轮询一次）。文件名和大小在收到远端 sz 的 offer 后才能确定。",
                task_id, remote_path, local_dir
            )
        }],
        "task_id": task_id,
        "status": "running",
        "poll_with": "zmodem_status"
    }))
}

/// Background driver for a zmodem download. Updates the task table in place.
async fn run_download_task(
    state: &Arc<McpState>,
    task_id: &str,
    conn_name: &str,
    remote_path: &str,
    local_dir: &str,
    timeout: u64,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) {
    let app = &state.app;
    let tasks = &state.tasks;
    let mark = |phase: TaskPhase, bytes_done: u64, bytes_total: u64| {
        let _ = tasks.lock().map(|mut t| {
            if let Some(task) = t.get_mut(task_id) {
                task.phase = phase;
                task.bytes_done = bytes_done;
                task.bytes_total = bytes_total;
            }
        });
    };
    let fail = |msg: String| {
        let cancelled = state
            .task_store
            .get(task_id)
            .map(|r| r.cancel_requested)
            .unwrap_or(false);
        state
            .zmodem_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(task_id);
        finish_durable_task(
            state,
            task_id,
            if cancelled {
                mcp_tasks::TaskStatus::Cancelled
            } else {
                mcp_tasks::TaskStatus::Failed
            },
            Value::Null,
            Some(msg.clone()),
            false,
        );
        let _ = tasks.lock().map(|mut t| {
            if let Some(task) = t.get_mut(task_id) {
                task.phase = TaskPhase::Failed;
                task.error = Some(msg.clone());
            }
        });
        log_err(&format!("zmodem_download [{}] failed: {}", task_id, msg));
    };

    mark(TaskPhase::Connecting, 0, 0);
    let _ = state.task_store.patch(task_id, |r| {
        r.status = mcp_tasks::TaskStatus::Running;
        r.phase = "connecting".into();
    });

    // Resolve credentials (ensure GUI running + vault unlocked + decrypt).
    // This can take a while (up to 30s waiting for vault unlock, or launching
    // the GUI), which is why it runs in the background task, not the tool call.
    let config = match resolve_config_for_task(app, conn_name, Some("ssh"), &fail).await {
        Some(c) => c,
        None => return, // fail() already recorded the error
    };

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ZmodemEvent>();
    let sink = Arc::new(McpZmodemSink::new(tx));

    // hold_startup=false: headless ZMODEM task — a startup hold would swallow
    // early ZMODEM protocol bytes until a FrontendReady that never comes.
    let session_id = match ssh::connect(app, sink.clone(), config, false).await {
        Ok(id) => id,
        Err(e) => {
            fail(format!("SSH 连接失败: {}", e));
            return;
        }
    };

    // `-r` is lrzsz's `--resume` (continue an interrupted transfer). It is
    // NOT recursion: `sz` only ever opens regular files, and it does not
    // glob either — it relies on the shell having expanded the argument
    // before it runs. Since we shell_quote the path, a directory or a
    // wildcard reaches sz literally and it aborts with "Can't open any
    // requested files" (exit 128), which surfaces here as a ZABORT. This
    // path is single-file by construction; whole trees go through
    // `download_project` (tar over SFTP).
    let cmd = format!("sz -r {}\r", shell_quote(remote_path));
    if let Err(e) = ssh::send_input(app, &session_id, cmd.as_bytes()).await {
        let _ = ssh::disconnect(app, &session_id).await;
        fail(format!("发送 sz 命令失败: {}", e));
        return;
    }

    let mut saved: Vec<(String, String, u64)> = Vec::new();
    let mut terminal_noise = Vec::<u8>::new();
    let mut got_offer = false;
    // 见 TransferProgress 的文档：sz -r 会逐个文件发 Offer，每个文件的
    // Progress/FileComplete 只代表自己，必须自己累加。
    let mut prog = TransferProgress::default();

    let result: Result<(), String> = loop {
        let next = if !got_offer {
            match tokio::select! {
                biased;
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() { None } else { continue; }
                },
                next = tokio::time::timeout(std::time::Duration::from_secs(20), rx.recv()) => Some(next),
            } {
                Some(Ok(v)) => v,
                Some(Err(_)) => break Err(format!(
                    "等待 sz 启动超时（20秒未收到文件）。远端可能未安装 lrzsz，或路径不存在。\n终端输出：\n{}",
                    String::from_utf8_lossy(&terminal_noise)
                )),
                None => break Err("用户取消 ZMODEM 下载".into()),
            }
        } else {
            match tokio::select! {
                biased;
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() { None } else { continue; }
                },
                next = tokio::time::timeout(std::time::Duration::from_secs(timeout), rx.recv()) => Some(next),
            } {
                Some(Ok(v)) => v,
                Some(Err(_)) => break Err(format!("传输超时（{}秒）", timeout)),
                None => break Err("用户取消 ZMODEM 下载".into()),
            }
        };

        match next {
            None => break Err("SSH 会话意外关闭".to_string()),
            Some(ev) => match ev {
                ZmodemEvent::Offer { name, size } => {
                    got_offer = true;
                    let (d, t) = prog.offer(size);
                    mark(TaskPhase::Transferring, d, t);
                    let local_name = sanitize_relative_path(&name)
                        .unwrap_or_else(|| unique_task_id("zmodem_download"));
                    let local_path = join_local_path(local_dir, &local_name);
                    log(&format!(
                        "zmodem_download [{}]: offer {:?} ({} bytes) → {}",
                        task_id, name, size, local_path
                    ));
                    if let Err(e) =
                        ssh::zmodem_accept_offer(app, &session_id, Some(local_path.clone())).await
                    {
                        break Err(format!("接受文件失败: {}", e));
                    }
                }
                ZmodemEvent::FileComplete { name, bytes } => {
                    let local_name = sanitize_relative_path(&name).unwrap_or_default();
                    let local_path = join_local_path(local_dir, &local_name);
                    saved.push((name, local_path, bytes));
                    let (d, t) = prog.file_complete(bytes);
                    mark(TaskPhase::Transferring, d, t);
                }
                ZmodemEvent::Progress { transferred, total } => {
                    let (d, t) = prog.progress(transferred, total);
                    mark(TaskPhase::Transferring, d, t);
                }
                ZmodemEvent::End => break Ok(()),
                ZmodemEvent::Error(m) => break Err(m),
                ZmodemEvent::Closed => {
                    if saved.is_empty() {
                        break Err(format!(
                            "SSH 会话在传输完成前关闭。\n终端输出：\n{}",
                            String::from_utf8_lossy(&terminal_noise)
                        ));
                    }
                    break Ok(());
                }
                ZmodemEvent::Terminal(bytes) => {
                    terminal_noise.extend_from_slice(&bytes);
                    if terminal_noise.len() > 8 * 1024 {
                        terminal_noise.drain(..terminal_noise.len() - 8 * 1024);
                    }
                }
                ZmodemEvent::Raw(_) | ZmodemEvent::Start { .. } => {}
            },
        }
    };

    if result.is_err() {
        let _ = ssh::zmodem_abort(app, &session_id).await;
    }
    let _ = ssh::disconnect(app, &session_id).await;

    state
        .zmodem_cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(task_id);
    match result {
        Ok(()) => {
            let files: Vec<Value> = saved
                .iter()
                .map(|(name, path, bytes)| json!({ "name": name, "local_path": path, "bytes": bytes }))
                .collect();
            let total: u64 = saved.iter().map(|(_, _, b)| *b).sum();
            let (done, full) = prog.finish(total);
            let _ = tasks.lock().map(|mut t| {
                if let Some(task) = t.get_mut(task_id) {
                    task.phase = TaskPhase::Done;
                    task.bytes_done = done;
                    // 完成后把 bytes_total 也钉成实际总量。少这一步，
                    // zmodem_status 会按 0/0 算出 0%，把一次**成功**的
                    // 下载报成"传输 0%"——这正是真机验证抓到的那个 bug。
                    task.bytes_total = full;
                    task.result = Some(json!({ "files": files }));
                }
            });
            let files: Vec<Value> = saved
                .iter()
                .map(
                    |(name, path, bytes)| json!({"name": name, "local_path": path, "bytes": bytes}),
                )
                .collect();
            finish_durable_task(
                state,
                task_id,
                mcp_tasks::TaskStatus::Succeeded,
                json!({"files": files, "bytes": total}),
                None,
                false,
            );
        }
        Err(e) => fail(e),
    }
}

/// zmodem_upload: run `rz -y` on the server, then drive the native ZMODEM
/// sender to push `local_path` into the remote `remote_dir`.
async fn zmodem_upload_tool(state: &Arc<McpState>, args: &Value) -> Result<Value, String> {
    let conn_name = args["connection"]
        .as_str()
        .ok_or("缺少 connection 参数")?
        .to_string();
    let local_path = args["local_path"]
        .as_str()
        .ok_or("缺少 local_path 参数")?
        .to_string();
    let remote_dir = args["remote_dir"]
        .as_str()
        .ok_or("缺少 remote_dir 参数")?
        .to_string();
    let timeout = args["timeout"].as_u64().unwrap_or(120);

    // Validate the local path up front (fail fast). Files upload as-is;
    // directories are expanded recursively by the native uploader (ZFILE
    // offers carry relative paths, lrzsz rz recreates the tree remotely).
    let meta = std::fs::metadata(&local_path)
        .map_err(|e| format!("本地文件不存在或不可访问 [{}]: {}", local_path, e))?;
    if !meta.is_file() && !meta.is_dir() {
        return Err(format!("本地路径不是文件或目录: {}", local_path));
    }
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let basename = std::path::Path::new(&local_path)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "无法从本地路径提取文件名".to_string())?
        .to_string();

    // NOTE: the GUI/vault gate has already run synchronously at the top of
    // call_tool (auto-launch + fail-fast unlock check), so by the time we get
    // here the vault is unlocked. Only the confirmation dialog, credential
    // decryption and the actual transfer are deferred to the background task
    // (the dialog blocks on the user's click, which must not hold the
    // tool-call window). The background task re-checks the vault as a race
    // guard.

    // Create the task entry (starts in Confirming — the OS dialog is popped
    // inside the background task so the tool call returns instantly).
    let task_id = unique_task_id("zm-ul");
    register_durable_task(
        state,
        &task_id,
        "zmodem_upload",
        &conn_name,
        None,
        "confirming",
    )?;
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    state
        .zmodem_cancels
        .lock()
        .map_err(|e| e.to_string())?
        .insert(task_id.clone(), ExecControl { cancel_tx });
    let description = format!(
        "上传 {} → {}:{}/{}",
        local_path, conn_name, remote_dir, basename
    );
    {
        let mut tasks = state.tasks.lock().map_err(|e| e.to_string())?;
        tasks.insert(
            task_id.clone(),
            TransferTask::new("upload", description.clone(), size),
        );
    }

    // Spawn the background driver (confirmation dialog + transfer).
    let state = Arc::clone(state);
    let tid = task_id.clone();
    let bg_conn = conn_name.clone();
    let bg_local = local_path.clone();
    let bg_basename = basename.clone();
    let bg_remote_dir = remote_dir.clone();
    tokio::spawn(async move {
        run_upload_task(
            &state,
            &tid,
            &bg_conn,
            &bg_local,
            &bg_basename,
            size,
            mtime,
            &bg_remote_dir,
            timeout,
            cancel_rx,
        )
        .await;
    });

    Ok(json!({
        "content": [{
            "type": "text",
                "text": format!(
                    "⏳ ZMODEM 上传已启动（任务 {}）。正在后台准备（随后会弹出系统确认对话框）。文件：{} ({} 字节) → {}/{}\n请用 zmodem_status 查询进度（建议每 5-10 秒轮询一次）。",
                    task_id, local_path, size, remote_dir, basename
                )
        }],
        "task_id": task_id,
        "status": "running",
        "poll_with": "zmodem_status"
    }))
}

/// Background driver for a zmodem upload. Pops the confirmation dialog, then
/// runs the ZMODEM sender. Updates the task table in place.
async fn run_upload_task(
    state: &Arc<McpState>,
    task_id: &str,
    conn_name: &str,
    local_path: &str,
    basename: &str,
    size: u64,
    _mtime: u64,
    remote_dir: &str,
    timeout: u64,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) {
    let app = &state.app;
    let tasks = &state.tasks;
    let mark = |phase: TaskPhase, bytes_done: u64| {
        let _ = tasks.lock().map(|mut t| {
            if let Some(task) = t.get_mut(task_id) {
                task.phase = phase;
                task.bytes_done = bytes_done;
            }
        });
    };
    let fail = |msg: String| {
        let cancelled = state
            .task_store
            .get(task_id)
            .map(|r| r.cancel_requested)
            .unwrap_or(false);
        state
            .zmodem_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(task_id);
        finish_durable_task(
            state,
            task_id,
            if cancelled {
                mcp_tasks::TaskStatus::Cancelled
            } else {
                mcp_tasks::TaskStatus::Failed
            },
            Value::Null,
            Some(msg.clone()),
            false,
        );
        let _ = tasks.lock().map(|mut t| {
            if let Some(task) = t.get_mut(task_id) {
                task.phase = TaskPhase::Failed;
                task.error = Some(msg.clone());
            }
        });
        log_err(&format!("zmodem_upload [{}] failed: {}", task_id, msg));
    };

    // The task is in Confirming. Pop the OS dialog here (blocks the background
    // task, NOT the tool call that already returned).
    let detail = format!(
        "ZMODEM 上传本地文件 [{}] ({} 字节) → {}",
        local_path, size, remote_dir
    );
    if !confirm_or_session_allowed("zmodem_upload（ZMODEM 上传）", &detail) {
        fail(denied_by_user_text("zmodem_upload", &detail));
        return;
    }

    mark(TaskPhase::Connecting, 0);
    let _ = state.task_store.patch(task_id, |r| {
        r.status = mcp_tasks::TaskStatus::Running;
        r.phase = "connecting".into();
    });

    // Resolve credentials (ensure GUI running + vault unlocked + decrypt).
    // This can take a while (GUI launch / vault-unlock wait), so it runs in the
    // background task, not the tool call.
    let config = match resolve_config_for_task(app, conn_name, Some("ssh"), &fail).await {
        Some(c) => c,
        None => return, // fail() already recorded the error
    };

    // Pre-validate the local file is readable. The reader task's native pump
    // opens its OWN handle for streaming (see ssh.rs ZmodemStartUpload), so we
    // just fail fast here with a clear message instead of letting ZMODEM stall.
    if let Err(e) = std::fs::File::open(local_path) {
        fail(format!("打开本地文件失败: {}", e));
        return;
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ZmodemEvent>();
    let sink = Arc::new(McpZmodemSink::new(tx));

    // hold_startup=false: headless ZMODEM task — a startup hold would swallow
    // early ZMODEM protocol bytes until a FrontendReady that never comes.
    let session_id = match ssh::connect(app, sink.clone(), config, false).await {
        Ok(id) => id,
        Err(e) => {
            fail(format!("SSH 连接失败: {}", e));
            return;
        }
    };

    // Build the `cd` clause. `~` and `~/...` must NOT be single-quoted — the
    // shell won't expand `~` inside quotes, so `cd '~'` fails with "No such
    // file or directory". For paths starting with `~`, emit them unquoted
    // (tilde expansion is safe; `~` has no shell metacharacters). For all
    // other paths, shell_quote single-quotes with proper escaping.
    let cd_target = if remote_dir == "~" || remote_dir.starts_with("~/") {
        remote_dir.to_string()
    } else {
        shell_quote(remote_dir)
    };
    // Launch `rz` directly — no manual `stty`. lrzsz's rz puts the PTY into
    // raw/no-echo mode itself before sending ZRINIT (same as when a user runs
    // Launch rz exactly as a user would in the interactive terminal — NO manual
    // stty. lrzsz's rz manages termios itself (sets raw on entry, restores on
    // exit). Forcing stty raw beforehand conflicts with rz's own setup and the
    // cooked-mode echo leaks into the byte stream.
    let cmd = format!("cd {} && rz -y\r", cd_target);
    if let Err(e) = ssh::send_input(app, &session_id, cmd.as_bytes()).await {
        let _ = ssh::disconnect(app, &session_id).await;
        fail(format!("发送 rz 命令失败: {}", e));
        return;
    }

    // Give rz a moment to start before we respond to its ZRINIT.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    let mut bytes_sent: u64 = 0;
    let mut terminal_noise = Vec::<u8>::new();
    let mut upload_started = false;

    let result: Result<(), String> = loop {
        let wait = if !upload_started || bytes_sent == 0 {
            std::time::Duration::from_secs(20)
        } else {
            std::time::Duration::from_secs(timeout.max(30))
        };
        let next = match tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() { None } else { continue; }
            },
            next = tokio::time::timeout(wait, rx.recv()) => Some(next),
        } {
            Some(Ok(v)) => v,
            Some(Err(_)) => {
                break Err(format!(
                    "等待 rz 响应超时（{}秒）。远端可能未安装 lrzsz，或目录不可写。\n终端输出：\n{}",
                    wait.as_secs(),
                    String::from_utf8_lossy(&terminal_noise)
                ));
            }
            None => break Err("用户取消 ZMODEM 上传".into()),
        };

        match next {
            None => break Err("SSH 会话意外关闭".to_string()),
            Some(ev) => match ev {
                // ZRINIT received: hand the local file to the reader task's
                // NATIVE pump. It streams file data with 512 KB batched
                // `channel.data()` calls INLINE in the reader loop — zero
                // cross-task round-trips per packet, the same fast path the GUI
                // uses. This replaces the old per-subpacket feed/poll loop that
                // pushed every 128 KB chunk through the command queue (global
                // Mutex lock + 128 KB Vec clone + mpsc round-trip per packet),
                // which capped throughput at roughly 1/10 of the native path.
                ZmodemEvent::Start { direction } if direction == "upload" && !upload_started => {
                    upload_started = true;
                    mark(TaskPhase::Transferring, 0);
                    if let Err(e) =
                        ssh::zmodem_start_upload(app, &session_id, vec![local_path.to_string()])
                            .await
                    {
                        break Err(format!("启动 native 上传失败: {}", e));
                    }
                }
                ZmodemEvent::Progress { transferred, .. } => {
                    bytes_sent = transferred;
                    mark(TaskPhase::Transferring, bytes_sent);
                }
                ZmodemEvent::FileComplete { bytes, .. } => {
                    bytes_sent = bytes;
                    mark(TaskPhase::Transferring, bytes_sent);
                }
                ZmodemEvent::End => break Ok(()),
                ZmodemEvent::Error(m) => break Err(m),
                ZmodemEvent::Closed => {
                    break Err(format!(
                        "SSH 会话在传输完成前关闭。\n终端输出：\n{}",
                        String::from_utf8_lossy(&terminal_noise)
                    ));
                }
                ZmodemEvent::Terminal(bytes) => {
                    terminal_noise.extend_from_slice(&bytes);
                    if terminal_noise.len() > 8 * 1024 {
                        terminal_noise.drain(..terminal_noise.len() - 8 * 1024);
                    }
                }
                // Native pump owns the stream now; ignore passthrough noise
                // (legacy zmodem_raw ZRINIT bytes) and stray duplicates.
                ZmodemEvent::Raw(_) | ZmodemEvent::Offer { .. } | ZmodemEvent::Start { .. } => {}
            },
        }
    };

    if result.is_err() {
        let _ = ssh::zmodem_abort(app, &session_id).await;
    }
    let _ = ssh::zmodem_finish(app, &session_id).await;
    let _ = ssh::disconnect(app, &session_id).await;

    state
        .zmodem_cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(task_id);
    match result {
        Ok(()) => {
            let remote_path = if remote_dir.ends_with('/') {
                format!("{}{}", remote_dir, basename)
            } else {
                format!("{}/{}", remote_dir, basename)
            };
            let _ = tasks.lock().map(|mut t| {
                if let Some(task) = t.get_mut(task_id) {
                    task.phase = TaskPhase::Done;
                    task.bytes_done = size;
                    task.result = Some(json!({ "remote_path": remote_path, "bytes": size }));
                }
            });
            finish_durable_task(
                state,
                task_id,
                mcp_tasks::TaskStatus::Succeeded,
                json!({"remote_path": remote_path, "bytes": size}),
                None,
                false,
            );
        }
        Err(e) => fail(e),
    }
}

/// Cheap UTC-ish timestamp string for fallback filenames (no chrono dep).
fn chrono_like_ts() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{}", secs)
}

/// Process-wide monotonic counter, used to make task ids collision-proof.
static TASK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Build a task id that CANNOT collide within this process.
///
/// The ids used to be `ssh-<unix_seconds>` / `zm-dl-<unix_seconds>`, and the
/// task table is keyed by that string. AI clients routinely fan out parallel
/// tool calls, so two tasks starting inside the same wall-clock second got the
/// SAME id: the second `insert` destroyed the first task's entry while both
/// background drivers kept writing phase/progress/result into one record. For
/// `ssh_run` the collision also clobbered `exec_controls`, so `ssh_cancel`
/// could only reach the newer task and the older remote command became
/// uncancellable — and the older task's cleanup then deleted the newer
/// task's control handle.
fn unique_task_id(prefix: &str) -> String {
    use std::sync::atomic::Ordering;
    let seq = TASK_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{}-{}-{seq}", std::process::id(), chrono_like_ts())
}

// ============ ssh_run / ssh_status (async exec) ============
//
// Long-running commands (apt upgrade, git clone, docker pull, etc.) can't fit
// inside `ssh_exec`'s timeout — even max 1h can be hit, and a 30-minute wait
// inside a single tool call is bad UX for the AI. ssh_run launches the
// command in a background task and returns a task_id immediately; the AI
// polls ssh_status to follow progress.
//
// Reuses the same McpState.tasks table and TransferTask struct as zmodem_*,
// just with direction = "exec" and a different status renderer. Output is
// stored in the task's `result` field (json {exit_code, stdout, stderr})
// after completion; while running, the latest 4MB per stream is in
// `result_in_progress` (a custom field on TransferTask — see below).

/// One hour. Tasks older than this (since completion) are evicted on the
/// next ssh_status call or any new ssh_run, to keep the map from growing
/// unbounded.
const EXEC_TASK_TTL_SECS: u64 = 3600;

/// Background driver for an ssh_run task. Owns the SSH handle, runs the
/// command to completion, and updates the task entry in place as it
/// progresses. Spawned by the `ssh_run` tool call; never called directly.
async fn run_ssh_exec_task(
    state: &Arc<McpState>,
    task_id: &str,
    conn_name: &str,
    command: &str,
    needs_confirm: bool,
    max_runtime_secs: u64,
    idle_timeout_secs: u64,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) {
    let app = &state.app;
    let tasks = &state.tasks;
    let controls = &state.exec_controls;
    // Resolve the GUI badge target ONCE (plaintext DB lookup, no DEK needed).
    // Every phase transition below pushes to it; None = no tab to badge.
    // A name that no longer resolves simply means no badge — never a reason
    // to fail a task that is otherwise running fine.
    //
    // The same id is recorded on the task entry (TransferTask::conn_id) at
    // creation, so `ssh_cancel` can clear the badge even if this bg task has
    // not noticed the cancel yet. Reading it back from there keeps one source
    // of truth instead of two lookups that could disagree.
    let badge_conn: Option<String> = {
        let tasks = tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.get(task_id).and_then(|t| t.conn_id.clone())
    };
    /// Push a phase badge to the GUI (no-op when the connection can't be
    /// resolved, or the GUI isn't running). `None` clears it.
    let badge = |label: Option<&str>| {
        if let Some(cid) = &badge_conn {
            send_gui_task_progress(cid, label);
        }
    };

    // Helper closures: mark() and fail() mutate the shared task entry.
    // fail() mirrors the zmodem_*-style closure signature (just `String`) so
    // it slots directly into resolve_config_for_task's `&impl Fn(String)`
    // parameter — the partial-output tracking lives in the structured
    // result field of the task entry, updated by the streaming loop.
    let fail = |msg: String| {
        log_err(&format!("ssh_run [{}] failed: {}", task_id, msg));
        finish_durable_task(
            state,
            task_id,
            mcp_tasks::TaskStatus::Failed,
            Value::Null,
            Some(msg.clone()),
            false,
        );
        let mut tasks = tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = tasks.get_mut(task_id) {
            t.phase = TaskPhase::Failed;
            t.error = Some(msg);
        }
        // Always release the cancel control plane so a subsequent
        // ssh_cancel on this task_id (or a stale one) doesn't try to
        // touch a dropped watch::Sender.
        let mut controls = controls.lock().unwrap_or_else(|e| e.into_inner());
        controls.remove(task_id);
        // Drop the GUI badge: the task is over, the tab should stop claiming
        // work that is no longer running.
        badge(None);
    };

    // Phase 1: confirmation (if needed). Skipped for safe commands.
    if needs_confirm {
        let detail = format!(
            "ssh_run 在服务器 [{}] 上执行: {}{}",
            conn_name,
            command,
            danger_reasons_text(command)
        );
        if !confirm_or_session_allowed("ssh_run（后台执行）", &detail) {
            fail(denied_by_user_text("ssh_run", &detail));
            return;
        }
    } else {
        log(&format!("ssh_run [{}] 免确认: {}", task_id, command));
    }
    // 过了确认门：任务确实要跑了。此刻才亮角标 —— 确认中被拒的任务不该在标签上
    // 留下任何痕迹。
    badge(Some("等待执行"));
    if *cancel_rx.borrow() {
        finish_durable_task(
            state,
            task_id,
            mcp_tasks::TaskStatus::Cancelled,
            json!({"delivered": false}),
            Some("任务在执行前已取消".into()),
            false,
        );
        controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(task_id);
        return;
    }

    // Phase 2: resolve credentials. resolve_config_for_task handles GUI
    // launch + vault wait + decryption, and reports failures via fail().
    let config = match resolve_config_for_task(app, conn_name, Some("ssh"), &fail).await {
        Some(c) => c,
        None => return, // fail() already recorded
    };

    // Phase 3: dial + exec.
    {
        let mut tasks = tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = tasks.get_mut(task_id) {
            t.phase = TaskPhase::Connecting;
        }
    }
    badge(Some("连接中"));

    let handle = match ssh::dial_and_authenticate(app, &config, false).await {
        Ok(h) => h,
        Err(e) => {
            fail(format!("SSH 连接失败: {}", e));
            return;
        }
    };

    let mut channel = match handle.channel_open_session().await {
        Ok(c) => c,
        Err(e) => {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "fail", "en")
                .await;
            fail(format!("打开通道失败: {}", e));
            return;
        }
    };
    if let Err(e) = channel.exec(true, command).await {
        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "fail", "en")
            .await;
        fail(format!("exec 失败: {}", e));
        return;
    }

    // Phase 4: collect. No timeout here — the WHOLE POINT of ssh_run is to
    // allow commands that take longer than ssh_exec's max 1h. Cancellation
    // is via `ssh_cancel` (flips cancel_rx below); a runaway remote process
    // not responding to cancel falls back to closing the SSH channel which
    // makes channel.wait() return Eof/Close.
    {
        let mut tasks = tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = tasks.get_mut(task_id) {
            t.phase = TaskPhase::Transferring;
        }
    }
    badge(Some("执行中"));
    let _ = state.task_store.patch(task_id, |r| {
        r.status = mcp_tasks::TaskStatus::Running;
        r.phase = "running".into();
    });
    let started = std::time::Instant::now();
    let mut last_output = started;

    let mut stdout: Vec<u8> = Vec::new();
    let mut stderr: Vec<u8> = Vec::new();
    let mut exit_code: Option<u32> = None;
    let mut truncated = false;
    // Per-stream cap is configurable via MCP_SSH_MAX_OUTPUT_BYTES — see
    // the matching note in the ssh_exec collect block.
    let max = ssh_max_output_bytes();

    // Track whether the loop exited via the cancel arm of select!. We can't
    // use the exit_code from the channel cleanly after a cancel (the
    // remote process may or may not have flushed its exit status before we
    // yanked the channel), so we mark the task accordingly.
    let mut cancelled = false;
    let mut timed_out = false;

    use russh::ChannelMsg;
    let runtime_deadline = tokio::time::sleep(std::time::Duration::from_secs(max_runtime_secs));
    let idle_deadline =
        tokio::time::sleep(std::time::Duration::from_secs(idle_timeout_secs.max(1)));
    tokio::pin!(runtime_deadline);
    tokio::pin!(idle_deadline);
    loop {
        if started.elapsed().as_secs() >= max_runtime_secs {
            timed_out = true;
            break;
        }
        if idle_timeout_secs > 0 && last_output.elapsed().as_secs() >= idle_timeout_secs {
            timed_out = true;
            break;
        }
        tokio::select! {
            // Bias toward the channel: if a channel frame AND a cancel are
            // both ready at the same time, the cancel wins (we'd rather
            // stop than process one more batch of bytes).
            biased;
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    cancelled = true;
                    break;
                }
            }
            _ = &mut runtime_deadline, if !timed_out => {
                timed_out = true;
                break;
            }
            _ = &mut idle_deadline, if !timed_out && idle_timeout_secs > 0 => {
                timed_out = true;
                break;
            }
            msg = channel.wait() => match msg {
                Some(ChannelMsg::Data { ref data }) => {
                    durable_output(state, task_id, false, data);
                    last_output = std::time::Instant::now();
                    idle_deadline.as_mut().reset(tokio::time::Instant::now() + std::time::Duration::from_secs(idle_timeout_secs.max(1)));
                    if stdout.len() < max {
                        let room = max - stdout.len();
                        stdout.extend_from_slice(&data[..data.len().min(room)]);
                        if data.len() > room {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }
                }
                Some(ChannelMsg::ExtendedData { ref data, ext: 1 }) => {
                    durable_output(state, task_id, true, data);
                    last_output = std::time::Instant::now();
                    idle_deadline.as_mut().reset(tokio::time::Instant::now() + std::time::Duration::from_secs(idle_timeout_secs.max(1)));
                    if stderr.len() < max {
                        let room = max - stderr.len();
                        stderr.extend_from_slice(&data[..data.len().min(room)]);
                        if data.len() > room {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => exit_code = Some(exit_status),
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                Some(_) => {}
            }
        }
    }

    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "done", "en")
        .await;
    let (final_status, final_result, final_error, remote_running) = if cancelled {
        (
            mcp_tasks::TaskStatus::Cancelled,
            json!({"exit_code": null, "cancelled": true, "delivered": true}),
            Some("终止请求已发送，等待远端退出确认".into()),
            true,
        )
    } else if timed_out {
        (
            mcp_tasks::TaskStatus::TimedOut,
            json!({"exit_code": null, "timed_out": true, "delivered": true}),
            Some("任务达到运行或空闲超时".into()),
            true,
        )
    } else if let Some(code) = exit_code {
        (
            if code == 0 {
                mcp_tasks::TaskStatus::Succeeded
            } else {
                mcp_tasks::TaskStatus::Failed
            },
            json!({"exit_code": code, "interrupted": interrupted_json(code), "duration_ms": started.elapsed().as_millis() as u64}),
            if code == 0 {
                None
            } else {
                Some(format!("远端命令退出码 {code}"))
            },
            false,
        )
    } else {
        (
            mcp_tasks::TaskStatus::Unknown,
            json!({"exit_code": null, "delivered": true}),
            Some("远端未返回退出码，无法确认进程状态".into()),
            true,
        )
    };
    finish_durable_task(
        state,
        task_id,
        final_status,
        final_result,
        final_error,
        remote_running,
    );

    // Phase 5: finalize. Store final exit_code + accumulated output in
    // result so the AI sees it on the last poll. error stays None for
    // non-zero exit (that's not a task failure — the command ran to
    // completion; just returned non-zero). Cancelled tasks DO get an error
    // because the work didn't complete.
    {
        let mut tasks = tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = tasks.get_mut(task_id) {
            if cancelled {
                t.phase = TaskPhase::Failed;
                t.error = Some(format!(
                    "用户通过 ssh_cancel 取消（已收到 {} 字节 stdout / {} 字节 stderr）",
                    stdout.len(),
                    stderr.len()
                ));
                t.result = Some(json!({
                    "cancelled": true,
                    "stdout": strip_ansi(&String::from_utf8_lossy(&stdout)),
                    "stderr": strip_ansi(&String::from_utf8_lossy(&stderr)),
                }));
            } else if let Some(code) = exit_code {
                t.phase = TaskPhase::Done;
                t.result = Some(json!({
                    "exit_code": code,
                    "stdout": strip_ansi(&String::from_utf8_lossy(&stdout)),
                    "stderr": strip_ansi(&String::from_utf8_lossy(&stderr)),
                    "truncated": truncated,
                    // 128+signal shape (Ctrl-C = 130) — same flag ssh_exec
                    // emits, so a polled status is never confused with a clean
                    // no-output success.
                    "interrupted": interrupted_json(code),
                    "duration_ms": t.started_at.elapsed().as_millis() as u64,
                }));
            } else {
                // No ExitStatus: the channel ended without one — connection
                // dropped or the remote was signal-terminated. Reporting
                // phase=Done with exit_code 0 told the AI the long job
                // succeeded. `ssh_status` documents a Failed state for exactly
                // this ("the connection died") which the old code could never
                // actually produce.
                t.phase = TaskPhase::Failed;
                t.error = Some(
                    "远端未返回退出码：连接中断或进程被信号终止，任务结果未知（不能视为成功）"
                        .to_string(),
                );
                t.result = Some(json!({
                    "exit_code": serde_json::Value::Null,
                    // The exec request WAS written to the channel before the
                    // link died (this branch is only reachable after exec()
                    // succeeded), so the caller must treat the command as
                    // possibly-executed, not as a no-op.
                    "delivered": true,
                    "delivered_note": "exec 请求已写入 SSH 通道；远端是否执行完毕无法确认，重试前请先确认该命令是否幂等。",
                    "stdout": strip_ansi(&String::from_utf8_lossy(&stdout)),
                    "stderr": strip_ansi(&String::from_utf8_lossy(&stderr)),
                    "truncated": truncated,
                }));
            }
        }
    }
    // Release the cancel control entry — last thing the bg task does, so
    // even a panic in earlier code paths would (eventually) leave a stale
    // entry that only gets cleared by the next ssh_run on the same id
    // (effectively never — but harmless). Putting it here under the
    // non-cancelled branch means a cancelled task still cleans up.
    {
        let mut controls = controls.lock().unwrap_or_else(|e| e.into_inner());
        controls.remove(task_id);
    }
    // 任务收尾：角标必须消失。失败路径已经由 fail() 清过；这条覆盖
    // 「跑完 / 取消 / 无退出码」三种终点（它们不走 fail()）。
    badge(None);
    log(&format!(
        "ssh_run [{}] 完成: cancelled={} exit={:?} stdout={}B stderr={}B",
        task_id,
        cancelled,
        exit_code,
        stdout.len(),
        stderr.len()
    ));
}

/// Render a TransferTask (direction="exec") as the JSON the AI sees on
/// `ssh_status` polls. Skips the "X% / N bytes" wording that zmodem uses —
/// exec has no byte stream. The real payload (stdout/stderr/exit_code) is
/// in the `result` field; we also surface it as top-level keys for the
/// common case where the AI just wants the strings.

/// Periodic eviction of completed exec/zmodem tasks older than TTL.
/// Called lazily on each `ssh_status`/`zmodem_status` call so we don't
/// need a background timer task.
fn evict_stale_tasks(tasks: &Mutex<HashMap<String, TransferTask>>) {
    let mut tasks = match tasks.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    let now = std::time::Instant::now();
    let before = tasks.len();
    tasks.retain(|_, t| {
        // Only evict done/failed; running tasks are never stale.
        if matches!(t.phase, TaskPhase::Done | TaskPhase::Failed) {
            now.duration_since(t.started_at).as_secs() < EXEC_TASK_TTL_SECS
        } else {
            true
        }
    });
    let after = tasks.len();
    if before != after {
        log(&format!(
            "evict_stale_tasks: removed {} stale tasks ({} → {})",
            before - after,
            before,
            after
        ));
    }
}

// ============ Remote exec helpers ============

/// Run `cmd` on a fresh channel over `handle` and collect stdout + exit status.
///
/// The project-transfer tools used to `exec`, `sleep(3s)`, then drop the
/// channel — so BOTH the exit status and the `UPLOAD_OK` / `TAR_OK` sentinel
/// the command itself printed were thrown away. Every failure mode (sudo
/// prompting for a password, a read-only filesystem, python3 missing, a tar
/// that simply took longer than 3 seconds) was therefore reported to the AI
/// as a success. This returns both so the caller can actually check.
///
/// A missing `ExitStatus` is an error, never `0`: it means the connection
/// dropped or the remote process was signal-terminated, which is not a
/// successful run.
async fn exec_collect(
    handle: &russh::client::Handle<ssh::SshClient>,
    cmd: &str,
    what: &str,
    timeout_secs: u64,
) -> Result<(u32, String), String> {
    use russh::ChannelMsg;
    let mut channel = handle
        .channel_open_session()
        .await
        .map_err(|e| format!("{what}: 打开通道失败: {}", e))?;
    channel
        .exec(true, cmd)
        .await
        .map_err(|e| format!("{what}: 执行失败: {}", e))?;

    let collect = async {
        let mut out = String::new();
        let mut exit: Option<u32> = None;
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { ref data } => out.push_str(&String::from_utf8_lossy(data)),
                ChannelMsg::ExtendedData { ref data, ext: 1 } => {
                    out.push_str(&String::from_utf8_lossy(data))
                }
                ChannelMsg::ExitStatus { exit_status } => exit = Some(exit_status as u32),
                ChannelMsg::Eof | ChannelMsg::Close => break,
                _ => {}
            }
        }
        (out, exit)
    };

    let (out, exit) = tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), collect)
        .await
        .map_err(|_| format!("{what}: 远端命令超时（{timeout_secs}秒），已中止。"))?;

    let code = exit.ok_or_else(|| {
        format!("{what}: 远端未返回退出码（连接中断或进程被信号终止），结果未知。")
    })?;
    Ok((code, out))
}

// ============ SFTP helpers (same as CLI) ============

/// `open_sftp` with the failure rewritten into an actionable next step.
///
/// The reported symptom was `SFTP 会话失败: Timeout` twice in a row on a
/// connection whose `ssh_exec` answered in under a second — a dead end for a
/// caller that has no way to tell "the host has no sftp-server" from "the
/// handshake stalled". `open_sftp` already retries once on the timeout shape;
/// this wrapper adds the recovery path to the message so the AI moves to the
/// ZMODEM channel (the documented first choice for transfers anyway) instead
/// of retrying the same failing call.
async fn open_sftp_or_zmodem_hint(
    handle: &russh::client::Handle<ssh::SshClient>,
) -> Result<russh_sftp::client::SftpSession, String> {
    open_sftp(handle).await.map_err(|e| {
        format!(
            "{}（SFTP 子系统不可用。改用 ZMODEM 通道：`zmodem_upload` / `zmodem_download`（远端 sz/rz，受限环境也能用），仍失败再考虑该主机确实没有 SFTP）",
            e
        )
    })
}

/// Is this SFTP-open failure worth retrying?
///
/// The reported P0 was `SFTP 会话失败: Timeout` on a host whose SSH exec
/// channel answered in under a second. That is the shape of a transient
/// handshake stall (server still spawning the subsystem, a slow sftp-server
/// under load), not of a host that has no SFTP at all — those fail with a
/// subsystem rejection, which is immediate and deterministic.
///
/// Only timeout-shaped failures retry. A permission denial or "subsystem
/// not supported" retried once would just double the latency before the
/// same answer.
fn sftp_open_failure_is_retryable(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("timeout") || m.contains("timed out") || m.contains("超时")
}

/// One host of an `ssh_exec_many` batch: dial, exec, collect, write the log.
///
/// Returns the per-host result entry. NEVER fails the batch: every error path
/// produces an entry with `ok: false` and an `error_kind`, so one unreachable
/// host doesn't take the other N-1 down with it.
///
/// The log file is written even on failure (it holds whatever partial output
/// arrived, plus the error text) — "which hosts failed and why" is the first
/// question asked after a sweep, and answering it from memory is how the
/// 52-file loss happened.
async fn run_one_batch_host(
    app: &AppState,
    conn_name: &str,
    config: ConnectionConfig,
    command: &str,
    timeout: u64,
    max_output: usize,
    out_dir: &std::path::Path,
    host_index: usize,
) -> Value {
    let safe = format!(
        "{:03}-{}",
        host_index + 1,
        sanitize_filename_segment(conn_name)
    );
    let log_path = out_dir.join(format!("{}.log", safe));

    let handle = match ssh::dial_and_authenticate(app, &config, false).await {
        Ok(h) => h,
        Err(e) => {
            let msg = format!("SSH 连接失败: {}", e);
            write_batch_log(&log_path, conn_name, command, "", "", &msg);
            return json!({
                "connection": conn_name,
                "ok": false,
                "exit_code": serde_json::Value::Null,
                "bytes": 0,
                "error": msg,
                "error_kind": classify_error(&msg),
                "log": log_path.to_string_lossy(),
            });
        }
    };

    let mut channel = match handle.channel_open_session().await {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("打开通道失败: {}", e);
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "fail", "en")
                .await;
            write_batch_log(&log_path, conn_name, command, "", "", &msg);
            return json!({
                "connection": conn_name,
                "ok": false,
                "exit_code": serde_json::Value::Null,
                "bytes": 0,
                "error": msg,
                "error_kind": classify_error(&msg),
                "log": log_path.to_string_lossy(),
            });
        }
    };
    if let Err(e) = channel.exec(true, command).await {
        let msg = format!("exec 失败: {}", e);
        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "fail", "en")
            .await;
        write_batch_log(&log_path, conn_name, command, "", "", &msg);
        return json!({
            "connection": conn_name,
            "ok": false,
            "exit_code": serde_json::Value::Null,
            "bytes": 0,
            "error": msg,
            "error_kind": classify_error(&msg),
            "log": log_path.to_string_lossy(),
        });
    }

    // Per-stream cap identical to ssh_exec's collect loop, so a chatty host
    // can't balloon this process's memory. The log file gets the FULL stream
    // (uncapped) — the cap only bounds what we buffer for the summary.
    let mut stdout: Vec<u8> = Vec::new();
    let mut stderr: Vec<u8> = Vec::new();
    let mut exit_code: Option<u32> = None;
    let mut truncated = false;
    let mut full_stdout = match std::fs::File::create(out_dir.join(format!("{}.stdout.log", safe)))
    {
        Ok(f) => f,
        Err(e) => {
            return json!({"connection": conn_name, "ok": false, "error": e.to_string(), "error_kind": error_kind::INTERNAL})
        }
    };
    let mut full_stderr = match std::fs::File::create(out_dir.join(format!("{}.stderr.log", safe)))
    {
        Ok(f) => f,
        Err(e) => {
            return json!({"connection": conn_name, "ok": false, "error": e.to_string(), "error_kind": error_kind::INTERNAL})
        }
    };
    let collect = async {
        use russh::ChannelMsg;
        use std::io::Write;
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Data { ref data }) => {
                    if let Err(e) = full_stdout.write_all(data) {
                        log_err(&format!("批量 stdout 落盘失败: {e}"));
                    }
                    if stdout.len() < max_output {
                        let room = max_output - stdout.len();
                        stdout.extend_from_slice(&data[..data.len().min(room)]);
                        if data.len() > room {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }
                }
                Some(ChannelMsg::ExtendedData { ref data, ext: 1 }) => {
                    if let Err(e) = full_stderr.write_all(data) {
                        log_err(&format!("批量 stderr 落盘失败: {e}"));
                    }
                    if stderr.len() < max_output {
                        let room = max_output - stderr.len();
                        stderr.extend_from_slice(&data[..data.len().min(room)]);
                        if data.len() > room {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => exit_code = Some(exit_status),
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                Some(_) => {}
            }
        }
    };
    let timed_out = tokio::time::timeout(std::time::Duration::from_secs(timeout), collect)
        .await
        .is_err();
    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "done", "en")
        .await;

    let stdout_s = String::from_utf8_lossy(&stdout).into_owned();
    let stderr_s = String::from_utf8_lossy(&stderr).into_owned();
    let bytes = stdout.len() + stderr.len();

    if timed_out {
        // The remote process was NOT killed — the channel close only stops our
        // reading of it. Say so, the same way ssh_exec does.
        let msg = format!("命令超时（{}秒未完成）；远端进程可能仍在运行", timeout);
        write_batch_log(&log_path, conn_name, command, &stdout_s, &stderr_s, &msg);
        return json!({
            "connection": conn_name,
            "ok": false,
            "exit_code": serde_json::Value::Null,
            "bytes": bytes,
            "timed_out": true,
            "error": msg,
            "error_kind": error_kind::TIMEOUT,
            "log": log_path.to_string_lossy(),
        });
    }

    // A missing ExitStatus is NOT exit code 0 — same invariant as ssh_exec.
    let Some(code) = exit_code else {
        let msg =
            "远端未返回退出码：连接中断或进程被信号终止，结果未知（不能视为成功）".to_string();
        write_batch_log(&log_path, conn_name, command, &stdout_s, &stderr_s, &msg);
        return json!({
            "connection": conn_name,
            "ok": false,
            "exit_code": serde_json::Value::Null,
            "bytes": bytes,
            "error": msg,
            "error_kind": error_kind::CONNECTION_LOST,
            "log": log_path.to_string_lossy(),
        });
    };

    write_batch_log(&log_path, conn_name, command, &stdout_s, &stderr_s, "");
    json!({
        "connection": conn_name,
        // `ok` means "the command ran and exited 0" — a non-zero exit is a
        // successful EXECUTION with a failing command, which the caller must
        // be able to tell apart from "we never reached the host".
        "ok": code == 0,
        "exit_code": code,
        "bytes": bytes,
        "truncated": truncated,
        "interrupted": interrupted_json(code),
        "log": log_path.to_string_lossy(),
        "stdout_log": out_dir.join(format!("{}.stdout.log", safe)).to_string_lossy(),
        "stderr_log": out_dir.join(format!("{}.stderr.log", safe)).to_string_lossy(),
    })
}

/// Write one batch host's log: a small header, then stdout, then stderr.
///
/// The header carries the connection and command so a log file found later
/// (or handed to someone else) is self-describing — the whole point of the
/// on-disk artifacts is that they outlive the conversation.
fn write_batch_log(
    path: &std::path::Path,
    conn_name: &str,
    command: &str,
    stdout: &str,
    stderr: &str,
    error: &str,
) {
    use std::io::Write;
    let body = format!(
        "# connection: {}\n# command: {}\n{}{}\n--- stdout ---\n{}\n--- stderr ---\n{}\n",
        conn_name,
        command,
        if error.is_empty() {
            String::new()
        } else {
            format!("# error: {}\n", error)
        },
        "",
        stdout,
        stderr
    );
    if let Err(e) = std::fs::write(path, body) {
        // A failed log write must not fail the host's result — the caller
        // still gets the inline summary, just without the artifact.
        log_err(&format!("写入批量日志失败 [{}]: {}", path.display(), e));
    }
}

/// Reduce a connection name to a safe single filename segment.
///
/// Connection names carry `user@host` plus optional group paths
/// (`/production/prod-db`), and Windows forbids `\ / : * ? " < > |` in names.
/// Keeping the result readable (not a hash) matters: these files are read by
/// humans after the fact.
fn sanitize_filename_segment(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();
    // Trim edge dots/spaces (Windows ignores them, which would collide two
    // distinct names) and cap the length so a long group path can't exceed
    // the filesystem's component limit.
    let trimmed = cleaned.trim().trim_matches(|c| c == '.' || c == ' ');
    let capped: String = trimmed.chars().take(80).collect();
    if capped.is_empty() {
        "unnamed".to_string()
    } else {
        capped
    }
}

/// Open an SFTP session, retrying ONCE on a timeout-shaped handshake failure.
///
/// Each attempt opens a fresh subsystem channel — `get_sftp_session` in
/// sftp.rs does the same (there is no cached SftpSession anywhere in this
/// codebase), so a retry is a new channel on the same SSH connection, not a
/// reconnect. When both attempts fail the LAST error is returned unchanged
/// in shape, so existing callers' error strings stay valid.
async fn open_sftp(
    handle: &russh::client::Handle<ssh::SshClient>,
) -> Result<russh_sftp::client::SftpSession, String> {
    match open_sftp_once(handle).await {
        Ok(s) => Ok(s),
        Err(first) if sftp_open_failure_is_retryable(&first) => {
            log(&format!("[sftp] 首次握手超时，重试一次: {}", first));
            match open_sftp_once(handle).await {
                Ok(s) => Ok(s),
                Err(second) => Err(format!("{}（已自动重试一次仍失败）", second)),
            }
        }
        Err(e) => Err(e),
    }
}

/// One SFTP subsystem handshake: open channel → request subsystem → INIT.
async fn open_sftp_once(
    handle: &russh::client::Handle<ssh::SshClient>,
) -> Result<russh_sftp::client::SftpSession, String> {
    let channel = handle
        .channel_open_session()
        .await
        .map_err(|e| format!("SFTP 通道失败: {}", e))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| format!("SFTP 子系统失败: {}", e))?;
    russh_sftp::client::SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| format!("SFTP 会话失败: {}", e))
}

async fn sftp_list_dir(
    sftp: &russh_sftp::client::SftpSession,
    path: &str,
) -> Result<Vec<FileEntry>, String> {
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut rf = sftp
        .open(remote)
        .await
        .map_err(|e| format!("打开远程文件失败: {}", e))?;
    let mut lf = tokio::fs::File::create(local)
        .await
        .map_err(|e| format!("创建本地文件失败: {}", e))?;
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let n = rf
            .read(&mut buf)
            .await
            .map_err(|e| format!("读取失败: {}", e))?;
        if n == 0 {
            break;
        }
        lf.write_all(&buf[..n])
            .await
            .map_err(|e| format!("写入失败: {}", e))?;
    }
    // 本地句柄也要显式冲刷并在失败时报错 —— 否则「已下载」可能在磁盘满 /
    // 权限问题时对一份残缺文件成立。
    lf.flush()
        .await
        .map_err(|e| format!("本地落盘失败（磁盘空间?）: {}", e))?;
    Ok(())
}

async fn sftp_upload_file_exact(
    sftp: &russh_sftp::client::SftpSession,
    local: &str,
    remote_path: &str,
) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut lf = tokio::fs::File::open(local)
        .await
        .map_err(|e| format!("打开本地文件失败: {}", e))?;
    let mut rf = sftp
        .create(remote_path)
        .await
        .map_err(|e| format!("创建远程文件失败: {}", e))?;
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let n = lf
            .read(&mut buf)
            .await
            .map_err(|e| format!("读取失败: {}", e))?;
        if n == 0 {
            break;
        }
        rf.write_all(&buf[..n])
            .await
            .map_err(|e| format!("写入失败: {}", e))?;
    }
    rf.flush()
        .await
        .map_err(|e| format!("远端落盘失败: {}", e))?;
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
    let mut lf = tokio::fs::File::open(local)
        .await
        .map_err(|e| format!("打开本地文件失败: {}", e))?;
    let mut rf = sftp
        .create(&remote_path)
        .await
        .map_err(|e| format!("创建远程文件失败: {}", e))?;
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let n = lf
            .read(&mut buf)
            .await
            .map_err(|e| format!("读取失败: {}", e))?;
        if n == 0 {
            break;
        }
        rf.write_all(&buf[..n])
            .await
            .map_err(|e| format!("写入失败: {}", e))?;
    }
    // flush() 等待所有在途写确认。旧代码写的是 `let _ = rf.flush().await;` ——
    // 远端磁盘满 / 超配额时这个错误被吞掉，工具照样回「已上传」，AI 与用户都
    // 以为文件完整。落盘失败必须冒泡成全量失败。
    rf.flush()
        .await
        .map_err(|e| format!("远端落盘失败（磁盘空间或配额?）: {}", e))?;
    Ok(())
}

// ============ Logging to file (stdout is reserved for JSON-RPC only) ============
//
// Two files, both rotated daily by epoch-day (same day formula as the GUI's
// logger) and pruned on startup to a 7-day retention window:
//
//   <config_dir>/myshell/logs/mcp-<day>.log        — base (info/正常流程)
//   <config_dir>/myshell/logs/mcp-error-<day>.log  — errors only
//
// Error entries go to the error file ONLY (never duplicated into the base
// file): a support report can then be sent as just the error file, and the
// base file keeps a clean trace of what the session actually did.
//
// The directory is `dirs::config_dir()` — the same one the GUI uses — so on
// Linux the two processes no longer log into different roots (the previous
// `dirs::data_dir()` only coincided with it on Windows).
//
// Every write is best-effort: a failed log must never break the JSON-RPC
// session (a panic here kills the AI client's connection). The writer is kept
// open across calls (a day rollover reopens it) instead of the old
// open-append-close per line.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::LazyLock;

/// Retention window, mirroring the GUI's 7-day policy.
const LOG_RETENTION_SECS: u64 = 7 * 24 * 60 * 60;

/// Cap on a single log line. Tool-call args can embed multi-KB heredocs; with
/// no cap a full session produced a 3.1 MB file. Tail dropped, length reported
/// (git-style).
const LOG_LINE_MAX: usize = 4000;

/// Log directory resolved once: `<config_dir>/myshell/logs` — the same root
/// the GUI logger uses (the previous `dirs::data_dir()` only coincided with it
/// on Windows). `None` = logging disabled (dir uncreatable). Creation also
/// prunes files past the retention window, so a long-idle install cleans up on
/// its next start.
static LOG_DIR: LazyLock<Option<std::path::PathBuf>> = LazyLock::new(|| {
    let dir = dirs::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("myshell")
        .join("logs");
    if std::fs::create_dir_all(&dir).is_err() {
        return None;
    }
    prune_old_logs(&dir);
    Some(dir)
});

/// Best-effort deletion of `mcp*.log` files (base, error, and the pre-rotation
/// bare `mcp.log`) last modified more than the retention window ago.
fn prune_old_logs(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let cutoff = match std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(LOG_RETENTION_SECS))
    {
        Some(c) => c,
        None => return,
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("mcp") || !name.ends_with(".log") {
            continue;
        }
        if entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|mt| mt < cutoff)
            .unwrap_or(false)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Epoch-day index (seconds / 86400) — the shared day formula, and the suffix
/// in the file names (`mcp-<day>.log` / `mcp-error-<day>.log`).
fn log_day() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / 86400)
        .unwrap_or(0)
}

/// Open (append/create) one of the two daily files. `error=false` → base file.
fn open_log(dir: &std::path::Path, day: u64, error: bool) -> Option<std::fs::File> {
    let name = if error {
        format!("mcp-error-{}.log", day)
    } else {
        format!("mcp-{}.log", day)
    };
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(name))
        .ok()
}

/// The two open handles for the current day. A day rollover drops and reopens
/// them. `disabled` latches after an open failure so a read-only disk doesn't
/// cost an open() syscall per log line.
#[derive(Default)]
struct LogFiles {
    day: u64,
    base: Option<std::fs::File>,
    error: Option<std::fs::File>,
    disabled: bool,
}

static LOG_FILES: LazyLock<Mutex<LogFiles>> = LazyLock::new(|| Mutex::new(LogFiles::default()));

/// Write one line, timestamped, to the daily base or error file under `dir`.
/// Errors go to the error file exclusively — a support report can then be just
/// that file, and the base file stays a clean trace of the session. Unwritable
/// log files are fatal to nothing: this is called from the JSON-RPC loop and a
/// panic here would take the client's connection down with it.
fn write_line(files: &mut LogFiles, dir: &std::path::Path, error: bool, msg: &str) {
    if files.disabled {
        return;
    }
    let day = log_day();
    if files.day != day {
        files.day = day;
        files.base = None;
        files.error = None;
    }
    let slot = if error {
        &mut files.error
    } else {
        &mut files.base
    };
    if slot.is_none() {
        match open_log(dir, day, error) {
            Some(f) => *slot = Some(f),
            None => {
                files.disabled = true;
                return;
            }
        }
    }
    let line = compose_line(msg);
    let Some(target) = slot.as_mut() else { return };
    let _ = target.write_all(line.as_bytes());
    let _ = target.write_all(b"\n");
}

fn log_to(error: bool, msg: &str) {
    let Some(dir) = LOG_DIR.as_ref() else { return };
    let mut files = LOG_FILES.lock().unwrap_or_else(|e| e.into_inner());
    write_line(&mut files, dir, error, msg);
}

/// `[HH:MM:SS] <msg>`, truncated on a UTF-8 boundary when over `LOG_LINE_MAX`.
fn compose_line(msg: &str) -> String {
    let head = chrono::Local::now().format("%H:%M:%S");
    if msg.len() <= LOG_LINE_MAX {
        return format!("[{}] {}", head, msg);
    }
    let mut cut = LOG_LINE_MAX;
    while cut > 0 && !msg.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "[{}] {}… [truncated, {} chars total]",
        head,
        &msg[..cut],
        msg.len()
    )
}

/// Base log: normal lifecycle, tool calls, decisions.
fn log(msg: &str) {
    log_to(false, msg);
}

/// Error log: failures the user should be able to hand over for diagnosis.
fn log_err(msg: &str) {
    log_to(true, msg);
}

/// Per-stream stdout/stderr cap for ssh_exec and ssh_run. Configurable via
/// the `MCP_SSH_MAX_OUTPUT_BYTES` env var (read once at startup); defaults
/// to 4 MiB. The atomic makes it cheap to read on every channel-data chunk
/// without a lock — writes only happen at startup (or via the env-var
/// setter below if we ever expose it).
///
/// Why configurable: deploys of big projects (`docker pull` of a 1GB image,
/// `npm install` on a huge monorepo) generate output streams well past
/// 4 MiB. The previous hardcoded cap silently truncated and the AI had no
/// way to know — the fix is to bump this via env var, redirect to a
/// server-side log file (recommended) and `sftp_download` it, or just
/// raise the cap for the one-off job.
static SSH_MAX_OUTPUT_BYTES: AtomicUsize = AtomicUsize::new(4 * 1024 * 1024);

/// Read the current per-stream output cap. Cheap (atomic load) — called on
/// every channel-data chunk in the collect loops.
fn ssh_max_output_bytes() -> usize {
    SSH_MAX_OUTPUT_BYTES.load(Ordering::Relaxed)
}

fn log_init() {
    // Force the log dir + retention prune now so startup is deterministic
    // (LazyLock would otherwise initialize on the first log call).
    LazyLock::force(&LOG_DIR);

    // Pick up the per-stream output cap from MCP_SSH_MAX_OUTPUT_BYTES. Env
    // var is read once at startup so the read path stays a cheap atomic
    // load. Clamped to [64 KiB, 1 GiB] — below 64 KiB is useless for any
    // real command, above 1 GiB would risk OOM on a chatty job. Invalid
    // values are silently ignored (the default sticks); we log the reason
    // so the operator knows.
    if let Ok(raw) = std::env::var("MCP_SSH_MAX_OUTPUT_BYTES") {
        match raw.trim().parse::<usize>() {
            Ok(n) if n >= 64 * 1024 && n <= 1024 * 1024 * 1024 => {
                SSH_MAX_OUTPUT_BYTES.store(n, Ordering::Relaxed);
                log(&format!("MCP_SSH_MAX_OUTPUT_BYTES = {} bytes", n));
            }
            Ok(_) => log_err(&format!(
                "MCP_SSH_MAX_OUTPUT_BYTES={} 越界，保持默认 4 MiB（合法范围 64 KiB ~ 1 GiB）",
                raw
            )),
            Err(e) => log_err(&format!(
                "MCP_SSH_MAX_OUTPUT_BYTES={:?} 解析失败，保持默认 4 MiB：{}",
                raw, e
            )),
        }
    }
}

// ============ Main ============

#[tokio::main]
async fn main() {
    log_init();
    log("MCP server starting");

    // Initialize database
    let conn = match db::init_db() {
        Ok(c) => c,
        Err(e) => {
            log_err(&format!("数据库初始化失败: {}", e));
            std::process::exit(1);
        }
    };
    let _ = db::migrate_legacy_schema(&conn);

    let app = AppState {
        db: Arc::new(Mutex::new(conn)),
        ssh_sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
        ftp_sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
        local_sessions: Arc::new(Mutex::new(std::collections::HashMap::new())),
        zmodem_files: Arc::new(Mutex::new(std::collections::HashMap::new())),
        dek: Arc::new(Mutex::new(None)),
        transfer_cancels: Arc::new(Mutex::new(std::collections::HashMap::new())),
        port_forwards: Arc::new(forward::ForwardManager::new()),
        upload_caps: Arc::new(Mutex::new(std::collections::HashMap::new())),
    };

    log("AppState initialized");

    // SECURITY: The MCP server no longer reads the vault passphrase from the
    // OS keyring or auto-unlocks the vault. Instead, all credential access is
    // delegated to the GUI: ssh_exec runs in a GUI terminal tab (the user has
    // unlocked the vault there), and SFTP tools ask the GUI to decrypt the
    // connection config via IPC (get_connection_secrets). The DEK here stays
    // None permanently — the MCP server cannot access any server on its own.

    let writer = Arc::new(Mutex::new(std::io::BufWriter::new(std::io::stdout())));
    let state = Arc::new(McpState {
        app,
        task_store: mcp_tasks::TaskStore::default(),
        notify: Some(writer.clone()),
        connection_cache: Mutex::new(None),
        tasks: Arc::new(Mutex::new(std::collections::HashMap::new())),
        exec_controls: Arc::new(Mutex::new(std::collections::HashMap::new())),
        zmodem_cancels: Arc::new(Mutex::new(std::collections::HashMap::new())),
        local_wait_cancels: Mutex::new(std::collections::HashSet::new()),
        local_wait_requests: Mutex::new(std::collections::HashMap::new()),
    });
    log("MCP server ready — waiting for first message on stdin");

    // MCP stdio loop.
    //
    // stdin is read inline (blocking); each `tools/call` runs in its own task
    // so a slow command no longer deafens the server. Previously the loop
    // awaited every call, so while one `ssh_exec` ran (up to an hour), a
    // second request — including `ssh_status` / `ssh_cancel` — sat unread in
    // the pipe until it finished. Clients that issue parallel tool calls now
    // get real parallelism, and cancellation stays reachable.
    //
    // stdout is shared behind a Mutex: responses from concurrent tasks must
    // never interleave mid-line. We still flush inside write_message_raw —
    // buffering without flush is exactly what causes client-side initialize
    // timeouts.
    let stdin = std::io::stdin();
    let stdin_lock = stdin.lock();
    let mut reader = std::io::BufReader::new(stdin_lock);
    state.task_store.reconcile_after_restart().ok();
    state.task_store.prune().ok();
    watch_task_notifications(Arc::clone(&state));
    // In-flight tool calls: on EOF we let them deliver their responses instead
    // of exiting out from under a client that half-closed stdin.
    let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    while let Some(msg) = read_message_raw(&mut reader) {
        let method = msg["method"].as_str().unwrap_or("").to_string();
        let id = msg["id"].clone();
        log(&format!("recv: method={:?} id={}", method, id));

        match method.as_str() {
            "initialize" => {
                // MCP 2025-06-18 introduced `instructions` in the InitializeResult:
                // a global preamble the client prepends to the conversation so the
                // agent knows when/why to prefer these tools over its own. Older
                // clients (2024-11-05) ignore the field, so it's safe to always
                // send it. protocolVersion stays at 2024-11-05 for max compat —
                // the spec is bidirectional within the same major version.
                let response = jsonrpc_response(
                    &id,
                    json!({
                        "protocolVersion": "2024-11-05",
                        "capabilities": { "tools": {} },
                        "serverInfo": {
                            "name": "myshell-mcp",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "instructions": SERVER_INSTRUCTIONS
                    }),
                );
                write_out(&writer, &response);
                log(&format!("sent: initialize response id={}", id));
            }

            "notifications/initialized" => {
                log("recv: notifications/initialized (no response needed)");
            }

            "notifications/cancelled" => {
                if let Some(request_id) = msg["params"]["requestId"].as_str() {
                    let active = state
                        .local_wait_requests
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains_key(request_id);
                    if active {
                        state
                            .local_wait_cancels
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(request_id.to_string());
                    }
                }
            }

            "tools/list" => {
                let response = jsonrpc_response(&id, tool_definitions());
                write_out(&writer, &response);
                log(&format!("sent: tools/list response id={}", id));
            }

            "tools/call" => {
                let tool_name = msg["params"]["name"].as_str().unwrap_or("").to_string();
                let args = msg["params"]["arguments"].clone();
                log(&format!("tool call: {} args={}", tool_name, args));

                let state = Arc::clone(&state);
                if tool_name == "ssh_wait" {
                    if let (Some(request_id), Some(task_id)) =
                        (id.as_str(), args["task_id"].as_str())
                    {
                        state
                            .local_wait_requests
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(request_id.to_string(), task_id.to_string());
                    }
                }
                let writer = Arc::clone(&writer);
                let in_flight = Arc::clone(&in_flight);
                in_flight.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let result = match call_tool(&state, &tool_name, &args, id.as_str()).await {
                        Ok(v) => v,
                        Err(e) => {
                            // The AI sees the error inline; the error log keeps
                            // the record after the conversation is gone.
                            log_err(&format!("tool {} 失败: {}", tool_name, e));
                            tool_error(None, e)
                        }
                    };
                    write_out(&writer, &jsonrpc_response(&id, result));
                    if tool_name == "ssh_wait" {
                        if let Some(request_id) = id.as_str() {
                            state
                                .local_wait_requests
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(request_id);
                        }
                    }
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                });
            }

            "ping" => {
                let response = jsonrpc_response(&id, json!({}));
                write_out(&writer, &response);
                log(&format!("sent: ping response id={}", id));
            }

            _ => {
                // Unknown method — respond with MethodNotFound for requests (has id),
                // ignore unknown notifications (no id).
                if !id.is_null() {
                    let response =
                        jsonrpc_error(&id, -32601, &format!("Method not found: {}", method));
                    write_out(&writer, &response);
                    log(&format!(
                        "sent: method-not-found id={} method={}",
                        id, method
                    ));
                }
            }
        }
    }
    // stdin closed. Give in-flight calls a bounded grace period to deliver
    // their responses (a client that half-closes stdin but still waits for a
    // result would otherwise lose it), then exit. The cap keeps a hung remote
    // command from pinning this process forever after the client is gone.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while in_flight.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    if in_flight.load(Ordering::SeqCst) > 0 {
        log_err("stdin 已关闭，仍有未完成的工具调用；超过 30 秒宽限期后退出");
    }
    log("stdin loop ended — exiting");
}

/// Serialize concurrent responses through one writer. Held only for the
/// duration of a single write+flush, so it never becomes a bottleneck.
fn write_out(writer: &Arc<Mutex<std::io::BufWriter<std::io::Stdout>>>, msg: &Value) {
    match writer.lock() {
        Ok(mut w) => write_message_raw(&mut *w, msg),
        Err(_) => {}
    }
}
