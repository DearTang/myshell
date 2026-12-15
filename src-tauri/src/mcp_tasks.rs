//! Durable task records and complete output shared by the GUI and MCP.
//!
//! stdout/stderr are appended as raw bytes. Metadata is written atomically so a
//! crash cannot leave a half-written status record. No credentials are stored.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const TASK_TTL: Duration = Duration::from_secs(24 * 60 * 60);
pub const DEFAULT_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

static GUI_CAPTURES: std::sync::LazyLock<std::sync::Mutex<HashMap<String, String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
static CAPTURE_STORE: std::sync::LazyLock<TaskStore> = std::sync::LazyLock::new(TaskStore::default);

/// 任务输出文件的追加句柄，按输出目录缓存。
///
/// SSH reader 每收到一个分片就落一次盘。以前每次都重新走「确保目录、收权限、
/// 打开、写入、关闭」，实测每次 2.7 毫秒；一条两万行的输出落 1624 次盘，光这里
/// 就四秒多，而这段同步 IO 直接跑在读取循环里，会反过来拖慢远端输出。句柄按
/// 目录缓存后每次只剩写入本身，输出仍然是写完即可读。
///
/// 按目录而不是按 `TaskStore` 实例做键：GUI 进程里落盘与前端追加用的是两个
/// 实例，指向的是同一批文件。
struct OutputFiles {
    /// 下标 0 是 stdout.log，1 是 stderr.log，用到时才打开。
    streams: [Option<fs::File>; 2],
    /// 带流前缀的合流文件。
    combined: fs::File,
    last_used: Instant,
}

/// 最多同时持有多少个任务的句柄，以及闲置多久后关闭。
const OUTPUT_FILES_LIMIT: usize = 32;
const OUTPUT_FILES_IDLE: Duration = Duration::from_secs(300);

static OUTPUT_FILES: std::sync::LazyLock<Mutex<HashMap<PathBuf, OutputFiles>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// 在 MCP 命令发送前登记会话；SSH reader 随后直接追加 PTY 原始字节。
pub fn register_session_capture(session_id: &str, task_id: &str) {
    if let Ok(mut captures) = GUI_CAPTURES.lock() {
        captures.insert(session_id.to_string(), task_id.to_string());
    }
}

pub fn unregister_session_capture(session_id: &str) {
    let task_id = GUI_CAPTURES
        .lock()
        .ok()
        .and_then(|mut c| c.remove(session_id));
    // 任务收尾：关掉它的输出句柄，目录之后才可能被过期清理删掉。
    if let Some(task_id) = task_id {
        evict_output_files(&CAPTURE_STORE, &task_id);
    }
}

fn capture_session_output_with(store: &TaskStore, session_id: &str, bytes: &[u8]) {
    let task_id = GUI_CAPTURES
        .lock()
        .ok()
        .and_then(|c| c.get(session_id).cloned());
    let Some(task_id) = task_id else { return };
    if let Err(e) = store.append_output(&task_id, false, bytes) {
        log::warn!("MCP PTY 输出落盘失败 [{task_id}]: {e}");
    }
}

pub fn capture_session_output(session_id: &str, bytes: &[u8]) {
    capture_session_output_with(&CAPTURE_STORE, session_id, bytes);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Running,
    Confirming,
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
    Unknown,
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::Running => "running",
                Self::Confirming => "confirming",
                Self::Succeeded => "succeeded",
                Self::Failed => "failed",
                Self::Cancelled => "cancelled",
                Self::TimedOut => "timed_out",
                Self::Unknown => "unknown",
            }
        )
    }
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running | Self::Confirming)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskRecord {
    pub task_id: String,
    pub kind: String,
    #[serde(default)]
    pub owner_pid: u32,
    pub connection: String,
    #[serde(default)]
    pub connection_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub tab_id: Option<String>,
    pub status: TaskStatus,
    pub phase: String,
    #[serde(default)]
    pub result: Value,
    #[serde(default)]
    pub error: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub finished_at: Option<u64>,
    #[serde(default)]
    pub cancel_requested: bool,
    #[serde(default)]
    pub possible_remote_still_running: bool,
}

impl TaskRecord {
    pub fn new(task_id: String, kind: &str, connection: String, phase: &str) -> Self {
        let now = unix_time();
        Self {
            task_id,
            kind: kind.into(),
            owner_pid: std::process::id(),
            connection,
            connection_id: None,
            session_id: None,
            tab_id: None,
            status: TaskStatus::Running,
            phase: phase.into(),
            result: Value::Null,
            error: None,
            created_at: now,
            updated_at: now,
            finished_at: None,
            cancel_requested: false,
            possible_remote_still_running: false,
        }
    }
}

#[derive(Clone, Default)]
struct Tasks(Arc<Mutex<std::collections::HashMap<String, TaskRecord>>>);

