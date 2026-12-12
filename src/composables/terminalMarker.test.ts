// 终端完成判定：这是「命令在终端里跑完了，面板/MCP 却判超时」的回归钉。
// 旧实现只查标记的第一次出现（必然是命令回显 `echo <marker>:$?`），结果行
// 到了也发现不了，随后把已成功的命令判成 timed_out 并锁住连接。
import { describe, expect, it } from "vitest";

import {
  cleanCommandOutput,
  createMarkerScanner,
  findMarkerResult,
  promptReturned,
  visibleTerminalText,
} from "./terminalMarker";
import afterCancel from "./__fixtures__/after-cancel.pty?raw";
import doubleEcho from "./__fixtures__/double-echo.pty?raw";
import singleEcho from "./__fixtures__/single-echo.pty?raw";
import timedOut from "./__fixtures__/timed-out.pty?raw";

const MARKER = "__MCP_DONE_abc123__";

describe("findMarkerResult", () => {
  it("回显在前、结果行在后：必须命中结果行（旧实现在这里返回 null）", () => {
    const buf = `argus@host:~$ echo hi && echo ${MARKER}:$?\r\nhi\r\n${MARKER}:0\r\nargus@host:~$ `;
    const found = findMarkerResult(buf, 0, MARKER);
    expect(found).not.toBeNull();
    const [index, code] = found!;
    expect(code).toBe(0);
    // 截断点落在结果行之前，命令输出得以保留。
    expect(buf.slice(0, index)).toContain("hi");
    expect(buf.slice(0, index)).not.toContain(`${MARKER}:0`);
  });

  it("只有回显、结果行未到：返回 null（不能把回显当成完成）", () => {
    const buf = `argus@host:~$ sleep 30; echo ${MARKER}:$?\r\n`;
    expect(findMarkerResult(buf, 0, MARKER)).toBeNull();
  });

  it("非零退出码原样返回", () => {
    const buf = `$ false; echo ${MARKER}:$?\r\n${MARKER}:3\r\n`;
    expect(findMarkerResult(buf, 0, MARKER)?.[1]).toBe(3);
  });

  it("readline 折行把光标转义插进标记中间：仍能命中", () => {
    const buf = `$ echo ${MARKER}:$?\r\n${MARKER.slice(0, 6)}\x1b[8D\x1b[K${MARKER.slice(6)}:0\r\n`;
    expect(findMarkerResult(buf, 0, MARKER)?.[1]).toBe(0);
  });

  it("shell integration 的 OSC 包裹输出：仍能命中", () => {
    const buf = `$ echo hi\r\n\x1b]133;C;\x07hi\r\n\x1b]3008;end=x;exit=success\x1b\\${MARKER}:0\r\n`;
    expect(findMarkerResult(buf, 0, MARKER)?.[1]).toBe(0);
  });

  it("无尾换行输出紧接标记时，切点不吞掉真实输出", () => {
    const buf = `$ printf %s PAYLOAD\r\nPAYLOAD${MARKER}:0\r\n`;
    const found = findMarkerResult(buf, 0, MARKER);
    expect(found).not.toBeNull();
    const [index, code] = found!;
    expect(code).toBe(0);
    expect(buf.slice(0, index)).toMatch(/PAYLOAD$/);
    expect(buf.slice(0, index)).not.toContain(MARKER);
  });

  it("从 from 起扫描，不回看窗口之前的内容", () => {
    const early = `${MARKER}:0\r\n`;
    const buf = `${early}$ echo done; echo ${MARKER}:$?\r\n`;
    // 窗口从 early 之后开始：窗口里只有回显，不得命中上一条命令的结果行。
    expect(findMarkerResult(buf, early.length, MARKER)).toBeNull();
  });
});

