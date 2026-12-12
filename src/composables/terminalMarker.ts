// 终端「完成判定」：从 PTY 原始输出里识别命令是否跑完。
//
// 为什么单独成模块：MCP 桥与面板控制台都靠它判命令结束，而 readline 会在
// 行中间插入光标移动转义、shell integration 会包一层 OSC，直接在原始串上
// startsWith 会脱靶。扫描规则必须两处完全一致，并且要能被单测钉住 ——
// 「命令在终端里成功了、面板里却超时」这类矛盾就来自这里。

/**
 * PTY 原始输出 → 用户实际看到的文本：去掉 OSC（`ESC ] … BEL|ST`）、
 * CSI（`ESC [ … 字母`）与裸回车。四个调用点（完成标记扫描、提示符判定、
 * 命令回显检测、面板控制台展示）必须逐字一致，任何一处少剥一种序列，
 * 都会重新造成「终端里看得到、代码里找不到」。
 */
export function visibleTerminalText(text: string): string {
  return text
    .replace(/\x1b\][\s\S]*?(?:\x07|\x1b\\)/g, "")
    .replace(/\x1b\[[0-9;?]*[a-zA-Z]/g, "")
    .replace(/\r/g, "");
}

/**
 * 在 `buf` 中从 `from` 起查找 `<marker>:<数字>`，返回 [原始下标, 退出码]。
 *
 * 只认「marker 后紧跟冒号与数字」：命令回显里是 `<marker>:$?`（`$` 不是
 * 数字），会被跳过并继续向后找。只查第一次出现会让回显永远挡住结果行 ——
 * 那正是「命令已跑完却判 timed_out」的根因。
 */
export function findMarkerResult(
  buf: string,
  from: number,
  marker: string,
): [number, number] | null {
  // 一遍扫描：剥掉转义，同时记录每个可见字符的原始下标。
  let visible = "";
  const map: number[] = [];
  let i = from;
  while (i < buf.length) {
    const ch = buf[i];
    if (ch === "\x1b") {
      if (buf[i + 1] === "[") {
        i += 2;
        while (i < buf.length && !/[a-zA-Z]/.test(buf[i])) i += 1;
        i += 1;
        continue;
      }
      if (buf[i + 1] === "]") {
        i += 2;
        while (i < buf.length && buf[i] !== "\x07" && buf[i] !== "\x1b") i += 1;
        i += buf[i] === "\x07" ? 1 : 2;
        continue;
      }
      i += 2;
      continue;
    }
    if (ch === "\r") {
      i += 1;
      continue;
    }
    visible += ch;
    map.push(i);
    i += 1;
  }
  let searchFrom = 0;
  while (searchFrom < visible.length) {
    const vIdx = visible.indexOf(marker, searchFrom);
    if (vIdx < 0) return null;
    const codeMatch = /^:(\d+)/.exec(visible.slice(vIdx + marker.length));
    if (codeMatch) {
      const lineStart = visible.lastIndexOf("\n", vIdx - 1) + 1;
      // 只有行首到 marker 之间为空白（独立结果行）时才回退到行首；
      // 否则（无尾换行的命令输出紧贴 marker）停在 marker 起点，避免吞掉输出。
      const cutIdx = visible.slice(lineStart, vIdx).trim().length === 0 ? lineStart : vIdx;
      return [map[cutIdx], parseInt(codeMatch[1], 10)];
    }
    searchFrom = vIdx + marker.length;
  }
  return null;
}

/**
 * 「上一条命令是否已收尾」的形态判定：PS1 画到输出末尾。
 *
 * sentinel 结果行迟到或缺失时（慢插件、shell integration 重绘、折行），提示符
 * 回归是唯一可信的「命令已经结束」信号。它只说明跑完了，不说明退出码。
 */
export function promptReturned(text: string): boolean {
  const tail = visibleTerminalText(text).slice(-400);
  // 形态一：完整的 `user@host:~$ ` / `[root@srv ~]# `。
  // 形态二：提示符只画到一半（PTY 分片切断在 `user@host` 中间）。要求 @ 前
  // 紧跟行首且不含空白，避免把正文里的邮箱地址（前面有空格）当成提示符。
  return (
    /(?:\n|^)[^\n]{0,160}[#$%]\s?$/.test(tail) ||
    /(?:\n|^)[^\s\n]{1,64}@[\w.-]*$/.test(tail)
  );
}