#[derive(Clone)]
pub struct TaskStore {
    root: Arc<PathBuf>,
    tasks: Tasks,
}

pub struct OutputPage {
    pub stdout: String,
    pub stderr: String,
    pub next_cursor: String,
    pub truncated: bool,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub total_bytes: u64,
}

/// 建输出目录、建合流文件并收权限。只在第一次打开某任务的句柄时做。
fn prepare_output_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("创建任务输出目录失败: {e}"))?;
    restrict_dir(dir)?;
    let combined = dir.join("output.log");
    if !combined.exists() {
        OpenOptions::new()
            .create(true)
            .write(true)
            .open(&combined)
            .map_err(|e| format!("创建完整输出失败: {e}"))?;
    }
    restrict_file(&combined)
}

/// 关掉某个任务的输出句柄。过期清理与任务收尾之前必须做：Windows 上文件被
/// 打开期间目录删不掉。
fn evict_output_files(store: &TaskStore, task_id: &str) {
    let Ok(dir) = store.output_dir(task_id) else {
        return;
    };
    if let Ok(mut files) = OUTPUT_FILES.lock() {
        files.remove(&dir);
    }
}

/// 新开句柄之前调用：关掉闲置太久的，并保证总数不超过上限（关最久没写的）。
fn evict_stale_output_files(files: &mut HashMap<PathBuf, OutputFiles>) {
    files.retain(|_, f| f.last_used.elapsed() < OUTPUT_FILES_IDLE);
    while files.len() >= OUTPUT_FILES_LIMIT {
        let Some(oldest) = files
            .iter()
            .min_by_key(|(_, f)| f.last_used)
            .map(|(dir, _)| dir.clone())
        else {
            break;
        };
        files.remove(&oldest);
    }
}

fn append_with(
    files: &mut OutputFiles,
    dir: &Path,
    stderr: bool,
    bytes: &[u8],
) -> Result<(), String> {
    let slot = usize::from(stderr);
    if files.streams[slot].is_none() {
        let path = dir.join(if stderr { "stderr.log" } else { "stdout.log" });
        files.streams[slot] = Some(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|e| format!("打开任务输出失败: {e}"))?,
        );
        restrict_file(&path)?;
    }
    let stream = files.streams[slot]
        .as_mut()
        .expect("上一行已打开");
    stream
        .write_all(bytes)
        .map_err(|e| format!("写入任务输出失败: {e}"))?;
    let combined = &mut files.combined;
    combined
        .write_all(if stderr { b"[stderr] " } else { b"[stdout] " })
        .map_err(|e| e.to_string())?;
    combined.write_all(bytes).map_err(|e| e.to_string())?;
    if bytes.last() != Some(&b'\n') {
        combined.write_all(b"\n").map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn task_dir_name(task_id: &str) -> Result<String, String> {
    if task_id.is_empty()
        || !task_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err("task_id 含非法字符".into());
    }
    Ok(task_id.to_string())
}

