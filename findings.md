# 发现与决策

## 需求
- 参考 FinalShell 的 SSH 客户端功能
- 基于 Rust 实现
- 支持 SSH 终端连接
- 支持 SFTP 文件传输
- 支持连接管理（保存/编辑/删除主机配置）
- 支持多终端同时编辑（多标签）
- GUI 图形界面

## 研究发现
- FinalShell 特性：SSH终端、SFTP文件管理、多标签、连接管理器、服务器监控
- russh：纯 Rust SSH2 实现，异步（tokio），支持会话/通道/SFTP子系统
- Tauri v2：Rust 原生桌面框架，支持前端渲染，IPC 通信
- 本地终端（阶段10）：复用 SSH 的 `ssh_output`/`ssh_closed` 事件通道，前端按 `connType` 分发命令即可零成本接入；portable-pty reader 是阻塞 `Read`，需 `spawn_blocking` 独立线程 + writer 任务（不同于 SSH `select!` 单循环）

## 技术决策
| 决策 | 理由 |
|------|------|
| Tauri v2 | 轻量、原生性能、Rust 后端直接调用 SSH 库 |
| russh | 纯 Rust、异步、活跃维护、支持 SFTP 子系统 |
| tokio | russh 依赖，生态成熟 |
| xterm.js | Web 终端标准，Unicode 支持好 |
| SQLite (rusqlite) | 本地连接配置存储，轻量无依赖 |
| React + TypeScript | Tauri 官方支持，类型安全 |
| portable-pty | 本地终端 PTY（Win ConPTY / Unix openpty），真 PTY 让本地 shell 支持 TUI/颜色/resize |

## MCP 可靠性阶段发现（阶段 268）
- GUI 与 MCP 是两个进程，任务快照不能只保存在单一进程内存；落盘记录必须原子发布并跨进程加锁。
- 终态和取消标记必须单调合并，否则 GUI 的迟到 running 更新会覆盖 MCP 的终态或取消请求。
- `tokio::time::Instant` 与 `std::time::Instant` 不能混用；空闲超时需要在 `select!` 中等待并在输出时重置。
- 外部归档路径必须逐条预校验，不能直接交给系统 `tar`；解压需在同文件系统临时目录完成后原子切换。
- HTTP 化会改变客户端隔离边界；后续需以 `client_session_id` 替代 `client_pid`，不能直接复用现有 shell 键。

## 遇到的问题
| 问题 | 解决方案 |
|------|---------|
| Windows 上 Rust 未安装 | 需要安装 rustup-init |

## 资源
- russh: https://github.com/Eugeny/russh
- Tauri v2: https://tauri.app/
- xterm.js: https://xtermjs.org/

---
*每执行2次查看/浏览器/搜索操作后更新此文件*
*防止视觉信息丢失*
