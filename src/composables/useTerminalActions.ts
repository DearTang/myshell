// 终端动作：截图、打开截图所在目录、修复远端 tty。
// 动作通过 sessions 的动作注册表暴露给壳层底部命令栏；sessionId 变化
// （重连）时自动迁移注册，截图用当前生命周期的 xterm 实例。
import { onUnmounted, ref, watch } from "vue";
import type { Ref } from "vue";
import type { Terminal } from "@xterm/xterm";
import { saveScreenshot, showInFolder } from "@/api";
import { captureTerminalToDataUrl } from "@/utils/screenshot";
import { registerSessionAction, unregisterSessionAction } from "@/store/sessions";
import { toast } from "myui";

export interface TerminalActionsOptions {
  getTerm(): Terminal | null;
  getSessionId(): string;
  getConnectionName(): string | undefined;
  sendTo(sessionId: string, data: string): Promise<void>;
}

export interface TerminalActions {
  screenshotCapturing: Ref<boolean>;
  handleScreenshot(): Promise<void>;
  repairTerminal(): void;
}

export function useTerminalActions(options: TerminalActionsOptions): TerminalActions {
  const screenshotCapturing = ref(false);

  /** Capture the terminal viewport and save it to the attachment directory.
   * Bound to the 📷 button in CommandBar. No-op if the xterm instance isn't
   * mounted yet (rare race during tab open).
   *
   * NOTE: the MCP `screenshot_terminal` bridge does NOT route through here —
   * it captures via `getTerminal(sessionId)` in useMcpBridge (same
   * `captureTerminalToDataUrl` + `saveScreenshot` pipeline, so the PNG is
   * identical). One shared pipeline, two thin call sites: routing MCP through
   * this component would need a return channel through the action registry for
   * no gain. */
  async function handleScreenshot(): Promise<void> {
    const t = options.getTerm();
    if (!t) {
      toast("终端尚未就绪，请稍候重试", { type: "error", duration: 4000 });
      return;
    }
    screenshotCapturing.value = true;

    try {
      const dataUrl = await captureTerminalToDataUrl(t);
      if (!dataUrl) {
        toast("截图失败：无法捕获终端画面", { type: "error", duration: 4000 });
        return;
      }
      const path = await saveScreenshot(dataUrl, options.getConnectionName() || options.getSessionId());
      // 带 action 的 toast 默认 duration=0（避免动作来不及点），这里显式给时长；
      // 「打开」是用户真正会去点的动作，给足 8s（旧的横幅只有 4s 且要精准命中按钮）。
      toast(`已保存：${path}`, {
        type: "success",
        duration: 8000,
        action: { label: "打开", onClick: () => openSavedPath(path) },
      });
    } catch (e: unknown) {
      const msg = e instanceof Error && e.message ? String(e.message) : String(e);
      // The Rust side returns a localized error when the attachment dir isn't
      // configured — surface it verbatim so the user knows what to fix.
      toast(msg.includes("附件目录") ? msg : `保存失败: ${msg}`, { type: "error", duration: 4000 });
    } finally {
      screenshotCapturing.value = false;
    }
  }

  /** 打开已保存截图所在目录（资源管理器中选中该文件）。 */
  async function openSavedPath(path: string): Promise<void> {
    try {
      if (path) await showInFolder(path);
    } catch {
      /* best-effort — ignore if open fails */
    }
  }

  /** 手动修复远端终端设置。
   *
   * 远端程序（lrzsz 的 rz/sz、崩溃的 vim、`cat` 二进制文件）可能把 tty 留在
   * raw 模式：不回显、readline 收不到整行、退格与方向键全乱，只有回车能出东西。
   * 客户端侧无法感知，只能靠用户手动触发。发 Ctrl-C（中断残留前台进程并让
   * readline 放弃当前行）+ `stty sane`（恢复 ECHO/ICANON/ISIG）。
   * 前导空格：配了 HISTCONTROL=ignorespace 的机器上不进历史。 */
  function repairTerminal(): void {
    const sid = options.getSessionId();
    options.sendTo(sid, "\x03").catch(() => {});
    void options.sendTo(sid, " stty sane\r").catch(() => {});
    options.getTerm()?.write("\r\n\x1b[33m[终端] 已发送 Ctrl-C + stty sane\x1b[0m\r\n");
  }

  // 命令栏被提升到壳层底部行后，它对所有 tab 都可见，但截图/修复只有
  // 拥有那个 xterm 实例的 TerminalPanel 能做。动作注册进 store，壳层按
  // sessionId 调用。重连会换 sessionId（tabId 才是跨重连稳定标识），所以
  // 必须 watch sessionId 迁移注册，不能只在 onMounted 注册。
  watch(
    () => options.getSessionId(),
    (sid, oldSid) => {
      if (oldSid) {
        unregisterSessionAction(oldSid, "screenshot");
        unregisterSessionAction(oldSid, "repair-terminal");
      }
      registerSessionAction(sid, "screenshot", () => void handleScreenshot());
      registerSessionAction(sid, "repair-terminal", repairTerminal);
    },
    { immediate: true },
  );

  onUnmounted(() => {
    unregisterSessionAction(options.getSessionId(), "screenshot");
    unregisterSessionAction(options.getSessionId(), "repair-terminal");
  });

  return { screenshotCapturing, handleScreenshot, repairTerminal };
}