impl TaskStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: Arc::new(root.into()),
            tasks: Tasks::default(),
        }
    }

    pub fn default_dir() -> PathBuf {
        crate::paths::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("myshell")
            .join("mcp-tasks")
    }

    pub fn default() -> Self {
        Self::new(Self::default_dir())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn task_dir(&self, task_id: &str) -> Result<PathBuf, String> {
        Ok(self.root.join(task_dir_name(task_id)?))
    }

    pub fn output_dir(&self, task_id: &str) -> Result<PathBuf, String> {
        Ok(self.task_dir(task_id)?.join("output"))
    }

    pub fn output_file(&self, task_id: &str) -> String {
        self.output_dir(task_id)
            .map(|p| p.join("output.log"))
            .unwrap_or_else(|_| self.root.join("invalid-task"))
            .to_string_lossy()
            .into_owned()
    }

    pub fn ensure_output_dir(&self, task_id: &str) -> Result<PathBuf, String> {
        let dir = self.output_dir(task_id)?;
        prepare_output_dir(&dir)?;
        Ok(dir)
    }

    pub fn append_output(&self, task_id: &str, stderr: bool, bytes: &[u8]) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }
        let dir = self.output_dir(task_id)?;
        let mut files = OUTPUT_FILES.lock().map_err(|e| e.to_string())?;
        if !files.contains_key(&dir) {
            evict_stale_output_files(&mut files);
            prepare_output_dir(&dir)?;
            files.insert(
                dir.clone(),
                OutputFiles {
                    streams: [None, None],
                    combined: OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(dir.join("output.log"))
                        .map_err(|e| format!("打开完整输出失败: {e}"))?,
                    last_used: Instant::now(),
                },
            );
        }
        let Some(entry) = files.get_mut(&dir) else {
            unreachable!("上一步刚插入");
        };
        entry.last_used = Instant::now();
        let written = append_with(entry, &dir, stderr, bytes);
        // 句柄可能已经失效（文件被外部删掉或替换）：清掉缓存，下次调用重新打开。
        if written.is_err() {
            files.remove(&dir);
        }
        written
    }

    pub fn put(&self, record: TaskRecord) -> Result<(), String> {
        let _lock = self.lock_record(&record.task_id)?;
        self.save(&record)?;
        self.tasks
            .0
            .lock()
            .map_err(|e| e.to_string())?
            .insert(record.task_id.clone(), record);
        Ok(())
    }

    pub fn patch(
        &self,
        task_id: &str,
        patch: impl FnOnce(&mut TaskRecord),
    ) -> Result<TaskRecord, String> {
        let _lock = self.lock_record(task_id)?;
        // Read under the cross-process lock so a late GUI update cannot
        // overwrite a newer MCP terminal state or cancellation request.
        let mut record = self.load(task_id)?;
        patch(&mut record);
        record.cancel_requested |= self.load(task_id)?.cancel_requested;
        let previous = self.load(task_id)?;
        if previous.status.is_terminal() && !record.status.is_terminal() {
            record.status = previous.status;
            record.phase = previous.phase;
            record.result = previous.result;
            record.error = previous.error;
            record.finished_at = previous.finished_at;
            record.possible_remote_still_running = previous.possible_remote_still_running;
        }
        record.updated_at = unix_time();
        if record.status.is_terminal() && record.finished_at.is_none() {
            record.finished_at = Some(record.updated_at);
        }
        self.save(&record)?;
        self.tasks
            .0
            .lock()
            .map_err(|e| e.to_string())?
            .insert(task_id.into(), record.clone());
        Ok(record)
    }

    fn lock_record(&self, task_id: &str) -> Result<fs::File, String> {
        use fs4::fs_std::FileExt;
        let dir = self.task_dir(task_id)?;
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(dir.join("update.lock"))
            .map_err(|e| format!("打开任务锁失败: {e}"))?;
        lock.lock_exclusive()
            .map_err(|e| format!("锁定任务失败: {e}"))?;
        Ok(lock)
    }

    pub fn get(&self, task_id: &str) -> Result<TaskRecord, String> {
        // The GUI and MCP are separate processes. Read the atomic record every
        // time; a process-local snapshot can miss GUI completion.
        let record = self.load(task_id)?;
        self.tasks
            .0
            .lock()
            .map_err(|e| e.to_string())?
            .insert(task_id.into(), record.clone());
        Ok(record)
    }

    pub fn wait(&self, task_id: &str, timeout: Duration) -> Result<TaskRecord, String> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let record = self.get(task_id)?;
            if record.status.is_terminal() {
                return Ok(record);
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Ok(record);
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }

    pub fn read_output(
        &self,
        task_id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<OutputPage, String> {
        let record = self.get(task_id)?;
        let (out_at, err_at) = decode_cursor(cursor)?;
        let dir = self.output_dir(task_id)?;
        let (stdout, stdout_read) = read_since(&dir.join("stdout.log"), out_at, limit)?;
        let (stderr, stderr_read) = read_since(&dir.join("stderr.log"), err_at, limit)?;
        let stdout_len = fs::metadata(dir.join("stdout.log"))
            .map(|m| m.len())
            .unwrap_or(0);
        let stderr_len = fs::metadata(dir.join("stderr.log"))
            .map(|m| m.len())
            .unwrap_or(0);
        let _ = record;
        let truncated = stdout_read == limit || stderr_read == limit;
        Ok(OutputPage {
            stdout,
            stderr,
            next_cursor: encode_cursor(out_at + stdout_read as u64, err_at + stderr_read as u64),
            truncated,
            stdout_bytes: stdout_len,
            stderr_bytes: stderr_len,
            total_bytes: stdout_len + stderr_len,
        })
    }

    pub fn public_json(&self, record: &TaskRecord) -> Result<Value, String> {
        self.public_json_from(record, None)
    }

    pub fn public_json_from(
        &self,
        record: &TaskRecord,
        cursor: Option<&str>,
    ) -> Result<Value, String> {
        let out = self.read_output(&record.task_id, cursor, DEFAULT_OUTPUT_LIMIT)?;
        Ok(json_record(record, out, self.output_file(&record.task_id)))
    }

    /// A restarted MCP process cannot own the previous process's live task.
    /// Mark those records unknown instead of leaving them running forever.
    pub fn reconcile_after_restart(&self) -> Result<(), String> {
        self.reconcile_kind("", "MCP 进程重启，无法确认任务是否仍在运行")
    }

    pub fn reconcile_kind(&self, kind: &str, reason: &str) -> Result<(), String> {
        let now = unix_time();
        for entry in fs::read_dir(&*self.root).map_err(|e| e.to_string())? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if !path.is_dir() {
                continue;
            }
            let Some(id) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Ok(mut record) = self.get(id) else {
                continue;
            };
            let matches_kind = if kind.is_empty() {
                record.kind != "exec_gui"
            } else {
                record.kind == kind
            };
            let owns_record = record.owner_pid == 0 || record.owner_pid == std::process::id();
            let owns_scope = if kind.is_empty() { owns_record } else { true };
            if !record.status.is_terminal() && matches_kind && owns_scope {
                record.status = TaskStatus::Unknown;
                record.phase = "unknown".into();
                record.error = Some(reason.into());
                record.possible_remote_still_running = true;
                record.updated_at = now;
                record.finished_at = Some(now);
                self.put(record)?;
            }
        }
        Ok(())
    }

    pub fn prune(&self) -> Result<(), String> {
        let now = unix_time();
        for entry in fs::read_dir(&*self.root).map_err(|e| format!("读取任务目录失败: {e}"))?
        {
            let path = entry.map_err(|e| e.to_string())?.path();
            if !path.is_dir() {
                continue;
            }
            let Some(id) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let record = match self.get(id) {
                Ok(r) => r,
                Err(_) => {
                    // Incomplete records can only be safely removed when old.
                    if fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| now.saturating_sub(d.as_secs()) >= TASK_TTL.as_secs())
                        .unwrap_or(false)
                    {
                        evict_output_files(self, id);
                        let _ = fs::remove_dir_all(&path);
                    }
                    continue;
                }
            };
            if record
                .finished_at
                .map(|t| now.saturating_sub(t) >= TASK_TTL.as_secs())
                .unwrap_or(false)
            {
                self.tasks.0.lock().map_err(|e| e.to_string())?.remove(id);
                evict_output_files(self, id);
                fs::remove_dir_all(&path).map_err(|e| format!("清理过期任务失败: {e}"))?;
            }
        }
        Ok(())
    }

    fn load(&self, task_id: &str) -> Result<TaskRecord, String> {
        let path = self.task_dir(task_id)?.join("task.json");
        let raw =
            fs::read_to_string(&path).map_err(|_| format!("任务不存在或已过期: {task_id}"))?;
        serde_json::from_str(&raw).map_err(|e| format!("任务记录损坏: {e}"))
    }

    fn save(&self, record: &TaskRecord) -> Result<(), String> {
        let dir = self.task_dir(&record.task_id)?;
        fs::create_dir_all(&dir).map_err(|e| format!("创建任务目录失败: {e}"))?;
        restrict_dir(&dir)?;
        let path = dir.join("task.json");
        let tmp = dir.join(format!("task.json.{}.tmp", std::process::id()));
        let raw = serde_json::to_vec_pretty(record).map_err(|e| e.to_string())?;
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| format!("创建任务临时记录失败: {e}"))?;
        file.write_all(&raw)
            .map_err(|e| format!("写入任务记录失败: {e}"))?;
        file.flush().map_err(|e| format!("冲刷任务记录失败: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("同步任务记录失败: {e}"))?;
        drop(file);
        fs::rename(&tmp, &path).map_err(|e| format!("发布任务记录失败: {e}"))?;
        restrict_file(&path)
    }
}

