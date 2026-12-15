// ZMODEM 会话（原生 Rust 通道）与终端侧的配套 UI 状态。
// 数据面全在 Rust（zmodem.js 只剩兼容桥），前端只做四件事：
//   1) 订阅 zmodem_* 事件并维护进度浮层状态；
//   2) 手动 sz/rz 的目录 / 文件选择；
//   3) 拖拽上传走 ZMODEM 通道时的路径交接；
//   4) sz/rz 静默失败时的兜底提示。
import { ref } from "vue";
import type { Ref } from "vue";
import { open } from "@tauri-apps/plugin-dialog";
import {
  nudgeMouseCursor,
  onZmodemEnd,
  onZmodemError,
  onZmodemFileComplete,
  onZmodemFileSkipped,
  onZmodemOffer,
  onZmodemProgress,
  onZmodemRaw,
  onZmodemStart,
  sshSendZmodemAbort,
  zmodemAcceptOffer,
  zmodemStartUpload,
} from "@/api";
import { ZmodemBridge } from "@/zmodem-bridge";
import type { ZmodemStatus } from "@/zmodem-bridge";

export interface ZmodemSessionDeps {
  /** 当前会话 id（重连会换新值）。 */
  getSessionId(): string;
  /** 往终端写一行提示（带 CRLF 包裹）。 */
  write(message: string): void;
  /** 本轮终端生命周期是否已结束（迟到事件不应再动 UI）。 */
  isClosed(): boolean;
  /** 拖拽上传在 ZMODEM 通道上挂起的路径（取走后由本模块起上传）。 */
  takeAutoUploadPaths(): string[] | null;
  /** 本轮拖拽的 ZMODEM 会话是否仍在进行（远端 rz 重邀时避免弹手动选择器）。 */
  isDragZmodemActive(): boolean;
  /** 清掉「拖拽上传的 rz 会话正在进行」标记。 */
  clearDragZmodem(): void;
}

export interface ZmodemSessionController {
  /** 进度浮层状态。 */
  status: Ref<ZmodemStatus>;
  /** 本轮是否有 ZMODEM 会话在进行（终端输入在此期间被吞）。 */
  isActive(): boolean;
  /** 订阅本轮会话的 zmodem_* 事件；返回退订函数。 */
  setup(sid: string): () => void;
  /** 用户在进度浮层点了取消。 */
  cancel(): void;
  /** 记录用户敲过 sz/rz，用于「静默失败」兜底提示。 */
  noteIntent(command: string): void;
}

/** lrzsz 的 sz 对"文件不存在"是**静默**退出：实测 `sz 123.5xt` 退出码 128、
 *  一个字节都不输出（连 ZDLE 都没有），后端状态机压根不会被唤醒，拿不到
 *  任何信号 —— 终端上只表现为敲完命令直接回到提示符，用户无法区分
 *  "传完了"、"失败了"还是"命令打错了"。这里在客户端补一个兜底提示。
 *  纯提示行（不弹窗、不改变终端状态），误报代价很低。 */
const ZMODEM_SILENT_HINT_MS = 6000;

/** Join the picked dir with an offer name. `sz -r 目录` offers carry
 *  relative subpaths ("dir/sub/file.txt") — sanitize each segment and
 *  keep the tree: empty / "." / ".." / drive-letter segments are dropped,
 *  so the path can never escape the picked directory. All segments gone
 *  (pathological name) → benign flat fallback. */
function joinZmodemPath(dir: string, name: string): string {
  const sep = dir.includes("/") && !dir.includes("\\") ? "/" : "\\";
  const trimmed = dir.endsWith(sep) ? dir.slice(0, -1) : dir;
  const segs = name
    .split(/[\\/]/)
    .map((s) => s.trim().replace(/[. ]+$/, ""))
    .filter((s) => s && s !== "." && s !== ".." && !s.includes(":"));
  if (segs.length === 0) return `${trimmed}${sep}myshell-download.bin`;
  return `${trimmed}${sep}${segs.join(sep)}`;
}

