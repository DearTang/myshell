# 质量门禁与回归入口

## 每批改动的必备检查

1. `npm run test:ts`（`vue-tsc --noEmit`）。
2. 相关前端单测：`npx vitest run <改动模块的 *.test.ts>`。
3. `cd src-tauri && cargo check --all-targets`。
4. 相关 Rust 单测：`cargo test --lib <模块>` 或 `cargo test --bin myshell-mcp <过滤词>`。

## 几何 / 交互探针页

`popover-probe.html`、`preset-probe.html`、`drawer-probe.html`、`sidebar-probe.html`、`debug-shell.html` 在 `npm run dev` 后直接用浏览器打开；页面左上角输出实测 `getBoundingClientRect()` 与排版判定。用于排查「样式进了产物却没匹配到元素」这类仅从源码看不出的排版问题。当前无头浏览器环境受限（本机无 Chrome stable），优先用 Edge 或已有浏览器会话手动打开核对。

## 终端吞吐基准

`npm run bench:terminal` 运行终端热点基准。修改终端输出管线（IPC 编码、sentinel 过滤、marker 扫描）后必须跑一次，结果不得低于基线（base64 终端输出优化后基准为 14.8 MiB/s）。

## 打包清单生成

`node scripts/gen-package-manifests.mjs --version <x.y.z> --win-sha256 <sha256>` 生成 Scoop / Homebrew 清单一式两份到 `dist-manifests/`；未提供哈希时 scoop 清单写入占位符并告警。Linux/macOS 安装包由 CI 构建，本机 Windows 环境只验证配置语法。