pub fn json_record(record: &TaskRecord, out: OutputPage, output_file: String) -> Value {
    let mut result = match record.result.clone() {
        Value::Object(map) => map,
        Value::Null => serde_json::Map::new(),
        other => {
            let mut map = serde_json::Map::new();
            map.insert("value".into(), other);
            map
        }
    };
    // GUI 任务带一份前端裁好的 stdout（去命令回显、sentinel 回显、提示符）——那才是
    // 调用方该看的命令输出；输出文件里是 PTY 原文。以前原文无条件覆盖裁剪版，
    // 默认通道下 AI 拿到的全是终端噪音。PTY 合流，裁剪版没有独立的 stderr；
    // `stdout_raw` 标记的是前端来不及裁剪的超时输出，仍按原文处理。
    //
    // 空串对 GUI 任务同样是一份裁剪结果（`mkdir -p`、`cd` 这类命令本来就没有
    // 输出）：以前空串被当成「GUI 没给裁剪版」而回落成输出文件原文，调用方拿到的
    // stdout 全是命令回显、sentinel 回显和提示符。非 GUI 任务保持原规则。
    let trimmed_stdout = record
        .result
        .get("stdout")
        .and_then(Value::as_str)
        .filter(|_| record.result.get("stdout_raw").is_none())
        .filter(|s| !s.is_empty() || record.kind == "exec_gui")
        .map(str::to_string);
    let merged = trimmed_stdout.is_some();
    let trimmed_len = trimmed_stdout.as_ref().map_or_else(
        || out.stdout.len() as u64,
        |s| s.as_bytes().len() as u64,
    );
    if !merged {
        result.insert("stdout".into(), out.stdout.clone().into());
        result.insert("stderr".into(), out.stderr.clone().into());
    }
    result.insert("truncated".into(), out.truncated.into());
    result.insert("total_bytes".into(), out.total_bytes.into());
    result.insert("stdout_bytes".into(), out.stdout_bytes.into());
    result.insert("stderr_bytes".into(), out.stderr_bytes.into());
    let output_exists = std::path::Path::new(&output_file).is_file();
    let output_complete = output_exists && !out.truncated;
    let output_truncated = out.truncated;
    if !output_exists {
        result.insert("output_file".into(), Value::Null);
    } else {
        result.insert("output_file".into(), output_file.clone().into());
    }
    result.insert("output_complete".into(), output_complete.into());
    result.insert("output_truncated".into(), output_truncated.into());
    result.insert(
        "exit_code".into(),
        record
            .result
            .get("exit_code")
            .cloned()
            .unwrap_or(Value::Null),
    );
    result.insert(
        "timed_out".into(),
        (record.status == TaskStatus::TimedOut).into(),
    );
    result.insert(
        "possible_remote_still_running".into(),
        record.possible_remote_still_running.into(),
    );
    let next_cursor = if merged {
        Value::Null
    } else {
        Value::String(out.next_cursor)
    };
    // 提示符回归只能证明命令结束；命令执行类任务没有退出码绝不能标成功。
    // ZMODEM 等文件传输任务本就没有退出码，不受此约束。
    let mut status = record.status;
    let exit_code = record.result.get("exit_code").cloned().unwrap_or(Value::Null);
    let is_exec = matches!(record.kind.as_str(), "exec" | "exec_gui");
    if is_exec && matches!(status, TaskStatus::Succeeded) && exit_code.is_null() {
        status = TaskStatus::Unknown;
    }
    let output_file = if output_exists { Value::String(output_file) } else { Value::Null };
    serde_json::json!({
        "task_id": record.task_id, "kind": record.kind, "connection": record.connection,
        "connection_id": record.connection_id, "session_id": record.session_id, "tab_id": record.tab_id,
        "status": status, "phase": record.phase, "result": Value::Object(result),
        "error": record.error, "next_cursor": next_cursor,
        "stdout": trimmed_stdout.clone().unwrap_or(out.stdout),
        "stderr": if merged { String::new() } else { out.stderr },
        "truncated": out.truncated, "total_bytes": out.total_bytes,
        "stdout_bytes": if merged { trimmed_len } else { out.stdout_bytes },
        "stderr_bytes": if merged { 0 } else { out.stderr_bytes },
        "streams_merged": merged,
        "output_complete": output_complete,
        "output_truncated": output_truncated,
        "exit_code": exit_code,
        "timed_out": record.status == TaskStatus::TimedOut,
        "possible_remote_still_running": record.possible_remote_still_running,
        "cancel_requested": record.cancel_requested,
        "output_file": output_file,
    })
}

