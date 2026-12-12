# MyShell MCP 接入规范

给**编写 MCP 客户端适配层**的人（以及让 AI 调用 MyShell 的人）。目标是让接入方一次就能发对请求，而不是靠反复试错。

> 运行时的 AI agent 读的是服务器通过 `initialize` 返回的 `instructions` 字段与各工具的 `inputSchema`；
> 本文件是给**人**看的同一套规则的完整版。两者内容一致，以服务器返回的为准。

---

## 一、最重要的一条：命令用 `command_b64` 传

### 问题

shell 命令嵌进 JSON 字符串时有**两层互不兼容的转义**：

```
JSON 字符串层  →  反斜杠、双引号必须转义
shell 层       →  单引号、$、反引号、花括号是元字符
```

两层叠在一起，只要有一个字符转义错了，字符串会被静默截断，客户端报出的是这种**没有信息量**的错误：

| 实际报错 | 真实原因 |
|---|---|
| `Unterminated string` | 命令里的 `"` 或 `\` 把 JSON 字符串提前截断 |
| `Invalid escape character $` | `\$` 不是合法 JSON 转义 |
| `Expected '}'` | shell 的 `{`/`}` 与 JSON 结构混淆 |

**这类错误由 MCP 客户端在请求发出前抛出，服务器根本收不到请求**——所以它不会出现在 MyShell 的日志里，服务端也无从帮助诊断。

### 规范

命令包含下列**任意一个**字符时，改用 `command_b64`：

```
"   '   \   $   `   {   }   |   ;   换行
```

`command_b64` 是命令 UTF-8 字节的标准 base64。base64 字符集只有 `A-Za-z0-9+/=`，**在 JSON 层和 shell 层都不需要任何转义**，这一类失败从根上消失。

```jsonc
// 不要这样（会被两层转义夹击）
{ "name": "ssh_exec",
  "arguments": { "connection": "prod-db",
                 "command": "grep -n 'HeartbeatThread\\|Controller' /x.conf" } }

// 这样
{ "name": "ssh_exec",
  "arguments": { "connection": "prod-db",
                 "command_b64": "Z3JlcCAtbiAnSGVhcnRiZWF0VGhyZWFkXHxDb250cm9sbGVyJyAveC5jb25m" } }
```

- 简单命令（`uptime`、`ls /var/log`）继续用 `command` 即可，**没有废弃**。
- 两个参数都给时，`command_b64` 优先。
- schema 用 `anyOf` 表达「二选一」，不是 `required: ["command"]` —— 若你的客户端做严格 schema 校验，请按 `anyOf` 实现。

### 怎么生成

```python
import base64, json
cmd = "grep -n 'HeartbeatThread\\|Controller' /x.conf"
args = {"connection": "prod-db",
        "command_b64": base64.b64encode(cmd.encode()).decode()}
```

### 另一条更好的路：别发命令

要读文件内容，用 **`ssh_read_text`**：路径作为普通 JSON 参数传入，由 MyShell 内部处理转义（优先 SFTP，无 SFTP 时回退 shell 并对路径做单引号转义）。**不要**再手拼 `cat` / `echo` / heredoc。

反过来要**写**文件内容（凭据、API key、配置值、脚本），用 **`ssh_write_text`**：内容用 `content_b64` 传，字节经 SFTP 通道直达文件，远端 shell 完全不解析它。**不要**用 `ssh_exec` + heredoc / `echo` 写凭据——那会把每个字节过一遍交互式 shell 的行编辑器，字符污染就发生在这里。

```python
args = {"connection": "prod-db",
        "remote_path": "/opt/app/.env",
        "content_b64": base64.b64encode(b"MINIMAX_API_KEY=sk-cp-...\n").decode()}
