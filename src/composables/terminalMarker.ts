// 终端「完成判定」：从 PTY 原始输出里识别命令是否跑完。
//
// 为什么单独成模块：MCP 桥与面板控制台都靠它判命令结束，而 readline 会在
// 行中间插入光标移动转义、shell integration 会包一层 OSC，直接在原始串上
// startsWith 会脱靶。扫描规则必须两处完全一致，并且要能被单测钉住 ——
// 「命令在终端里成功了、面板里却超时」这类矛盾就来自这里。
import { stripFromAnsiPosition } from "../utils/ansi";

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
 * 分片到达时用的完成标记扫描器：每收到一个分片调一次 `scan`，只在上一个分片
 * 末尾的一小段回溯加上新到的内容里找结果行，返回的下标相对整条缓冲。
 *
 * 两条规则都是量出来的。以前每个分片都对缓冲尾部 64KB 逐字符重扫一遍；而且
 * 只要索引一条不断追加的长字符串，每个分片都会触发一次整串拷贝。远端每输出
 * 一行就触发一次回调时，两万行输出光重扫就要 26 秒，六万行光拷贝就要 10 秒；
 * pipe 通道不经过这里，所以同一条命令只要 2 秒。结果行只可能出现在新到的内容
 * 里，增量扫描不会漏掉它；回溯一小段是为了拼上被分片切断的标记。正常收尾与
 * 超时后的晚到收敛必须用同一套规则。
 */
export function createMarkerScanner(marker: string, lookback = 512) {
  let total = 0;
  let window = "";
  return {
    scan(delta: string): [number, number] | null {
      window = window.slice(-lookback) + delta;
      const windowStart = total - (window.length - delta.length);
      total += delta.length;
      const hit = findMarkerResult(window, 0, marker);
      return hit && [windowStart + hit[0], hit[1]];
    },
    // 缓冲被截短后旧下标失效：从截短后的长度重新计。
    reset(base: number) {
      total = base;
      window = "";
    },
  };
}

/**
 * PTY 原始缓冲 → 命令自身的输出（保留 ANSI 颜色，AI 看到的与终端一致）。
 *
 * 顺序不能换：
 * 1. 截到 sentinel 结果行 `<marker>:<数字>` 之前；
 * 2. 换行归一化，去掉尾部空行与「只有提示符」的尾行；
 * 3. 剥命令回显（PTY 把注入的命令原样回显在开头）；
 * 4. 剥 sentinel helper 行回显：先丢掉紧跟命令回显的那一次，再截到剩下文本
 *    里第一次出现的回显行首。
 *
 * 第 4 步是阶段 303 的真实缺陷：helper 行 `echo <marker>:$?` 在 PTY 里回显的
 * 位置有两种。命令还没跑完时，内核 tty 就把注入的第二行回显了出来（紧跟
 * 命令回显、在输出之前）；瞬间完成的命令则是 shell 执行完才轮到它（在输出
 * 之后）。旧实现一律切到第一次出现，慢命令的整段输出被切掉 —— 任务
 * gui-36472-1797068386-15 应得 1915 字节，实得 415。只认「输出之前」也不行：
 * ssh_cancel 之后紧接着的那条命令就是瞬间命令，回显会留在输出后面。
 * 与 findMarkerResult 同一个道理：只看一处出现，回显总会挡住输出。
 */
export function cleanCommandOutput(buf: string, command: string, marker: string): string {
  let out = buf;
  const found = findMarkerResult(out, 0, marker);
  if (found) out = out.slice(0, found[0]);

  out = out.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  out = out.replace(/\n+$/, "");
  const lastNl = out.lastIndexOf("\n");
  const lastLine = out.slice(lastNl + 1);
  if (lastLine && /[#$]\s*$/.test(lastLine)) out = out.slice(0, lastNl);

  // 命令回显：定位命令文本本身，取其后整行之后的内容
  let start = out.indexOf(command);
  if (start >= 0) {
    start += command.length;
    const lineEnd = out.indexOf("\n", start);
    out = lineEnd >= 0 ? out.slice(lineEnd + 1) : "";
  } else {
    const lines = out.split("\n");
    if (lines.length > 0 && command.startsWith(lines[0].trim())) lines.shift();
    out = lines.join("\n");
  }

  // 开头只有转义序列的空行，以及紧跟命令回显的那次提前回显（tty 行缓冲
  // 回显，在命令输出之前），一并丢掉。
  for (;;) {
    const nl = out.indexOf("\n");
    const head = visibleTerminalText(nl < 0 ? out : out.slice(0, nl)).trim();
    if (head !== "" && head !== `echo ${marker}:$?`) break;
    if (nl < 0) {
      out = "";
      break;
    }
    out = out.slice(nl + 1);
  }

  // 剩下文本里再出现 helper 回显，只可能在命令输出之后：截到它的行首。
  // 用 visibleTerminalText 而不是自写正则 —— CSI 带 `?`（`\x1b[?2004l`）时
  // 自写正则会把它算成可见字符，下标与 stripFromAnsiPosition 的换算对不上。
  const helperLine = `echo ${marker}:$?`;
  const visible = visibleTerminalText(out);
  const helperAt = visible.indexOf(helperLine);
  if (helperAt >= 0) {
    const lineStart = visible.lastIndexOf("\n", helperAt - 1) + 1;
    out = stripFromAnsiPosition(out, lineStart);
  }

  return out.replace(/^\n+/, "").replace(/\n+$/, "");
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
