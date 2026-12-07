// MCP exec_in_tab 超时收场的纯函数：从 useMcpBridge 抽出，便于单测。
//
// `commandSent` 决定这是一次「等待超时」还是「根本没发出去」。前者远端进程可能
// 还在跑，重试会让命令执行两遍；后者（确认弹窗没人点、建连/重连超时）远端
// 什么都没发生，可以安全重试。旧实现两者都报 timed_out + 「远端进程可能仍在
// 运行」，把没发出的命令也说成可能在跑，调用方只能靠猜。

export type ExecTimeoutStatus = "failed" | "timed_out";

export interface ExecTimeoutOutcome {
  status: ExecTimeoutStatus;
  phase: ExecTimeoutStatus;
  possible_remote_still_running: boolean;
  error: string;
}

const SENT_HINT =
  "远端进程未被终止，可能仍在运行。先用 ssh_status 或 ssh_wait 查询该任务，" +
  "确认结果后再决定是否重试；需要终止时用 ssh_cancel。";

const NOT_SENT_HINT =
  "常见原因：确认弹窗未处理、会话重连失败或建连超时。远端没有执行任何命令，可以安全重试。";

/** 命令行硬超时（`timeout` 秒内未确认完成）。 */
export function execHardTimeoutOutcome(timeoutSecs: number, commandSent: boolean): ExecTimeoutOutcome {
  if (commandSent) {
    return {
      status: "timed_out",
      phase: "timed_out",
      possible_remote_still_running: true,
      error: `命令超时（${timeoutSecs}秒内未确认完成），已捕获的输出随结果返回。${SENT_HINT}`,
    };
  }
  return {
    status: "failed",
    phase: "failed",
    possible_remote_still_running: false,
    error: `等待 ${timeoutSecs} 秒后命令仍未发送。${NOT_SENT_HINT}`,
  };
}

/** 兜底看门狗（从拿到执行锁起 `waitSecs` 秒内未结束，覆盖弹窗、重连、执行全链路）。 */
export function execWatchdogOutcome(waitSecs: number, commandSent: boolean): ExecTimeoutOutcome {
  if (commandSent) {
    return {
      status: "timed_out",
      phase: "timed_out",
      possible_remote_still_running: true,
      error: `命令在 ${waitSecs} 秒内未结束。命令已发送到远端，可能仍在运行——${SENT_HINT}`,
    };
  }
  return {
    status: "failed",
    phase: "failed",
    possible_remote_still_running: false,
    error: `命令在 ${waitSecs} 秒内未能开始。${NOT_SENT_HINT}`,
  };
}