```

`mode` 默认 `overwrite`，传 `"append"` 则追加到文件末尾。目标路径命中敏感路径（与 `ssh_read_text` 共用同一份路径清单）时同样弹人工确认。

---

## 一之二、选对执行通道：`exec_channel`

`ssh_exec` 的 `exec_channel` 有两个值：

| 值 | 语义 | 适用 |
|---|---|---|
| `gui`（默认） | 在可见的 MyShell 终端标签页里执行，**每个 MCP 客户端进程复用各自的一条持久 shell**（多客户端互不串台），退出码取 shell 的 `$?` | 用户想旁观；短命令；只读探查 |
| `pipe` | 直连 SSH exec 通道（等价 `ssh host 'cmd'`），无 PTY、无 shell 状态、退出码来自远端进程本身 | 写凭据、长命令、含 `|` `;` `2>&1` / heredoc、上一次 `gui` 结果疑似被污染 |

默认值没有变，仍是 `gui`；只有显式传 `"pipe"` 才走直连通道。两边的命令规则与确认弹窗完全一致。

`gui` 通道**不是**每次调用的独立会话：同一 MCP 客户端进程内，cwd、环境变量、未闭合的引号都会带到下一次调用（不同客户端进程各自一条 shell，互不可见）。所以要么用绝对路径 + `&&` 串起来，要么直接要 `pipe`。若上一条命令把 shell 留在了续行（`>`）状态，工具现在会直接报错并自动补 Ctrl-C，不会再让后续每条命令都静默失效。注意：MCP 进程重启（新开一轮对话）会拿到新标签，shell 状态不跨重启延续。

---

## 二、适配层应当传递结构化参数，而不是字符串

常见的错误形态是让 AI 把整个参数对象**序列化成字符串再塞进一个字段**：

```
content = '{"connection":"prod-db","command":"..."}'   // ← 不要
content = {"connection":"prod-db","command":"..."}     // ← 要这样
```

字符串化会引入**第三层**转义。如果宿主协议要求字符串，请在适配层**直接接收字符串化的 JSON 并用标准 JSON 解析器解析**，不要做手写拼接或正则替换。

---

## 三、超时有三层，别混为一谈

| 层 | 典型值 | 表现 | 应对 |
|---|---|---|---|
| 客户端接收超时 | 30–60s（**由你的客户端设定**） | `Request timeout ... stage: receive` | 远端命令可能仍在运行。改用 `ssh_run` |
| SSH 握手超时 | ~10s | `连接超时（10s 无响应）` | 网络/端口/服务问题；先 `test_connection` |
| 命令超时 | `ssh_exec` 默认 60s，最大 3600；`ssh_run` 见下 | `ssh_exec` 超时返回 `task_id`，结果含 `timed_out: true`；`ssh_run` 可继续查任务 | 远端进程**未被杀死**，见下 |

`ssh_exec` 超时不是命令终止：返回 `task_id` 后，先用 `ssh_status(task_id)` 查询，必要时用 `ssh_wait(task_id, timeout)` 等待。**`ssh_wait` 超时只结束本次等待，不杀任务**。`possible_remote_still_running: true` 表示无法排除远端仍在运行，此时不要盲目重试（会叠加第二份），也不要仅因查询超时就重新执行；确需终止才用 `ssh_cancel`。

`ssh_run` 另支持 `max_runtime_secs`（最长运行时间）与 `idle_timeout_secs`（无输出多久判为空闲超时）。到达上限对应任务终态 `timed_out`，不代表已经完成清理远端进程。

适配层的接收超时应当 **大于** 它传给 `ssh_exec` 的 `timeout`，否则你会在服务端返回前先放弃。

---

## 四、失败要按 `error_kind` 分支，不要匹配中文

每个失败结果都带机器可读的分类与下一步建议。协商到协议 2025-06-18 的客户端在 `structuredContent` 里读它们，更旧的协议版本仍是顶层扁平字段：

```jsonc
{ "content": [{ "type": "text", "text": "错误: ...（error_kind=permission_denied）。远端拒绝了该操作..." }],
  "isError": true,
  "structuredContent": {
    "error_kind": "permission_denied",
    "hint": "远端拒绝了该操作（权限/策略原因，不是确认弹窗被取消）..." } }