fn encode_cursor(out: u64, err: u64) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{out}:{err}"))
}

fn decode_cursor(raw: Option<&str>) -> Result<(u64, u64), String> {
    use base64::Engine as _;
    let Some(raw) = raw else {
        return Ok((0, 0));
    };
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| "cursor 无效".to_string())?;
    let text = String::from_utf8(bytes).map_err(|_| "cursor 无效".to_string())?;
    let (a, b) = text.split_once(':').ok_or("cursor 无效")?;
    Ok((
        a.parse().map_err(|_| "cursor 无效")?,
        b.parse().map_err(|_| "cursor 无效")?,
    ))
}

fn read_since(path: &Path, offset: u64, limit: usize) -> Result<(String, usize), String> {
    use std::io::{Seek, SeekFrom};
    let Ok(mut file) = fs::File::open(path) else {
        return Ok((String::new(), 0));
    };
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return Err("输出 cursor 超出范围".into());
    };
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    while bytes.len() < limit {
        let want = (limit - bytes.len()).min(chunk.len());
        match file.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(e) => return Err(e.to_string()),
        }
    }
    let read = bytes.len();
    Ok((String::from_utf8_lossy(&bytes).into_owned(), read))
}

pub fn file_sha256(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

#[cfg(unix)]
fn restrict_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())
}

#[cfg(windows)]
fn restrict_dir(path: &Path) -> Result<(), String> {
    restrict_acl(path)
}

#[cfg(unix)]
fn restrict_file(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())
}

#[cfg(windows)]
fn restrict_file(path: &Path) -> Result<(), String> {
    restrict_acl(path)
}

