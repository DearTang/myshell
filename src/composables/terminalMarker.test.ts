// 终端完成判定：这是「命令在终端里跑完了，面板/MCP 却判超时」的回归钉。
// 旧实现只查标记的第一次出现（必然是命令回显 `echo <marker>:$?`），结果行
// 到了也发现不了，随后把已成功的命令判成 timed_out 并锁住连接。
import { describe, expect, it } from "vitest";

import { findMarkerResult, promptReturned, visibleTerminalText } from "./terminalMarker";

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