```

| `error_kind` | 含义 | 适配层/agent 该做什么 |
|---|---|---|
| `permission_denied` | 远端权限或策略拒绝（sudo、polkit、dmesg） | 试 `sudo -n`（非交互，失败立即返回），或换有权限的连接 |
| `user_denied` | **用户点了拒绝** | 硬性停止，不要重试、不要绕路，向用户汇报后等待 |
| `timeout` | 超时 | 见上 |
| `busy` | 该连接上一条命令仍在跑 | `hint` 里有已运行秒数与最长等待；等待或改用 `ssh_run`；确认旧命令已结束时，可在 MyShell「MCP 记录」面板该条目上点「解除占用」 |
| `connection_lost` | 会话断开 | 重试一次（通常自动重连）；仍失败则 `test_connection` |
| `connect_failed` | 连不上主机 | 先 `test_connection` |
| `vault_locked` | 保险库未解锁 | 提示用户在 MyShell 窗口输入主密码，然后重试**同一**工具 |
| `bad_request` | 参数错误 | 检查参数名/取值 |
| `not_found` | 远端路径不存在，或连接名写错 | 路径用 `sftp_list` 看实际内容；连接用 `list_connections` 核对名称 |
| `version_mismatch` | MyShell GUI 与 `myshell-mcp.exe` 不是同一版本 | 让用户用同一版本安装包重装（两者一起更新）并重启 AI 客户端；在此之前 gui 通道会被拒绝，可改用 `exec_channel: "pipe"` |
| `internal` | 其他 | 查 `mcp-error-<日期>.log` |

---

## 五、并发、串行与任务状态

- 同一连接的终端**一次只能跑一条命令**；第二条 `ssh_exec` 返回 `busy`（含等待时间），**命令未发出，可安全重试**。
- **不同连接完全并行**；`ssh_status` / `ssh_wait` / `ssh_cancel` 等状态查询不受阻塞影响。
- **多台机器逐机命令用 `ssh_exec_many`**，不要循环发多个 `ssh_exec`。

### 任务状态与输出元数据

`ssh_status(task_id)` 返回任务快照；每次响应都带 `next_cursor`，后续调用把 `next_cursor` 作为 `cursor` 传入即可增量读取。省略 `cursor` 时返回当前保留的输出；重复使用同一 cursor 不会重复消费旧输出。`ssh_wait(task_id, timeout)` 阻塞等待状态变化或超时；等待超时不是任务超时，更不会杀任务。

任务 `status` 只有七态：

| status | 含义 | 处理 |
|---|---|---|
| `running` | 仍在执行 | 继续 `ssh_wait` 或带 cursor 查询 |
| `confirming` | 等待用户确认 | 提示用户查看 MyShell；不要重复发起 |
| `succeeded` | 已结束，退出码为 0 | 检查完整输出后继续 |
| `failed` | 已结束但失败：远端命令返回非零退出码，或命令没能执行 | 看 `exit_code` / `error` / `error_kind`，非幂等操作先确认 |
| `cancelled` | 已确认取消 | 不自动重试 |
| `timed_out` | 本次等待结束（硬超时或空闲回退先到），命令可能仍在跑 | 可能仍有远端进程；`gui` 通道会在命令真正结束时把它收敛成 `succeeded` / `failed`，用 `ssh_wait` 等待或 `ssh_status` 跟进 |
| `unknown` | 状态无法确认 | 不当成功；结合 `possible_remote_still_running` 判断 |

任务结果包含完整输出元数据：

- `truncated`：内联输出是否被截断；`total_bytes`、`stdout_bytes`、`stderr_bytes` 给出完整输出的总字节数与分流字节数。
- `output_file`：完整输出落地文件路径；内联被截断时读取它，不要只凭摘要判断。
- `exit_code`：退出码；未知为 `null`。
- `timed_out`：是否因运行/空闲上限结束。
- `possible_remote_still_running`：是否仍可能存在远端进程；为 `true` 时重试或重发非幂等命令前必须确认。
- `delivered`：命令是否已写入远端。`false` 表示什么都没发生，可以安全重试；`true` 且没有结果时先确认，非幂等命令不要盲目重发。
- `completed`：确认跑完才是 `true`（`succeeded`，或带真实退出码的 `failed`）；`false` 时 `exit_code: null` 是未知，不是 0。
- `hint`：非终态或超时时给出下一步（继续 `ssh_wait`、先 `ssh_status`、或 `ssh_cancel`）。

`ssh_exec` 的 `timeout` 只结束本地等待，远端进程不会被杀。超时后先看 `delivered`：停在确认或建连阶段的命令尚未发送，GUI 侧会报 `failed` 并提示可安全重试；已发送的命令报 `timed_out`，带 `task_id`，用 `ssh_status` / `ssh_wait` 跟进。

**`timed_out` 不是终点。** `gui` 通道有一条空闲回退：命令连续 12 秒没有任何输出就先返回 `timed_out`，而默认硬超时比它晚，所以长命令几乎总是先走这一条。返回之后 MyShell 继续接收该命令的输出，命令真正结束（拿到它的完成标记与退出码）时任务自动收敛成 `succeeded` 或 `failed`，并回填完整的 `stdout` 与 `exit_code`。`ssh_wait` 对这种远端仍在跑的 `timed_out` 任务会继续等，直到收敛或等待超时；收敛后的结果带 `late_settled: true`。收敛之前读到的 `stdout` 是尚未裁剪的终端原文，带 `next_cursor`，可以增量读取。

**没有输出的命令，`stdout` 就是空串。** `mkdir -p`、`cd`、`systemctl restart` 这类命令正常结束时 `stdout` 为 `""`、`streams_merged: true`，不会夹带命令回显或终端控制序列。

### 终止请求：`ssh_cancel`

`ssh_cancel(task_id)` 对 **SSH 命令任务与 ZMODEM 传输任务**统一发出终止请求。返回表示请求已被受理，**不等同于远端进程或传输已经退出**；随后用 `ssh_status` 查询终态。`possible_remote_still_running: true` 时尤其不能把取消请求当成“已安全重跑”的证明。

---

## 五之二、动手前先预检：`mcp_health`

多步骤任务（一批调用、一次传输、一张截图）开始前，先调一次 `mcp_health`。它是只读探针，**不接触任何连接**，也不暴露连接名/主机/凭据：

| 字段 | 含义 |
|---|---|
| `gui_running` | MyShell GUI 进程是否活着 |
| `ipc_responsive` | GUI 是否应答 localhost IPC 桥（活着但挂起的 GUI 为 false） |
| `vault_state` | `unlocked` / `locked` / `not_initialized` / `gui_unavailable` / `ipc_unresponsive` |
| `attachment_dir_configured` / `attachment_dir` | 截图与批量结果的落地目录；未配置时这两个工具会失败 |
| `mcp_version` / `mcp_log_dir` | MCP 版本号与日志目录（报障时给 `mcp-error-<日期>.log`） |
| `gui_version` / `versions_match` | GUI 版本与 GUI/MCP 版本是否一致；版本不一致时按结果升级或重装匹配组件 |
| `error_log_path` | 错误日志路径，报障时直接提供 |
| `detailed` / `error` | 详细诊断信息与探针错误；预检不 ready 时先看这里 |
| `ready` / `ready_scope` | 仅表示 GUI / IPC / 保险库 / 附件目录 / 版本匹配这些前置条件齐备，不代表执行通道可用 |
| `exec_gui_ready` / `sftp_ready` / `zmodem_ready` | 各执行通道在本机一侧是否可用；远端是否支持 SFTP 或 lrzsz 取决于具体服务器，用 `transfer_preflight` 逐台探测 |
| `next_action` | 下一步 |

**不要**在收到 `vault_locked` 后把它当第一反应——门禁的调用内 20 秒等待已经覆盖了短场景，先重试**同一个**工具；只有重试仍以同样方式失败时，才转 `vault_status` 轮询。

`mcp_health` 与 `vault_status` 一样豁免登录门禁：锁定时恰恰最需要它，把它也门禁起来会自相矛盾。

---

## 五之三、批量执行：`ssh_exec_many`

同一命令跑多台，一次调用：

```jsonc
{ "name": "ssh_exec_many",
  "arguments": { "targets": [
                   { "connection": "/production/node-01", "command_b64": "<base64 命令一>" },
                   { "connection": "node-02", "command_b64": "<base64 命令二>" }
                 ],
                 "max_concurrency": 4 } }
