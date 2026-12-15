import { describe, expect, it } from "vitest";
import { parseQuickCommand } from "./quickCommand";

describe("parseQuickCommand 换行符才执行", () => {
  it("单行无换行符：原样输入，不执行", () => {
    expect(parseQuickCommand("ls -la")).toEqual([
      { type: "cmd", text: "ls -la", execute: false },
    ]);
  });

  it("末尾有换行符：执行最后一行", () => {
    expect(parseQuickCommand("ls -la\n")).toEqual([
      { type: "cmd", text: "ls -la", execute: true },
    ]);
  });

  it("多行：行间换行执行，无换行末行只输入", () => {
    expect(parseQuickCommand("cd /tmp\nls\npwd")).toEqual([
      { type: "cmd", text: "cd /tmp", execute: true },
      { type: "cmd", text: "ls", execute: true },
      { type: "cmd", text: "pwd", execute: false },
    ]);
  });

  it("CRLF 与空行、注释行、delay 指令", () => {
    expect(parseQuickCommand("# comment\r\n\r\nmysql -u root -p\r\n# c2\r\n##delay:1.5s\r\npwd")).toEqual([
      { type: "cmd", text: "mysql -u root -p", execute: true },
      { type: "delay", ms: 1500 },
      { type: "cmd", text: "pwd", execute: false },
    ]);
  });

  it("保留命令行首尾空格，仅跳过纯空白行", () => {
    expect(parseQuickCommand("  echo hi  \n   ")).toEqual([
      { type: "cmd", text: "  echo hi  ", execute: true },
    ]);
  });

  it("空内容与纯注释没有步骤", () => {
    expect(parseQuickCommand("")).toEqual([]);
    expect(parseQuickCommand("# only comment\n\n")).toEqual([]);
  });
});
