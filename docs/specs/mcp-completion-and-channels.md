# MCP 完成语义与活动通道路由

## 结果语义

- 超时只是结束本地等待，不是终止：返回 `timed_out` + `delivered` + `task_id`；`delivered: true` 时不得盲重试非幂等命令。
- `exit_code: null` 或 `completed: false` 不能报成功；非零退出统一 `status: "failed"`。
- `ssh_status` / `ssh_wait` / `ssh_cancel` / `zmodem_status` / `vault_status` / `mcp_health` 免门禁，其余工具在 GUI 模式下需解锁保险库（调用内最长等待 20 秒）。

## 活动记录通道（面板标签）

单一分类函数 `activity_channel(tool, args, result)`（`src-tauri/src/bin/myshell-mcp.rs`）同时服务运行中与完成两条上报：

| 通道值 | 标签 | 判定 |
| --- | --- | --- |
| `background` | 后台执行 | `sftp_upload` / `sftp_download` / `upload_project` / `download_project` / `zmodem_upload` / `zmodem_download` |
| `pipe` | 后台执行 | `ssh_exec` 显式 `exec_channel: "pipe"` |
| `gui` | 终端可见 | `ssh_exec` 默认 / `ssh_run`（gui 通道）/ `open_in_gui` |
| `headless_fallback` | 降级后台 | gui 路径失败后的兜底 |
| `foreground` | 前台展示 | 其余所有非终端工具（`sftp_list`、`ssh_read_text`、`test_connection` 等） |

- `channelLabel()`（`src/composables/mcpActivity.ts`）负责文案映射；旧值 `headless` 保留兼容映射为「前台展示」。
- 只有后台通道在面板置灰（`isBackgroundChannel`）。
- 回归锁：`mcpActivity.test.ts`、`McpActivityPanel.test.ts`、Rust `activity_channel_only_marks_transfers_and_explicit_pipe_as_background`。