```

- `targets` 逐机给出 `connection` 与命令，不同目标可以执行不同命令；命令同样优先用 `command_b64`。
- `max_concurrency` 控制整批并发，**默认 4**，不要默认全量并发压垮目标机。
- **一次确认覆盖整批**，对话框列出全部目标及命令。
- `timeout` 是**每台**的秒数；`retry_failed_only: true` 配合返回的 `batch_id`，只重跑该批失败目标，不重跑已成功目标。
- 结果同时写 `manifest.json` 与 `summary.csv`；每台的完整输出写入 `<附件目录>/myshell-batch/<batch_id>/<连接名>.log`。**读这些文件**，不要只信内联摘要。
- `summary` = `{total, ok, failed, timed_out, skipped, duration_ms}`；`results` 每台一条 `{connection, ok, exit_code, bytes, log, stdout_log, stderr_log, truncated, interrupted}`，失败时带 `error` 与 `error_kind`，超时带 `timed_out`，重试时被跳过的主机带 `skipped`。

**部分失败是正常结果**：一台连不上不会中止其他主机。上报成功前先看 `summary.failed` 与每台的 `error_kind`。

`ok` 的语义是「命令跑完且退出码为 0」——非零退出是**执行成功但命令失败**，与「根本没连到主机」必须分开看。

未配置附件目录时这个工具**直接报错**，不静默落到临时目录：结果落在随时可能被清理的目录里，正是跳板机重启丢掉的 52 份明细的原因。

---

## 五之四、传输预检与 SFTP 上传

`transfer_preflight` 用于上传/下载前检查目标连接、本地文件与远端目录等条件，先处理缺文件、目录不存在或通道不可用等问题，再发起真正传输。

`sftp_upload` 支持两种目标参数：

- `remote_dir` + `remote_name`：目录与文件名分开传；也兼容旧的单一 `remote_path`。
- 目标文件已存在时，覆盖需要人工确认；用户拒绝就停止，不能换 ZMODEM 或其他路径绕过。

## 五之五、SFTP 不可用时怎么办

`sftp_*` 与 `ssh_write_text` 每次调用都新开 SFTP 子系统通道，并对**超时形态**的握手失败自动重试一次。判据只看超时：权限拒绝、子系统不存在这类确定性失败不重试（重试只会把同样的答案晚一倍时间送回）。

仍失败时错误信息会指名下一步：

- 传输类：改用 `zmodem_upload` / `zmodem_download`（文档里的首选通道）。
- `ssh_write_text`：**刻意不做 shell 降级**。它的全部意义就是「凭据字节绝不经过远端 shell 的行编辑器」，降级会让这个承诺变成假话。可用 `zmodem_upload`，或 `ssh_exec` + `exec_channel: "pipe"` 的 base64/printf 写法。

---

## 五之六、GUI 崩溃与 TERM

**IPC 连接被拒绝**时，错误是「MyShell GUI 已退出或崩溃」+ `error_kind: connect_failed`，不再是裸的 `os error 10061`。端口文件陈旧时工具会自动重启 GUI；持续失败才让用户手动打开。活着但不应答的 GUI 报 `ipc_unresponsive`，**绝不**启动第二个实例（会撞单实例守卫）。

**TERM**：`gui` 通道在远端 shell 没有 TERM 时会声明 `TERM=xterm-256color`（用户自设的值一律不覆盖），因此 `clear` 等依赖 terminfo 的命令行为可预期。`pipe` 通道没有 PTY，不作此承诺。

## 五之七、结构化结果与工具注解（协议 2025-06-18）

`initialize` 回显客户端请求的协议版本；协商到 `2025-06-18` 时：

- `tools/list` 的每个工具都带 `annotations`（`readOnlyHint` / `destructiveHint` / `idempotentHint` / `openWorldHint`）与 `outputSchema`。注解是给客户端的提示，不是权限边界，真正的门仍是服务端的确认框。
- 每个工具的业务字段放在 `structuredContent` 里，与它的 `outputSchema` 对应；`content` 只留一行摘要（图片照常放在 `content`）。`outputSchema` 刻意宽松：不设 `required`、允许额外字段，因为同一工具的成功、超时与失败结果字段各不相同。
- 失败结果同样走 `structuredContent`（`error_kind` / `hint` / `vault_state`），`isError: true` 不变。

更旧的协议版本（如 `2024-11-05`）继续收到扁平字段，行为不变。

> **破坏性变化（所有协议版本）**：`list_connections` 与 `sftp_list` 的返回由数组改为对象，分别是 `{ connections, count, cache_hit }` 与 `{ path, entries, total, offset, limit, has_more, include_hidden, sort }`。

`sftp_list` 支持本地分页：`limit` / `offset` / `include_hidden`（默认 `true`）/ `sort`（`name` / `name_desc` / `size` / `size_desc` / `mtime` / `mtime_desc`，目录优先的分组不变）。目录一次读全后裁剪，所以 `limit` 省的是 token 而不是远端工作。

保险库锁定时 `list_connections` 返回 `isError` + `error_kind: vault_locked` 与空列表，不带连接名、分组，也不带数量；连接缓存同时清空。

`initialize` 的 `instructions` 只保留规则；流程细节用 `resources/read` 读取 `myshell://guide/execution`、`myshell://guide/safety`、`myshell://guide/transfers`。

