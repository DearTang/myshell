// MCP exec_in_tab 超时收场：命令是否已发出必须决定状态与提示。
// 回归点：没发出去的命令曾被报成 timed_out +「远端进程可能仍在运行」。
import { describe, expect, it } from "vitest";

import { execHardTimeoutOutcome, execWatchdogOutcome } from "./mcpExecTimeout";

describe("exec timeout outcomes", () => {
  it("已发送的命令超时报 timed_out，并指向 ssh_status 而不是重试", () => {
    for (const outcome of [execHardTimeoutOutcome(30, true), execWatchdogOutcome(39, true)]) {
      expect(outcome.status).toBe("timed_out");
      expect(outcome.phase).toBe("timed_out");
      expect(outcome.possible_remote_still_running).toBe(true);
      expect(outcome.error).toContain("ssh_status");
      expect(outcome.error).not.toContain("可以安全重试");
    }
  });

  it("未发送的命令报 failed，远端无事发生，可安全重试", () => {
    for (const outcome of [execHardTimeoutOutcome(30, false), execWatchdogOutcome(39, false)]) {
      expect(outcome.status).toBe("failed");
      expect(outcome.phase).toBe("failed");
      expect(outcome.possible_remote_still_running).toBe(false);
      expect(outcome.error).toContain("可以安全重试");
      expect(outcome.error).not.toContain("可能仍在运行");
    }
  });

  it("提示里带上实际的等待秒数", () => {
    expect(execHardTimeoutOutcome(30, true).error).toContain("30秒");
    expect(execWatchdogOutcome(39, false).error).toContain("39 秒");
  });
});