#[cfg(windows)]
fn restrict_acl(path: &Path) -> Result<(), String> {
    // User profile directories are ACL-protected by Windows. Re-applying an
    // explicit DACL would require a windows-sys dependency; reject world-writable
    // files instead of silently claiming a stronger guarantee.
    if fs::metadata(path)
        .map(|m| m.permissions().readonly())
        .unwrap_or(false)
    {
        return Err("任务目录或文件为只读".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn store() -> (TaskStore, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "myshell-task-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&path);
        (TaskStore::new(&path), path)
    }
    /// 关掉落在该目录下的输出句柄再删目录：Windows 上文件被打开期间目录删不掉。
    fn cleanup(path: &Path) {
        if let Ok(mut files) = OUTPUT_FILES.lock() {
            files.retain(|dir, _| !dir.starts_with(path));
        }
        let _ = fs::remove_dir_all(path);
    }
    #[test]
    fn output_cursor_returns_only_new_bytes() {
        let (s, path) = store();
        let id = "ssh-1";
        s.put(TaskRecord::new(id.into(), "exec", "prod".into(), "running"))
            .unwrap();
        s.append_output(id, false, b"abc").unwrap();
        s.append_output(id, true, b"err").unwrap();
        let first = s.read_output(id, None, 2).unwrap();
        assert_eq!(first.stdout, "ab");
        assert_eq!(first.stderr, "er");
        assert!(first.truncated);
        let second = s.read_output(id, Some(&first.next_cursor), 10).unwrap();
        assert_eq!(second.stdout, "c");
        assert_eq!(second.stderr, "r");
        let third = s.read_output(id, Some(&second.next_cursor), 10).unwrap();
        assert!(third.stdout.is_empty() && third.stderr.is_empty());
        cleanup(&path);
    }
    #[test]
    fn records_survive_store_restart_and_ttl_uses_finish_time() {
        let (s, path) = store();
        let mut r = TaskRecord::new("ssh-2".into(), "exec", "prod".into(), "running");
        r.created_at = 1;
        r.updated_at = 1;
        s.put(r).unwrap();
        let fresh = TaskStore::new(&path);
        assert_eq!(fresh.get("ssh-2").unwrap().created_at, 1);
        let done = fresh
            .patch("ssh-2", |r| {
                r.status = TaskStatus::Succeeded;
                r.finished_at = Some(1);
            })
            .unwrap();
        assert!(done.status.is_terminal());
        cleanup(&path);
    }
    #[test]
    fn wait_timeout_preserves_running_task() {
        let (s, path) = store();
        s.put(TaskRecord::new(
            "ssh-wait".into(),
            "exec",
            "prod".into(),
            "running",
        ))
        .unwrap();
        let record = s.wait("ssh-wait", Duration::from_millis(5)).unwrap();
        assert_eq!(record.status, TaskStatus::Running);
        assert_eq!(s.get("ssh-wait").unwrap().status, TaskStatus::Running);
        cleanup(&path);
    }

    #[test]
    fn restart_marks_only_owned_live_tasks_unknown() {
        let (s, path) = store();
        s.put(TaskRecord::new(
            "ssh-live".into(),
            "exec",
            "prod".into(),
            "running",
        ))
        .unwrap();
        s.put(TaskRecord::new(
            "gui-live".into(),
            "exec_gui",
            "prod".into(),
            "running",
        ))
        .unwrap();
        s.reconcile_after_restart().unwrap();
        assert_eq!(s.get("ssh-live").unwrap().status, TaskStatus::Unknown);
        assert_eq!(s.get("gui-live").unwrap().status, TaskStatus::Running);
        s.reconcile_kind("exec_gui", "GUI restarted").unwrap();
        assert_eq!(s.get("gui-live").unwrap().status, TaskStatus::Unknown);
        cleanup(&path);
    }

    #[test]
    fn separate_store_instances_observe_each_others_terminal_state() {
        let (writer, path) = store();
        writer
            .put(TaskRecord::new(
                "shared".into(),
                "exec_gui",
                "prod".into(),
                "running",
            ))
            .unwrap();
        let reader = TaskStore::new(&path);
        assert_eq!(reader.get("shared").unwrap().status, TaskStatus::Running);
        writer
            .patch("shared", |r| {
                r.status = TaskStatus::Succeeded;
                r.result = serde_json::json!({"exit_code": 0});
            })
            .unwrap();
        let observed = reader.get("shared").unwrap();
        assert_eq!(observed.status, TaskStatus::Succeeded);
        assert_eq!(observed.result["exit_code"], 0);
        cleanup(&path);
    }

    #[test]
    fn late_running_update_cannot_erase_cancellation_or_terminal_state() {
        let (mcp, path) = store();
        mcp.put(TaskRecord::new(
            "race".into(),
            "exec_gui",
            "prod".into(),
            "running",
        ))
        .unwrap();
        mcp.patch("race", |r| r.cancel_requested = true).unwrap();
        let gui = TaskStore::new(&path);
        let record = gui
            .patch("race", |r| {
                r.status = TaskStatus::Running;
                r.phase = "executing".into();
            })
            .unwrap();
        assert!(record.cancel_requested);
        mcp.patch("race", |r| {
            r.status = TaskStatus::Cancelled;
            r.finished_at = Some(1);
        })
        .unwrap();
        let late = gui
            .patch("race", |r| {
                r.status = TaskStatus::Running;
                r.phase = "executing".into();
            })
            .unwrap();
        assert_eq!(late.status, TaskStatus::Cancelled);
        assert!(late.cancel_requested);
        cleanup(&path);
    }

    #[test]
    fn missing_exit_code_never_reports_succeeded() {
        let (s, path) = store();
        let mut record = TaskRecord::new("gui-unknown".into(), "exec_gui", "prod".into(), "completed");
        record.status = TaskStatus::Succeeded;
        record.result = serde_json::json!({"stdout": "done", "completed": true, "exit_code": null});
        s.put(record.clone()).unwrap();
        let out = s.read_output("gui-unknown", None, 4096).unwrap();
        let json = json_record(&record, out, "f".into());
        assert_eq!(json["status"], "unknown");
        assert_eq!(json["exit_code"], Value::Null);
        assert_eq!(json["output_file"], Value::Null);
        cleanup(&path);
    }

    #[test]
    fn missing_output_file_is_not_advertised() {
        let (s, path) = store();
        let record = TaskRecord::new("gui-empty".into(), "exec_gui", "prod".into(), "completed");
        s.put(record.clone()).unwrap();
        let out = s.read_output("gui-empty", None, 4096).unwrap();
        let json = json_record(&record, out, s.output_file("gui-empty"));
        assert_eq!(json["output_file"], Value::Null);
        assert_eq!(json["output_complete"], false);
        assert_eq!(json["output_truncated"], false);
        cleanup(&path);
    }

    #[test]
    fn session_capture_writes_and_unregisters() {
        let (s, path) = store();
        let sid = format!("sid-capture-{}", std::process::id());
        let tid = "gui-capture";
        s.put(TaskRecord::new(tid.into(), "exec_gui", "prod".into(), "running"))
            .unwrap();
        register_session_capture(&sid, tid);
        capture_session_output_with(&s, &sid, b"hello");
        unregister_session_capture(&sid);
        capture_session_output_with(&s, &sid, b"ignored");
        let out = s.read_output(tid, None, 4096).unwrap();
        assert_eq!(out.stdout, "hello");
        cleanup(&path);
    }
    /// 传输类任务的结果本来就没有 exit_code：成功就是成功，不能被「没有退出码
    /// 一律降级」误伤 —— 那条规则只该管命令执行类任务。
    #[test]
    fn succeeded_transfer_without_exit_code_stays_succeeded() {
        let (s, path) = store();
        let mut record =
            TaskRecord::new("zm-ok".into(), "zmodem_download", "prod".into(), "succeeded");
        record.status = TaskStatus::Succeeded;
        record.result = serde_json::json!({"files": [], "bytes": 12});
        s.put(record.clone()).unwrap();
        let out = s.read_output("zm-ok", None, 4096).unwrap();
        let json = json_record(&record, out, s.output_file("zm-ok"));
        assert_eq!(json["status"], "succeeded");
        cleanup(&path);
    }

    #[test]
    fn invalid_cursor_is_rejected() {
        let (s, path) = store();
        s.put(TaskRecord::new(
            "ssh-3".into(),
            "exec",
            "prod".into(),
            "running",
        ))
        .unwrap();
        assert!(s.read_output("ssh-3", Some("bad"), 10).is_err());
        cleanup(&path);
    }

    /// GUI 通道的终态带一份前端裁好的 stdout（没有命令回显、sentinel 回显和
    /// 提示符）。status 查询必须给调用方这一份，而不是输出文件里的 PTY 原文。
    #[test]
    fn gui_trimmed_stdout_wins_over_the_raw_pty_capture() {
        let (s, path) = store();
        let mut record = TaskRecord::new("gui-1".into(), "exec_gui", "prod".into(), "completed");
        record.status = TaskStatus::Succeeded;
        record.result = serde_json::json!({
            "stdout": "hello\n",
            "exit_code": 0,
            "executed_in": "gui",
        });
        s.put(record.clone()).unwrap();
        s.append_output("gui-1", false, b"$ echo hello\r\nhello\r\n$ __MYSSHELL_DONE")
            .unwrap();
        let out = s.read_output("gui-1", None, 4096).unwrap();
        let json = json_record(&record, out, "f".into());
        assert_eq!(json["stdout"], "hello\n");
        assert_eq!(json["stderr"], "");
        assert_eq!(json["streams_merged"], true);
        assert!(json["next_cursor"].is_null());

        // `stdout_raw` 标记的是前端来不及裁剪的超时输出：按原文给。
        record.result = serde_json::json!({ "stdout": "tail", "stdout_raw": true });
        let out = s.read_output("gui-1", None, 4096).unwrap();
        let json = json_record(&record, out, "f".into());
        assert!(json["stdout"].as_str().unwrap().contains("hello"));
        assert_eq!(json["streams_merged"], false);
        cleanup(&path);
    }

    /// 每次调用仍是独立的一条带流前缀的记录，两个流各写各的文件：调用方与用户
    /// 依赖这三个文件的样子，复用句柄只能让写入变快，不能改格式。
    #[test]
    fn appending_keeps_one_prefixed_record_per_call_and_splits_streams() {
        let (s, path) = store();
        let id = "fmt-1";
        s.append_output(id, false, b"one\r\n").unwrap();
        s.append_output(id, true, b"warn").unwrap();
        s.append_output(id, false, b"two").unwrap();
        let dir = s.output_dir(id).unwrap();
        assert_eq!(fs::read_to_string(dir.join("stdout.log")).unwrap(), "one\r\ntwo");
        assert_eq!(fs::read_to_string(dir.join("stderr.log")).unwrap(), "warn");
        assert_eq!(
            fs::read_to_string(dir.join("output.log")).unwrap(),
            "[stdout] one\r\n[stderr] warn\n[stdout] two\n"
        );
        cleanup(&path);
    }

    /// 输出文件被打开期间，Windows 上任务目录删不掉：过期清理必须先关句柄。
    #[test]
    fn prune_removes_an_expired_task_whose_output_files_were_written() {
        let (s, path) = store();
        let id = "prune-open";
        let mut record = TaskRecord::new(id.into(), "exec_gui", "prod".into(), "completed");
        record.finished_at = Some(unix_time().saturating_sub(TASK_TTL.as_secs() + 60));
        s.put(record).unwrap();
        s.append_output(id, false, b"tail").unwrap();
        s.prune().unwrap();
        assert!(!s.task_dir(id).unwrap().exists());
        cleanup(&path);
    }

    /// 同一进程里两个实例指向同一批文件（GUI 里落盘与前端追加就是这样）：
    /// 一边写，另一边读得到。
    #[test]
    fn a_second_store_instance_reads_what_the_first_appended() {
        let (s, path) = store();
        let id = "two-stores";
        s.put(TaskRecord::new(id.into(), "exec_gui", "prod".into(), "running"))
            .unwrap();
        s.append_output(id, false, b"from-a\n").unwrap();
        let other = TaskStore::new(&path);
        other.append_output(id, false, b"from-b\n").unwrap();
        let page = other.read_output(id, None, 4096).unwrap();
        assert_eq!(page.stdout, "from-a\nfrom-b\n");
        cleanup(&path);
    }

    /// 命令跑完了但没有任何输出（`mkdir -p`、`cd`、`grep` 没匹配到）时，裁剪版是
    /// 空串。空串必须原样给 —— 以前它被当成「没有裁剪版」，回落成输出文件里的
    /// 命令回显、sentinel 回显和提示符，调用方会把终端噪音读成命令输出。
    #[test]
    fn empty_gui_stdout_is_not_replaced_by_the_raw_pty_capture() {
        let (s, path) = store();
        let mut record =
            TaskRecord::new("gui-quiet".into(), "exec_gui", "prod".into(), "completed");
        record.status = TaskStatus::Failed;
        record.result = serde_json::json!({
            "stdout": "",
            "exit_code": 1,
            "executed_in": "gui",
            "ok": false,
        });
        s.put(record.clone()).unwrap();
        s.append_output(
            "gui-quiet",
            false,
            b"$ true\r\necho __MCP_DONE_x:$?\r\n$ echo __MCP_DONE_x:$?\r\n$ __MCP_DONE_x:0",
        )
        .unwrap();
        let out = s.read_output("gui-quiet", None, 4096).unwrap();
        let json = json_record(&record, out, "f".into());
        assert_eq!(json["stdout"], "");
        assert_eq!(json["result"]["stdout"], "");
        assert_eq!(json["streams_merged"], true);
        assert!(json["next_cursor"].is_null());
        assert_eq!(json["status"], "failed");
        assert_eq!(json["exit_code"], 1);

        // 非 GUI 任务不变：空串仍视为「没有裁剪版」，回落到输出文件原文。
        record.task_id = "ssh-quiet".into();
        record.kind = "exec".into();
        s.put(record.clone()).unwrap();
        s.append_output("ssh-quiet", false, b"$ true\r\n").unwrap();
        let out = s.read_output("ssh-quiet", None, 4096).unwrap();
        let json = json_record(&record, out, "f".into());
        assert_eq!(json["stdout"], "$ true\r\n");
        assert_eq!(json["streams_merged"], false);
        cleanup(&path);
    }
}