---

## 五之八、超时之后：终端仍然「忙」

`gui` 通道的命令超时不等于结束：结果保留 `delivered` / `completed` / `task_id`，GUI 侧每条连接的互斥锁也继续持有。此时对同一连接再发 `ssh_exec` 会得到 `error_kind: busy`（附已运行秒数与最长剩余等待），命令不会被送进仍在跑上一条的 shell。要真正结束它，调用 `ssh_cancel(task_id)`：GUI 收到 IPC 后向该终端发 Ctrl+C 并释放锁。`ssh_run` 不占这把锁。

`ssh_status` 的 `stdout` 与 `ssh_exec` 同源（前端已裁掉命令回显、sentinel 回显与提示符），结果带 `streams_merged: true`、`stderr: ""`、`next_cursor: null`；PTY 原文仍在 `output_file`。服务端在 `command_sent: true` 之后不会自动改用无头通道重跑——那会在用户看不到的地方执行第二条命令。

## 五之九、不可配置的确认底线

除用户可编辑的黑名单外，服务端还有一层不可配置的确认底线（与「命令替换 / 写重定向 / 读凭据」同层）：命令名来自变量或 `$'…'`、`builtin` 与 `.` 内建、执行 `./` `../` `/tmp/` `/dev/shm/` 下的文件、`ssh` / `install` / `sponge` / `unlink` / `patch` / `setfacl` / `visudo` / `rclone`、数据库与存储命令（`mysql` / `psql` / `redis-cli` / `zfs` / `lvremove` …）、`tar -x`、`awk -i inplace`、`find -fprint*`、`journalctl --vacuum*` 一律要求人工确认。理由：黑名单会被持久化成用户规则文件的快照，新增默认规则到不了老用户；而命令名拼接（`$'rm'`）本来就不匹配文本正则。

