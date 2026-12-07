# 发布暂存 / Release Notes Staging

打包（release）前的工作积攒区。每完成一项具体改动（功能 / 修复 / 优化 / 安全），
追加一行到下方「待发布条目」；`打包` 时**以本文件为主**生成 CHANGELOG 新版本节、
判定版本号，发布后**清空待发布条目**并把 `baseline` 更新为刚发布的版本号。

- `baseline: v2.23.1` —— 上一个已发布版本（`打包` 时作为 `git diff` 完整性校验的起点）

> 写入时机（高优先级，绑 doc-after-feature）：每完成一项改动，写 `progress.md` 阶段
> 日志的**同时**，在本文件「待发布条目」追加一行。一行格式：
> `- <类型emoji> <一句话描述>`（✨新增 / 🛠️优化 / 🐛修复 / 🔒安全）。纯讨论 / 问答不记。

---

## 待发布条目

- ✨新增 全局快捷键与命令面板（Ctrl+Shift+P），设置里可录制与改键
- ✨新增 会话标签持久化：重启后恢复上次打开的标签（不自动连接）
- ✨新增 SFTP 面板可一键跳转到同一连接终端的当前目录
- ✨新增 终端回滚缓冲可配置（默认 10000 行，原为 1000）
- 🛠️优化 断线自动重连：2s / 5s / 10s 三次退避重试，手动关闭不重连
- 🛠️优化 标签条改为固定宽度横向滚动，标签名不再被压到三个字
- 🛠️优化 多行粘贴前弹出确认，防止网页复制的危险命令直接执行
- 🛠️优化 首屏体积：markdown-it 改为按需加载，删除未使用的 html2canvas
- 🛠️优化 SSH / 本地终端输出改 base64 IPC 编码，同口径吞吐约提升 4 倍
- 🛠️优化 TerminalPanel 继续拆分（1108 → 592 行），搜索条独立为组件
- ✨新增 GitHub Actions：前端类型/测试/构建与 Rust 检查/测试/吞吐基准
- 🐛修复 Vue 组件内异常此前不会落盘，现已接入前端日志
- 🛠️优化 新增 10 万行 xterm 终端写入基准并纳入 CI，与 Rust 输出基准共同监控性能
- 🛠️优化 首屏重组件按需加载，主 JS 由 1,520.6 KB 降至 535.6 KB；安全确认保持同步
- 🐛修复 MCP `ssh_exec` GUI 通道超时后无从判断命令是否发出：任务结果新增 `delivered` / `completed` / `hint`，未发送的命令报 `failed` 并提示可安全重试
- 🔒安全 MCP 保险库锁定时 `list_connections` 清空连接缓存并返回空列表，不再带出连接名与分组
- ✨新增 26 个 MCP 工具补齐 annotations 与 outputSchema，协议 2025-06-18 下统一返回 `structuredContent`
- 🛠️优化 MCP `sftp_list` 支持 `limit` / `offset` / `include_hidden` / `sort`；`mcp_health` 新增 `exec_gui_ready` / `sftp_ready` / `zmodem_ready`
- 🛠️优化 MCP `initialize` 的 instructions 压缩到约原来的三分之一，详细流程改由 `myshell://guide/*` 资源按需读取
- 🔒安全 MCP 新增不可配置的确认底线：命令名来自变量或 `$'…'`、`builtin` / `.` 内建、执行 `./` 与 `/tmp/` 下的文件、`install` / `sponge` / `unlink` / `patch` / `setfacl` / `visudo` / `rclone`、数据库与存储命令、`tar -x` 与 `awk -i inplace` 等一律要求人工确认
- 🐛修复 MCP GUI 通道超时后立刻释放终端锁、第二条命令可能被送进仍在运行的 shell：超时后保持 busy 直到 `ssh_cancel` 发 Ctrl+C
- 🐛修复 `ssh_status` 返回 PTY 原文（含命令回显与提示符），现与 `ssh_exec` 同源裁剪版并标 `streams_merged`
- 🛠️优化 MCP 协议解析：坏帧回 `Parse error` 不再断开整个会话，`Content-Length` 上限 64 MiB，`resources/templates/list` 与 `prompts/list` 明确回空
- 🛠️优化 MCP 执行类工具接受 sftp 类型连接；`ssh_run`（GUI）硬超时改按 `max_runtime_secs`（上限 7 天）；`transfer_preflight` 实测远端可写性
- 🔒安全 MCP 锁定期间 `ssh_status` / `zmodem_status` 只回调度状态；`zmodem_download` 目标目录不在附件/临时目录时需确认；日志中的命令先脱敏

baseline: v2.23.1