// 监听器每收到一个分片调一次扫描器。旧实现每片都对尾部 64KB 逐字符重扫，远端
// 每行触发一次回调时两万行输出要 26 秒；增量扫描必须给出逐字相同的结果。
describe("createMarkerScanner", () => {
  const helper = `echo ${MARKER}:$?`;
  // 慢命令的真实形状：提前回显在输出之前，第二次回显在提示符之后，最后是结果行。
  const head = `$ seq 1 N\r\n\x1b]133;C;\x07${helper}\r\n`;
  const rows = (lines: number) => Array.from({ length: lines }, (_, i) => `${i + 1}\r\n`);
  const promptEcho = `\x1b]133;D;0\x07\x1b[01;32muser@host\x1b[00m$ ${helper}\r\n`;

  it("远端每行一个分片时，与逐片重扫尾部 64KB 在同一片命中，结果相同", () => {
    const chunks = [head, ...rows(1500), promptEcho, `${MARKER}:0\r\nuser@host$ `];
    let buf = "";
    const rescan = chunks.map((c) => {
      buf += c;
      return findMarkerResult(buf, Math.max(0, buf.length - 64 * 1024), MARKER);
    });
    const scanner = createMarkerScanner(MARKER);
    const incremental = chunks.map((c) => scanner.scan(c));
    expect(incremental).toEqual(rescan);
    // 命中之前每一片都是 null，最后一片命中在结果行行首。
    expect(incremental.slice(0, -1).every((h) => h === null)).toBe(true);
    expect(incremental[incremental.length - 1]).toEqual([
      chunks.slice(0, -1).join("").length,
      0,
    ]);
  });

  it("结果行被分片切断在任意位置，都在后一片命中", () => {
    const before = [head, ...rows(20), promptEcho];
    const line = `${MARKER}:137\r\nuser@host$ `;
    const expected: [number, number] = [before.join("").length, 137];
    for (let k = 0; k <= line.length; k++) {
      const scanner = createMarkerScanner(MARKER);
      const hits = [...before, line.slice(0, k), line.slice(k)].map((c) => scanner.scan(c));
      expect(hits[hits.length - 1]).toEqual(expected);
    }
  });

  it("缓冲被截短后旧下标失效，从截短后的长度重新计并命中", () => {
    const scanner = createMarkerScanner(MARKER);
    for (let i = 0; i < 4000; i++) {
      expect(scanner.scan(`${i}\r\n`)).toBeNull();
    }
    scanner.reset(1000);
    expect(scanner.scan(`${MARKER}:0\r\n`)).toEqual([1000, 0]);
  });
});

describe("promptReturned", () => {
  it("PS1 画到末尾算回归", () => {
    expect(promptReturned("out\r\n\x1b[01;32margus@host\x1b[00m:~$ ")).toBe(true);
    expect(promptReturned("out\r\n[root@srv ~]# ")).toBe(true);
  });

  it("提示符只画了一半（PTY 分片）也算回归", () => {
    expect(promptReturned("out\r\n\x1b[01;32margus@a")).toBe(true);
  });

  it("普通命令输出不算回归", () => {
    expect(promptReturned("total 12\r\ndrwxr-xr-x 2 argus argus #1\r\n")).toBe(false);
    expect(promptReturned("value = a#b\r\nnext line")).toBe(false);
    // 正文里的邮箱地址：@ 前是空格不是行首，不得当成半截提示符。
    expect(promptReturned("contact: admin@example.com")).toBe(false);
  });
});

describe("visibleTerminalText", () => {
  it("剥掉 OSC、CSI 与回车", () => {
    expect(visibleTerminalText("\x1b]0;title\x07a\x1b[32mb\x1b[0m\r\nc")).toBe("ab\nc");
    expect(visibleTerminalText("\x1b]3008;start=x\x1b\\ok")).toBe("ok");
  });
});