---

## 六、其余约定

- **返回值已剥离终端控制序列**（CSI 颜色、OSC 标题/超链接），无需自行清洗；中文与制表/换行保留。
- `ssh_exec` 结果含 `duration_ms`、`timed_out`、`truncated`、`command`（回显）、`exit_code_source`；`exit_code` 是远端进程退出码，管道命令给出的是最后一段的状态。
- `delivered: true`（出现在失败结果上）表示命令**已经写进 SSH 通道**，远端可能已经执行了它或它的一部分。非幂等命令（`rm`、`kill`、写文件）重试前必须先确认，不要盲目重发。
- `interrupted: true` 表示退出码呈 `128+信号` 形态（Ctrl-C = 130）。它不是「干净地没有输出」，别当成成功。
- `completed: false`（仅 `gui` 通道）表示 shell 的完成标记始终没回来——命令可能还在跑，此时 `exit_code` 为 `null`，是「未知」而不是 0。
- `truncated: true` 表示内联输出被截断；按 `total_bytes` / `stdout_bytes` / `stderr_bytes` 判断完整规模，从 `output_file` 读取完整输出。
- `screenshot_terminal(return_image: true)` 在保存截图文件的同时返回图片内容，适合需要直接查看画面的调用方。
- **确认门不可绕过**：`ssh_exec` / `ssh_run` 按白名单/黑名单决定是否弹确认框；文件类工具（`sftp_upload` / `sftp_remove` / `sftp_rename` / `upload_project` / `download_project` / `zmodem_upload`）**一律**弹框。不要设计「让 agent 声明已获授权从而跳过」的参数——那是设计前提，不是缺陷。
- 日志：基础轨 `mcp-<日期>.log`，错误轨 `mcp-error-<日期>.log`（同目录，保留 7 天）。报障只需后者。

