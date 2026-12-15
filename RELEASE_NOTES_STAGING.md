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

- 🐛 修复 AI 助手消息带脱敏提示时正文被 `v-else` 分支吞掉不显示的问题
- 🐛 修复外部导入 / Xresources 配色 / PPK 私钥 / OpenSSH 证书读取被 PEM 专用门槛拦截，以及 Xshell UTF-16LE `.xsh` 读取失败
- 🐛 修复 Xresources 通配符写法（`URxvt*colorN` / `*background`）无法解析的问题
- 🔒 修复 MCP 直连只读白名单可被 `;` / `&&` / `&` 复合命令绕过；命令分段补齐 `&` / `&&`，直连强制逐段白名单
- 🔒 ProxyCommand 展开 `%h` / `%r` 前校验主机名/用户名，拒绝 shell 元字符；ProxyJump 跳板机补齐 OTP 密钥与用户证书加载
- 🛠️ 快捷命令改为「行尾换行符才自动回车执行」，最后一行无换行符时只原样输入不执行；注释/空行/delay/智能等待规则同步优化
- 🐛 修复 ZMODEM 上传被远端跳过的提示：`rz -y`（含拖拽上传）明确指向目录写入权限，未加 `-y` 时并列提示同名已存在与无写入权限

- ✨ 新增 MCP 直连只读模式（`--direct`）：显式开关 + 主机白名单 + 只读工具集 + 空闲 15 分钟自动锁定，不依赖 GUI
- 🔒 新增 AI 出站上下文脱敏：默认过滤私钥块、敏感键赋值、URL 凭据、Bearer 与常见令牌前缀，AI 面板提示已脱敏数量
- 🛠️ MCP 活动记录通道分类修正：仅上传/下载类传输与显式 pipe 标「后台执行」，其余标「终端可见 / 前台展示」
- ✨ 外部导入新增 FinalShell（JSON）与 Xshell（.xsh）解析，其余格式列明需样本
- ✨ 认证补齐 OTP/HOTP 自动填充（种子经 DEK 加密存入 connection_options）、keyboard-interactive 多问题表单化
- ✨ 转发新增本地 HTTP CONNECT 规则；连接新增 ProxyCommand（本机执行，%h/%p/%r 替换）与 agent 转发配置项
- ✨ SFTP 新增 OSC 7 自动跟随终端目录（设置 → 文件传输，默认关闭）
- ✨ 便携模式：可执行文件旁存在 `myshell-data` 目录时自动改用该目录存数据（统一 paths 解析）
- 🛠️ 设置新增「登录后自动检查更新」开关（默认保持开启）；Linux 打包补 rpm 目标、macOS 补 dmg 目标
- 📄 新增 docs/specs 四份决策文档（终端完成判定 / MCP 完成与通道 / 保险库格式 / MCP 直连安全边界）
- ✨ 终端底栏新增「导出缓冲」与「录制输出」：导出当前滚动缓冲为文本，或开始/停止录制后续输出并由用户选择保存路径
- ✨ 外观 → 终端配色新增「导入 Xresources 配色」，支持 #hex 与 rgb:r/g/b 写法
- 📄 新增 `scripts/gen-package-manifests.mjs`（Scoop / Homebrew 清单生成）与 `docs/specs/quality-gates.md`
- ✨ 新增 `scripts/check-probes.mjs`：探测页 HTTP 检查 + Playwright 截图回归（无 Playwright 时跳过截图）
- ✨ 连接「转发本机 SSH agent」生效：会话通道发起 agent-forward 请求并桥接服务端 agent 通道
- ✨ 设置 → 外观新增「标签方向（顶部横条 / 左侧竖栏）」（默认顶部），左侧竖栏可选自动收起
- ✨ 支持导入 PuTTY `.ppk` 私钥（v2/v3 未加密，v3 `aes256-cbc` + Argon2id 加密；ed25519 / RSA）
- ✨ 导入私钥时自动匹配同目录 `<key>-cert.pub` 并用 OpenSSH 用户证书认证（证书加密存 `connection_options`）
- ✨ 终端配色新增 287 套 Base16 方案（来自 tinted-theming/schemes，MIT，见 NOTICE）
- ✨ 组件库 myui 升级到 v1.56.0：弹层动态 z-index 栈、危险确认框不再默认聚焦确认按钮
- ✨ 大型弹窗支持拖动与全屏：连接配置、远端编辑器、快捷命令管理、外部导入预览、已知主机密钥预览、关于弹窗

baseline: v2.27.4