/** 整条命令是否为带覆盖开关的 rz（-y / 组合短选项含 y / --overwrite）。
 *  `--` 之后按文件名处理，不再解析选项；非 rz 命令一律 false。 */
export function rzOverwrites(command: string): boolean {
  if (!/^\s*rz(\s|$)/.test(command)) return false;
  for (const arg of command.trim().split(/\s+/).slice(1)) {
    if (arg === "--") break;
    if (arg === "--overwrite") return true;
    if (arg.startsWith("-") && !arg.startsWith("--") && arg.includes("y")) return true;
  }
  return false;
}

export function useZmodemSession(deps: ZmodemSessionDeps): ZmodemSessionController {
  const status = ref<ZmodemStatus>({
    active: false,
    direction: null,
    currentFile: "",
    bytesTransferred: 0,
    bytesTotal: 0,
    speedBps: 0,
    error: null,
    startTime: 0,
  });

  let active = false;
  let boundSessionId: string | null = null;
  let bridge: ZmodemBridge | null = null;
  let abortTimeout: ReturnType<typeof setTimeout> | null = null;

  // Native ZMODEM state（跨重建持久，与旧版 useRef 生命周期一致）。
  let nativeDir: string | null = null;
  let nativeCancelled = false;

  // sz/rz 静默失败的兜底提示。
  let zmodemIntentTimer: ReturnType<typeof setTimeout> | null = null;
  let sawZmodemSession = false;
  // 本轮 rz 是否带覆盖开关（拖拽上传固定 rz -y）。用于收窄 ZSKIP 提示。
  let rzOverwrite = false;

  function clearZmodemIntentHint(): void {
    if (zmodemIntentTimer !== null) {
      clearTimeout(zmodemIntentTimer);
      zmodemIntentTimer = null;
    }
  }

  /** 任何 ZMODEM 会话信号（start / offer）都算"起过了"，撤销待发提示。 */
  function markZmodemSessionStarted(): void {
    sawZmodemSession = true;
    clearZmodemIntentHint();
  }

  function noteIntent(command: string): void {
    clearZmodemIntentHint();
    rzOverwrite = rzOverwrites(command);
    // 只认整条命令就是 sz / rz 及其参数，避免 `echo sz`、`ls | sz` 之类的
    // 误伤（那类命令同样不会起会话，但用户并不需要这个提示）。
    if (!/^\s*(sz|rz)(\s|$)/.test(command)) return;
    sawZmodemSession = false;
    zmodemIntentTimer = setTimeout(() => {
      zmodemIntentTimer = null;
      if (sawZmodemSession || deps.isClosed()) return;
      deps.write(
        "\r\n\x1b[33m[ZMODEM 提示] 未检测到远端发起传输。lrzsz 的 sz/rz 在文件不存在时" +
          "会静默退出（无任何输出）；请确认文件名与路径是否正确。\x1b[0m\r\n",
      );
    }, ZMODEM_SILENT_HINT_MS);
  }

  /** 取消 ZMODEM 会话的统一出口：发 abort + 立刻本地复位 + 2s 兜底。
   *
   * 三个动作缺一不可：
   * - 发 abort 让 Rust 走 CAN×8、切回 Normal、发 zmodem_end、清 sender；
   * - 本地立刻复位 active —— onData 在它为 true 时吞掉所有按键，多等
   *   一拍就是「终端不可操作」；
   * - 2s 兜底防 zmodem_end 丢失（IPC 失败 / 会话已死）。
   *
   * `targetSid`：事件处理器要传当时的 `sid` —— 组件重建后 sessionId 已换新
   * 值，迟到的旧事件不该误伤新会话。
   */
  function abort(targetSid: string = deps.getSessionId()): void {
    active = false;
    deps.clearDragZmodem();
    sshSendZmodemAbort(targetSid).catch(() => {});
    if (abortTimeout) clearTimeout(abortTimeout);
    abortTimeout = setTimeout(() => {
      active = false;
      deps.clearDragZmodem();
      abortTimeout = null;
      deps.write("\r\n\x1b[33m[abort 超时 — 强制复位]\x1b[0m\r\n");
    }, 2000);
  }

  /** Hand the picked files/folders to the native Rust uploader, or abort
   *  when the user dismissed the picker without a selection. */
  async function commitNativeUpload(paths: string[]): Promise<void> {
    if (paths.length === 0) {
      abort();
      return;
    }
    try {
      await zmodemStartUpload(deps.getSessionId(), paths);
      // Activate the progress overlay. bytesTotal starts at 0 — the first
      // zmodem_progress event carries the real file size (the backend
      // stats/expands the selection). onZmodemProgress ignores events while
      // active is false, so this must be set before bytes flow.
      const firstName = paths[0].split(/[\\/]/).pop() || "file";
      status.value = {
        active: true,
        direction: "upload",
        currentFile: paths.length === 1 ? firstName : `${firstName} 等 ${paths.length} 项`,
        bytesTransferred: 0,
        bytesTotal: 0,
        speedBps: 0,
        error: null,
        startTime: Date.now(),
      };
    } catch (e) {
      console.error("native upload start failed:", e);
      abort();
    }
  }

  async function pickUploadFiles(): Promise<void> {
    await nudgeMouseCursor().catch(() => {});
    let selected: string | string[] | null = null;
    try {
      selected = await open({ multiple: true });
    } catch (e) {
      // 对话框本身失败也不能搁浅会话：走空选择 = 取消。
      console.error("upload file picker failed:", e);
    }
    const paths: string[] = !selected ? [] : Array.isArray(selected) ? selected : [selected];
    await commitNativeUpload(paths);
  }

  async function promptNativeDir(): Promise<string | null> {
    if (nativeCancelled) return null;
    if (nativeDir !== null) return nativeDir;
    // The picker opens right after the user typed `sz …` — nudge the
    // pointer visible first (WebView2 "hide pointer while typing" keeps
    // it invisible over native dialogs, see nudgeMouseCursor docs).
    await nudgeMouseCursor().catch(() => {});
    const dir = await open({ directory: true });
    if (typeof dir === "string" && dir.length > 0) {
      nativeDir = dir;
      return dir;
    }
    nativeCancelled = true;
    return null;
  }

  function setup(sid: string): () => void {
    boundSessionId = sid;
    const unlisteners: Array<() => void> = [];
    let disposed = false;

    // Rust has already filtered terminal output from protocol bytes, so
    // zmodem_raw only fires when a session is actually starting.
    onZmodemStart(sid, (direction) => {
      active = true;
      markZmodemSessionStarted();
      if (direction === "download") {
        nativeDir = null;
        nativeCancelled = false;
      } else if (direction === "upload") {
        // 拖拽上传的自动路径：等的就是这一刻。把挂起的路径直接交给
        // zmodemStartUpload（它自己点亮进度浮层），不弹文件选择器。
        const pendingPaths = deps.takeAutoUploadPaths();
        if (pendingPaths !== null) {
          rzOverwrite = true; // useDropUpload 固定发 rz -y
          void commitNativeUpload(pendingPaths);
        } else if (deps.isDragZmodemActive()) {
          // 同一轮拖拽上传还在进行（远端 rz 被拒后重新邀请 / 多文件间隙的
          // ZRINIT），此时弹选择器等于把用户拽回手动流程。主动收场。
          // 必须立刻自清：残留的 true 会让此后每一次手动 rz 都被吃掉。
          deps.clearDragZmodem();
          abort(sid);
          deps.write("\r\n\x1b[33m[拖拽上传] 传输已结束\x1b[0m\r\n");
        } else {
          // 手动 rz：直接弹系统文件选择框，不再经过内嵌的「文件/文件夹」
          // 二选一中间层（用户反馈：多一步徒增复杂且是卡死多发地）。关闭
          // 对话框不选 = 取消（commitNativeUpload 的空路径走 abort）。
          // 文件夹上传走拖拽路径（拖入即递归），不在这条手动路径上保留。
          void pickUploadFiles();
        }
      }
      deps.write("\r\n\x1b[36m[ZMODEM 传输开始 — 终端输入已屏蔽]\x1b[0m\r\n");
    })
      .then((un) => {
        if (disposed) un();
        else unlisteners.push(un);
      })
      .catch((e) => console.error("Failed to subscribe to zmodem_start:", e));

    onZmodemRaw(sid, (_data) => {
      // Native Rust handles both upload and download protocol bytes.
      // Nothing to feed to the JS bridge.
    })
      .then((un) => {
        if (disposed) un();
        else unlisteners.push(un);
      })
      .catch((e) => console.error("Failed to subscribe to zmodem_raw:", e));

    // Native download: a file is offered — prompt for dir (once), accept/skip.
    onZmodemOffer(sid, (p) => {
      markZmodemSessionStarted();
      void (async () => {
        try {
          const dir = await promptNativeDir();
          const path = dir !== null ? joinZmodemPath(dir, p.fileName) : null;
          if (path !== null) {
            status.value = {
              active: true,
              direction: "download",
              currentFile: p.fileName,
              bytesTransferred: 0,
              bytesTotal: p.fileSize,
              speedBps: 0,
              error: null,
              startTime: Date.now(),
            };
          }
          await zmodemAcceptOffer(deps.getSessionId(), path);
        } catch (e) {
          // 拿不到目录 / IPC 失败时必须主动收场。接收端此时停在 WaitingAccept，
          // 而该状态被有意排除在空闲超时之外（目录选择器可以合法地开着几分钟），
          // 所以这里一旦不吭声，会话会永远停在 ZMODEM 模式：终端吞掉所有后续
          // 输出、按键也进不去，用户只能 Ctrl+C。先发取消序列再报给用户。
          console.error("zmodemAcceptOffer failed:", e);
          // 统一出口：abort 既发 abort 又复位本地状态（zmodem_end 丢失时
          // 下载方终端同样「能看不能打」）。
          abort(sid);
          deps.write(
            `\r\n\x1b[31m[ZMODEM 错误] 无法选择保存目录或提交失败，已取消本次传输：${e}\x1b[0m\r\n`,
          );
        }
      })();
    })
      .then((un) => {
        if (disposed) un();
        else unlisteners.push(un);
      })
      .catch((e) => console.error("Failed to subscribe to zmodem_offer:", e));

    // Native download: live byte progress.
    onZmodemProgress(sid, (p) => {
      const prev = status.value;
      if (!prev.active) return;
      const elapsed = (Date.now() - prev.startTime) / 1000;
      const speed = elapsed > 0 ? p.bytesTransferred / elapsed : 0;
      status.value = {
        ...prev,
        bytesTransferred: p.bytesTransferred,
        bytesTotal: p.bytesTotal,
        speedBps: speed,
      };
    })
      .then((un) => {
        if (disposed) un();
        else unlisteners.push(un);
      })
      .catch((e) => console.error("Failed to subscribe to zmodem_progress:", e));

    // Native download: single file finished — update progress to 100%.
    onZmodemFileComplete(sid, (p) => {
      const prev = status.value;
      if (!prev.active) return;
      status.value = {
        ...prev,
        bytesTransferred: p.bytesWritten,
        bytesTotal: p.bytesWritten,
        currentFile: p.fileName,
      };
    })
      .then((un) => {
        if (disposed) un();
        else unlisteners.push(un);
      })
      .catch((e) => console.error("Failed to subscribe to zmodem_file_complete:", e));

    // Receiver declined a file (ZSKIP). Not fatal — the transfer continues
    // with the remaining files. ZSKIP carries no reason code; the user's rz
    // command narrows it: with -y (or drag upload, which forces rz -y) an
    // existing file would have been overwritten, so a skip points at write
    // permission; without -y both causes remain possible.
    onZmodemFileSkipped(sid, (p) => {
      const reason = rzOverwrite
        ? "远端无法写入该文件：当前用户可能对目标目录没有写入权限，请检查目录权限"
        : "同名文件已存在且未加 rz -y 覆盖，或当前用户对目标目录无写入权限";
      deps.write(`\r\n\x1b[33m[ZMODEM] ${p.fileName} 被远端跳过（${reason}）\x1b[0m\r\n`);
    })
      .then((un) => {
        if (disposed) un();
        else unlisteners.push(un);
      })
      .catch((e) => console.error("Failed to subscribe to zmodem_file_skipped:", e));

    onZmodemEnd(sid, () => {
      active = false;
      nativeDir = null;
      nativeCancelled = false;
      rzOverwrite = false;
      deps.clearDragZmodem();
      bridge?.reset();
      // Cancel any pending force-reset — the Rust backend reported an
      // orderly ZFIN/CAN sequence so the bridge is clean.
      if (abortTimeout) {
        clearTimeout(abortTimeout);
        abortTimeout = null;
      }
      deps.write("\r\n\x1b[36m[ZMODEM 传输结束]\x1b[0m\r\n");
    })
      .then((un) => {
        if (disposed) un();
        else unlisteners.push(un);
      })
      .catch((e) => console.error("Failed to subscribe to zmodem_end:", e));

    // Native transfer: Rust-side fatal error (remote abort burst, ZABORT
    // frame, idle timeout). Write it to the terminal so the user sees WHY —
    // the overlay may not even be active yet (sz dies before offering the
    // first file when it can't read it), and the following zmodem_end hides
    // the overlay anyway.
    onZmodemError(sid, (message) => {
      status.value = { ...status.value, error: message };
      deps.write(`\r\n\x1b[31m[ZMODEM 错误] ${message}\x1b[0m\r\n`);
      // error 语义 = 传输已终结。active 若不复位，onData 全部被吞 ——
      // zmodem_end 丢失/迟到时终端表现为「能看不能打」（用户实报）。
      // Rust 侧 error 后通常还会发 end（那里会再清一次，重复复位幂等）。
      active = false;
      nativeDir = null;
      nativeCancelled = false;
      rzOverwrite = false;
      deps.clearDragZmodem();
    })
      .then((un) => {
        if (disposed) un();
        else unlisteners.push(un);
      })
      .catch((e) => console.error("Failed to subscribe to zmodem_error:", e));

    const b = new ZmodemBridge(sid);
    bridge = b;
    const unsubscribeStatus = b.onStatus((s) => {
      status.value = s;
    });

    return () => {
      disposed = true;
      unlisteners.forEach((u) => u());
      unsubscribeStatus();
      clearZmodemIntentHint();
      active = false;
      nativeDir = null;
      nativeCancelled = false;
      rzOverwrite = false;
      if (abortTimeout) {
        clearTimeout(abortTimeout);
        abortTimeout = null;
      }
      // 这里只销毁 JS 桥。对端 abort 由用户点击取消时显式发送；生命周期
      // 收场绝不调用 abort()，否则它的默认 targetSid 会取当前 props.sessionId，
      // 在重连切换后可能把 abort 发给刚建立的新会话。
      bridge?.abort();
      bridge?.reset();
      bridge = null;
      boundSessionId = null;
    };
  }

  function cancel(): void {
    bridge?.abort();
    bridge?.reset();
    // 发给本轮绑定的会话，而不是回调触发时可能已切换的 props.sessionId。
    abort(boundSessionId ?? deps.getSessionId());
  }

  return { status, isActive: () => active, setup, cancel, noteIntent };
}