---

## 六之二、场景选型与失败恢复

| 场景 | 先用 | 失败/超时后 |
|---|---|---|
| 短命令、需要旁观 | `ssh_exec`（默认 `gui`） | 超时拿 `task_id` → `ssh_status` → 需要时 `ssh_wait`，不要直接重发 |
| 长命令、安装、构建 | `ssh_run` + 合理的 `max_runtime_secs` / `idle_timeout_secs` | 查七态与完整输出；确认终止才 `ssh_cancel`，再查终态 |
| 多台逐机执行 | `ssh_exec_many` + `targets` + `max_concurrency`（默认 4） | 看 `summary.failed`；用 `batch_id` + `retry_failed_only` 只补失败目标 |
| 上传/下载 | `transfer_preflight` → 指定协议的工具 | 修正预检问题后再传；明确指定 SFTP 时不要先试 ZMODEM |
| SFTP 覆盖文件 | `sftp_upload` + `remote_dir` / `remote_name`（或兼容 `remote_path`） | 等待人工确认；用户拒绝是硬停止，不换通道绕过 |
| SFTP 不可用、用户允许换通道 | `zmodem_upload` / `zmodem_download` | 技术失败按 `error_kind` 处理；SFTP 是指定通道时不得擅自切换 |
| 写凭据/配置/脚本 | `ssh_write_text` + `content_b64` | 不降级到 heredoc/echo；SFTP 不可用时先报告并征求通道选择 |
| 截图且需直接看图 | `screenshot_terminal` + `return_image: true` | 先 `mcp_health` 检查附件目录；按 `error_log_path` 报障 |
| 用户拒绝确认 | 停止当前操作 | 硬性停止，不重试、不换工具、不绕路；汇报后等待用户明确指示 |

---

## 七、客户端接入自检清单

- [ ] 参数以**结构化对象**传递，不做二次字符串化
- [ ] 含引号/反斜杠/`$`/反引号/花括号/管道的命令走 `command_b64`
- [ ] schema 校验按 `anyOf` 接受 `command` 或 `command_b64`
- [ ] 读文件用 `ssh_read_text`，不手拼 `cat`
- [ ] **写**文件内容用 `ssh_write_text` + `content_b64`，不用 heredoc/echo
- [ ] 写凭据或上一次结果疑似被污染时，`ssh_exec` 传 `exec_channel: "pipe"`
- [ ] 客户端接收超时 > 传入的 `timeout`
- [ ] 多台逐机命令用 `ssh_exec_many` 的 `targets`，不循环 `ssh_exec`；`max_concurrency` 默认 4，`timeout` 按**每台**理解
- [ ] 多步骤任务开始前调一次 `mcp_health` 预检（附件目录、版本匹配、错误日志、GUI 是否可达）
- [ ] `ssh_exec_many` 的 `summary.failed > 0` 时逐台看 `error_kind`，用 `batch_id` + `retry_failed_only` 只补失败目标
- [ ] 超时先 `ssh_status` 查询、再决定 `ssh_wait` 或重试；`ssh_wait` 超时不杀任务
- [ ] `ssh_cancel` 只表示终止请求已受理，继续查询终态；`possible_remote_still_running` 为 true 时不盲目重发
- [ ] 输出截断时读 `output_file`，并结合 `total_bytes` / `stdout_bytes` / `stderr_bytes` 判断完整性
- [ ] 失败分支读 `error_kind`，不匹配中文文案
- [ ] 失败结果上的 `delivered: true` 触发「先确认再重试」，非幂等命令不自动重发
- [ ] `completed: false` 时把 `exit_code: null` 当未知，不当 0
- [ ] `busy` 时按 `hint` 的秒数等待，或改 `ssh_run`，不做紧密重试
- [ ] `user_denied` 视为硬性停止
- [ ] 协商 2025-06-18 时从 `structuredContent` 读结果与 `error_kind`；旧协议仍读顶层字段
- [ ] 工具列表用 `annotations` 决定是否提示用户，不拿它当权限判断
- [ ] `sftp_list` 大目录用 `limit` + `offset` 翻页，直到 `has_more` 为 false


