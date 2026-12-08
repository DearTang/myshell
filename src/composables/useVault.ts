// 保险库门禁状态机 + 空闲自动锁。逻辑从旧 App.tsx 的 vault useEffect 群原样移植。
// 状态：checking（查询中/已上锁回到这里）→ setup（未初始化）/ unlock（已锁）/ ready（已解锁）。
import { ref, watch, onScopeDispose } from "vue";
import { mcpPresenceLastSeen, vaultStatus, lockVault } from "../api";
import { shouldDeferAutoLock } from "../utils/autoLock";
import { isTauri } from "../utils/environment";

export type VaultState = "checking" | "setup" | "unlock" | "ready";

export const vault = ref<VaultState>("checking");

/** 查询后端保险库状态并推进状态机（未 ready 时由 App.vue 周期驱动）。
 *  浏览器预览（无 Tauri IPC）直接落到 setup 态，不依赖 invoke 抛错。 */
export async function refreshVaultStatus(): Promise<void> {
  if (vault.value === "ready") return;
  if (!isTauri()) {
    vault.value = "setup";
    return;
  }
  try {
    const s = await vaultStatus();
    if (!s.initialized) vault.value = "setup";
    else if (s.unlocked) vault.value = "ready";
    else vault.value = "unlock";
  } catch (e) {
    // An IPC failure is NOT "the vault does not exist". `vault_status` is a
    // synchronous command that cannot fail logically, so this only fires on a
    // transient IPC error — yet the old code set "setup", which renders
    // MasterPasswordGate in setup mode ("设置登录密码") for a vault that
    // already exists. Submitting then hits setup_vault's guard and returns
    // "Vault 已初始化，请使用解锁", and nothing re-queries the state, so the
    // only escape was restarting the app. Stay in "checking" and let the
    // caller retry.
    console.warn("[vault] 查询保险库状态失败，保持现状并重试:", e);
    vault.value = "checking";
  }
}

// ── 空闲自动锁 ──────────────────────────────────────────────────────────
// 背景：窗口最小化时 webview 会节流 setTimeout，纯定时器不可靠。
// 因此同时记录 lastActivityAt（墙钟），窗口重新可见/聚焦时补查。
let autoLockTimer: ReturnType<typeof setTimeout> | undefined;
let autoLockListeners: Array<() => void> = [];

function getAutoLockMinutes(): number {
  const raw = localStorage.getItem("myshell-auto-lock-minutes") ?? "30";
  const n = parseInt(raw, 10);
  return isNaN(n) ? 30 : n;
}

export function startAutoLockWatcher(onLock: () => void): void {
  stopAutoLockWatcher();

  const minutes = getAutoLockMinutes();
  if (minutes <= 0) return; // 已禁用

  const timeoutMs = () => minutes * 60 * 1000;
  let lastActivityAt = Date.now();
  let lastReset = 0;
  let checkingLock = false;

  const doLock = (): void => {
    // 定时器已触发：先清掉句柄，推迟时由 armTimer 重新挂。
    clearTimeout(autoLockTimer);
    autoLockTimer = undefined;
    if (checkingLock) return;
    checkingLock = true;
    void (async () => {
      try {
        // MCP 心跳查询失败按「未在线」处理：安全优先，宁可锁也不留一个
        // 可能失效的豁免。
        let presenceMs = 0;
        try {
          presenceMs = await mcpPresenceLastSeen();
        } catch {
          presenceMs = 0;
        }
        // 查询期间用户可能又动了鼠标：用最新墙钟再判一次。
        if (
          shouldDeferAutoLock({
            lastActivityAt,
            presenceMs,
            now: Date.now(),
            timeoutMs: timeoutMs(),
          })
        ) {
          armTimer();
          return;
        }
        lockVault().catch(() => {
          /* 尽力而为 */
        });
        stopAutoLockWatcher();
        onLock();
      } finally {
        checkingLock = false;
      }
    })();
  };

  const armTimer = () => {
    clearTimeout(autoLockTimer);
    autoLockTimer = setTimeout(doLock, timeoutMs());
  };

  const checkElapsed = () => {
    if (Date.now() - lastActivityAt >= timeoutMs()) doLock();
    else armTimer();
  };

  const onActivity = () => {
    lastActivityAt = Date.now();
    // 节流：至多 5 秒重置一次（避免 mousemove 洪泛）
    const now = Date.now();
    if (now - lastReset < 5000) return;
    lastReset = now;
    if (autoLockTimer) armTimer();
  };

  const onVisibility = () => {
    if (document.visibilityState === "visible") checkElapsed();
  };

  armTimer();
  const events: Array<keyof WindowEventMap> = ["mousemove", "keydown", "click", "wheel", "touchstart"];
  events.forEach((ev) => window.addEventListener(ev, onActivity, { capture: true, passive: true }));
  window.addEventListener("visibilitychange", onVisibility);
  window.addEventListener("focus", checkElapsed);
  window.addEventListener("pageshow", checkElapsed);
  // 设置面板改动后广播此事件，即时生效。这个监听器必须进 autoLockListeners：
  // 否则每次改设置都会再叠一个 watcher，多个陈旧定时器同时锁库。
  const onAutoLockChanged = () => startAutoLockWatcher(onLock);
  window.addEventListener("myshell-auto-lock-changed", onAutoLockChanged);

  autoLockListeners = [
    () => events.forEach((ev) => window.removeEventListener(ev, onActivity, { capture: true })),
    () => window.removeEventListener("visibilitychange", onVisibility),
    () => window.removeEventListener("focus", checkElapsed),
    () => window.removeEventListener("pageshow", checkElapsed),
    () => window.removeEventListener("myshell-auto-lock-changed", onAutoLockChanged),
  ];
}

export function stopAutoLockWatcher(): void {
  if (autoLockTimer) {
    clearTimeout(autoLockTimer);
    autoLockTimer = undefined;
  }
  autoLockListeners.forEach((off) => off());
  autoLockListeners = [];
}

/** 把 vault 状态机作为应用级作用域挂载（App.vue setup 里调用一次）。 */
export function useVault(): { vault: typeof vault; refreshVaultStatus: typeof refreshVaultStatus } {
  const stop = watchVault();
  onScopeDispose(stop);
  return { vault, refreshVaultStatus };
}

function watchVault(): () => void {
  const stop = watch(vault, (state) => {
    if (state === "ready") {
      startAutoLockWatcher(() => {
        vault.value = "checking";
        void refreshVaultStatus();
      });
    } else {
      stopAutoLockWatcher();
    }
  });
  return stop;
}
