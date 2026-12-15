export type QuickCmdStep =
  | { type: "cmd"; text: string; execute: boolean }
  | { type: "delay"; ms: number };

/**
 * 将快捷命令原文解析为按顺序发送的步骤。
 *
 * 换行符即回车：命令行后面有换行符才在执行时追加回车（执行）；文本末尾
 * 没有换行符的最后一行只原样输入，不回车。空行与 `#` 注释行跳过且不产生
 * 回车；`##delay:<N>` / `##pause:<N>` 指令行不发送，仅注入相邻命令行之间
 * 的等待下限（`<N>` 可带 `s` 后缀表示秒）。
 */
export function parseQuickCommand(command: string): QuickCmdStep[] {
  const steps: QuickCmdStep[] = [];
  const lines = command.split(/\r?\n/);
  for (let i = 0; i < lines.length; i++) {
    const raw = lines[i];
    const hasNewline = i < lines.length - 1;
    const trimmed = raw.trim();
    if (trimmed.length === 0) continue;
    const m = trimmed.match(/^##(?:delay|pause):\s*(\d+(?:\.\d+)?)\s*(ms|s)?\s*$/i);
    if (m) {
      const value = parseFloat(m[1]);
      const unit = (m[2] ?? "ms").toLowerCase();
      const ms = unit === "s" ? Math.round(value * 1000) : Math.round(value);
      steps.push({ type: "delay", ms: Math.max(0, ms) });
      continue;
    }
    if (trimmed.startsWith("#")) continue; // comment
    steps.push({ type: "cmd", text: raw, execute: hasNewline });
  }
  return steps;
}