// 真实 PTY 落盘数据（已去标识）：命令回显、shell integration 的 OSC 包裹、
// helper 行两次回显、折行，全部保持原样。合成字符串很容易漏掉「tty 行缓冲
// 回显早于命令输出」这个形状，而它正是阶段 303 的根因；而「回显落在输出
// 之后」的瞬间命令形状，是阶段 303 复测时靠真实数据才抓到的。
describe("cleanCommandOutput", () => {
  it("helper 行回显出现两次（输出之前、输出之后各一次）时保住整段命令输出", () => {
    const raw = doubleEcho;
    const command = raw.split(/\r?\n/)[0];
    const marker = "__MCP_DONE_euv2ee4gdzj__";
    // 夹具本身必须保留两次回显，否则这条用例测不到东西。
    expect(raw.match(/echo __MCP_DONE_/g)).toHaveLength(2);

    const out = cleanCommandOutput(raw, command, marker);
    const visible = visibleTerminalText(out);

    expect(visible).toContain("干跑结束：以上是将要发生的变更，没有写入任何文件。");
    expect(visible).not.toContain("echo __MCP_DONE_");
    expect(visible).not.toContain("deploy-bundle.sh 2>&1 | tail -40");
    // 旧实现切在第一次回显，只剩 94 个可见字符。
    expect(visible.length).toBe(1844);
  });

  it("取消之后紧接着的瞬间命令：回显落在输出之后，也要剥干净", () => {
    const raw = afterCancel;
    const command = raw.split(/\r?\n/)[0];
    const marker = /__MCP_DONE_[a-z0-9]+__/.exec(raw)?.[0] ?? "";
    expect(command).toBe("echo LOCK_RELEASED");
    expect(marker).not.toBe("");
    expect(raw.match(/echo __MCP_DONE_/g)).toHaveLength(2);

    const out = cleanCommandOutput(raw, command, marker);
    // 只认「输出之前」的回显会得到 `LOCK_RELEASED\necho __MCP_DONE_…:$?`。
    expect(visibleTerminalText(out)).toBe("LOCK_RELEASED");
  });

  it("命令没有输出时结果是空串，不留回显", () => {
    const marker = "__MCP_DONE_quiet__";
    const helper = `echo ${marker}:$?`;
    // 慢命令的回显在输出之前，瞬间命令的回显在输出之后；两种都不能留。
    for (const raw of [
      `$ true\r\n${helper}\r\nuser@host:~$ ${helper}\r\n${marker}:0\r\n`,
      `$ true\r\n${helper}\r\nuser@host:~$ ${marker}:0\r\n`,
    ]) {
      expect(visibleTerminalText(cleanCommandOutput(raw, "true", marker))).toBe("");
    }
  });

  it("helper 行只回显一次时结果不变（回归保护）", () => {
    const raw = singleEcho;
    const command = raw.split(/\r?\n/)[0];
    const out = cleanCommandOutput(raw, command, "__MCP_DONE_1bg1ta4g3zu__");
    const visible = visibleTerminalText(out);

    expect(visible).toContain("--- deploy script ---");
    expect(visible).toContain("--- disk ---");
    expect(visible).not.toContain("echo __MCP_DONE_");
    expect(visible).not.toContain("systemctl is-active");
    expect(visible.length).toBe(890);
  });

  it("超时且命令输出尚未到达时，不伪造任何输出", () => {
    const raw = timedOut;
    const command = raw.split(/\r?\n/)[0];
    const out = cleanCommandOutput(raw, command, "__MCP_DONE_l3h4y8s18b__");

    expect(visibleTerminalText(out).trim()).toBe("");
  });

  it("命令输出里正好含 marker 文本时不会被误切", () => {
    const marker = "__MCP_DONE_zz__";
    const raw = `echo ${marker}:$?\r\ngrep ${marker} log\r\n${marker}:0\r\n`;
    const out = cleanCommandOutput(raw, `echo ${marker}:$?`, marker);
    // 结果行是最后一处 `<marker>:<数字>`，前面的 grep 输出必须留下。
    expect(visibleTerminalText(out)).toContain("grep");
  });
});
