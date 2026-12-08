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

- 🔒 安全 升级前后端依赖，修复前端 11 项 high 漏洞与 Rust 24 项漏洞，包含 russh 0.65.4、SQLite 3.54.1、rustls 与 RSA 常量时间缓解。
- 🛠️优化 将 source-map-js 安全覆盖迁至 pnpm-workspace.yaml，兼容 pnpm 10/12；Rust 安全审计仅对无修复版本的维护状态和 Tauri 固定 GLib 传递依赖登记逐项例外。

baseline: v2.26.0
