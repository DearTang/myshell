# 保险库格式与迁移

- 数据根目录统一由 `myshell_core::paths::config_dir()` 解析：可执行文件同级存在 `myshell-data/` 目录时自动启用便携模式，否则退回系统配置目录。
- `vault.bundle` 是权威存储（salt / verifier / 加密 DEK / KDF 参数），单次 tmp+rename 原子提交；旧格式 `vault.salt` / `vault.verifier` / `dek.enc` / `vault.kdf` 仍可读取并在解锁时透明迁移。
- KDF：PBKDF2-HMAC-SHA256，当前默认 600k 次，读取磁盘参数时钳制在 100k–10M 区间；缺失 `vault.kdf` 的旧库按 200k 迭代验证。
- 解锁入口统一为 `vault::unlock_with_passphrase(app, passphrase)`（GUI / CLI / MCP `--direct` 共用）；失败按 `LockoutState` 计数（3 次锁 5 分钟，每日 30 次上限）。
- 密钥材料使用 `zeroize::Zeroizing` 包装；锁定保险库即写 `None` 擦除 DEK。
- 连接扩展字段（`proxy_command`、`forward_agent`、加密的 OTP 种子）存放在 `connection_options` 表，OTP 种子使用 DEK 的 AES-256-GCM 加密，随连接外键级联删除；前端只拿到 `has_otp`。
- 备份导出必须保留 `ConnectionConfig` 上 `skip_serializing` 的凭据字段，新增连接字段需同步检查 `backup.rs` 的导出/导入。
