# 终端命令完成判定（MCP gui 通道）

- 识别标记：`findMarkerResult` / `promptReturned`（`src/composables/terminalMarker.ts`）是唯一判定位置，按“扫描全部标记出现，只接受 `<marker>:<digits>`”的规则工作；命令回显中的 `<marker>:$?` 先于结果行出现，不能被当成结果。
- 空闲兜底：12 秒无新输出时，提示符回归（`promptReturned`）→ `completed: true, exit_code: null`（跑完但退出码未知，绝不能报 0）；否则 `timed_out`。
- pipe 通道：`Eof`/`Close` 之后继续等待 `ExitStatus` 最多 300ms（`EXIT_STATUS_GRACE`），避免 stdout 已到达却误报 `connection_lost`。
- 版本闸：GUI 与 `myshell-mcp` 版本不一致时返回 `error_kind: version_mismatch`，不做静默无头降级。
- 回归锁：`terminalMarker.test.ts` 与 `src/composables/__fixtures__/*.pty`（真实 PTY 去标识字节流）。
