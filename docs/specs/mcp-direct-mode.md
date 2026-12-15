# MCP 直连模式（`--direct`）安全边界

显式开启、显式授权、只读优先。默认无参数启动行为完全不变（GUI IPC 模式、26 个工具）。

## 启动参数

- `--direct`：启用直连模式（必须显式传入）。
- `--passphrase <主密码>` 或环境变量 `MYSHELL_PASSPHRASE`：解除保险库；缺失则启动失败退出。
- `--host <连接名|连接 ID|分组路径>`（可重复）或 `MYSHELL_MCP_HOSTS`（逗号分隔，CLI 参数优先）：主机白名单，至少一项；缺失则启动失败退出。

## 工具集（只读）

`vault_status`、`mcp_health`、`list_connections`（仅返回白名单内主机）、`ssh_exec`（强制 `exec_channel: "pipe"`，且命令必须命中只读白名单、不得触发任何确认门；规则文件损坏时 fail-closed）、`ssh_read_text`（敏感文件直接拒绝）、`sftp_list`、`test_connection`、`transfer_preflight`、`ssh_status`。

不注册：`ssh_run`、`ssh_write_text`、`sftp_upload`、`sftp_download`、`sftp_mkdir`、`sftp_remove`、`sftp_rename`、`upload_project`、`download_project`、`zmodem_*`、`screenshot_terminal`、`open_in_gui`、`ssh_exec_many`、`ssh_cancel`、`ssh_wait`。`tools/list` 在直连模式下只返回白名单集合；`tool_definitions()` 默认路径仍为 26 个。

## 生命周期与审计

- 空闲 15 分钟自动清零 DEK；下次调用若进程仍持有启动口令则自动重新解锁，否则返回 `vault_locked`。
- 进程退出时口令与 DEK 随 `Zeroizing` 擦除。
- 连接/认证操作写入现有加密审计库（source = Mcp）；活动面板上报沿用默认路径（无 GUI 时无接收端）。
- 回归锁：`direct_mode_exposes_only_readonly_subset_and_default_is_unchanged`。