## 文件类工具的确认在 GUI 内渲染（阶段 187）

`sftp_upload` / `sftp_remove` / `sftp_rename` / `upload_project` / `download_project` / `zmodem_upload` 这六个**不可逆**工具的人工确认，此前由 MCP 进程弹 Windows 原生 `MessageBoxW`。当用户正在 MyShell 窗口里工作时，那个框会**藏在窗口后面**并抢走焦点 —— 对覆盖、删除这类操作，漏看一次框就等于漏掉一次确认，而 AI 会一直等下去。

现在这些确认由 MyShell 界面内的确认对话框渲染（与命令确认同一个组件）。因此：

- **接入方无需适配**，确认语义完全一致（允许 / 拒绝 / 本轮会话均允许）。
- 用户可能需要先切换到 MyShell 窗口才能看到弹窗。若 MyShell 完全不可用（未安装 / 已挂起），回退到原生弹窗。
- **180 秒无响应 = 拒绝**。这是刻意的：不可逆操作里「用户没说好」必须读作「不」。若读作「是」，则「一直等下去」反而变成无条件放行。

## 登录门禁的等待契约（阶段 187 → 阶段 198 修订）

**阶段 187** 曾规定：门禁**绝不**在单个工具调用里等待主密码，锁定即返回错误，由 AI 用 `vault_status` 轮询。修订原因（阶段 198 的实测）：多数 AI 客户端收到 `vault_locked` 后并不轮询，而是直接把错误转述给用户——用户解锁后还得人工说一句「我解锁了」才能继续，等于把等待成本转嫁成一轮对话。

**当前契约（阶段 198）**——调用内短等待优先，轮询退为兜底：

1. 门禁发现保险库锁定时，先把 MyShell 窗口置顶（`focus_unlock`），然后**在本次调用内等待，最长 20 秒**（每 2 秒查一次）。用户在此窗口内解锁 → 本次调用**直接继续执行**，无需 AI 中转、无需用户报状态。
2. 等待超时才返回 `isError: true`、`error_kind: "vault_locked"`、`vault_state`（`locked` / `not_initialized` / `gui_unavailable` / `ipc_unresponsive`）与 `hint`。`error_kind` 对所有状态恒定（调用方的修法永远是「让用户解锁后重试」），`vault_state` 只用于细分展示。
3. 20 秒的上限是刻意选在客户端 ~30 秒请求预算**之下**：等待失败时错误仍能在预算内返回结构化结果，而不是死等成传输超时（这正是阶段 187 当初砍掉 30s 死等的根因，未回退）。每个 `tools/call` 跑在独立 tokio 任务上（阶段 185），停靠的调用不会阻塞 `ssh_status` 或其他连接的调用。
4. `not_initialized` **不等待**（首次设置主密码是长流程，调用内等待无意义），立即返回。
5. AI 侧对 `vault_locked` 的处理：先转述「窗口已置顶、本次已等 20 秒仍未解锁」，等用户确认后重试**同一**工具；只有重试仍以同样方式失败时，才改用 `vault_status`（**豁免门禁**，只返回三个布尔）每 ~5 秒轮询、上限约 2 分钟，查到 `unlocked` 后重试原工具。不要改用其他工具——用只读探针替代真正的操作会改变语义。

| 你看到 | 你应该 |
|---|---|
| 工具停留 ~20 秒后返回 `vault_locked`, `vault_state: "locked"` | 用户没来得及解锁。转述后等用户确认，重试同一工具；再次失败才转 `vault_status` 轮询 |
| `error_kind: vault_locked`, `vault_state: "not_initialized"` | 请用户在 MyShell 中完成主密码初始化（无调用内等待） |
| `error_kind: vault_locked`, `vault_state: "gui_unavailable"` | 请用户先打开 MyShell 桌面应用 |
| `error_kind: vault_locked`, `vault_state: "ipc_unresponsive"` | GUI 进程可能在挂起，请用户检查/重启 `myshell.exe` |
