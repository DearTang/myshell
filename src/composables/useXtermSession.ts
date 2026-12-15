// xterm 实例的创建与输出管道：渲染器选择、就绪门控、OSC 52 防护、
// 尺寸同步、输出订阅与哨兵过滤。
// 每轮终端生命周期（sessionId 变化）重建一次，返回的句柄由调用方在
// dispose 时收场。
import { Terminal } from "@xterm/xterm";
import type { ITheme } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { CanvasAddon } from "@xterm/addon-canvas";
import { WebglAddon } from "@xterm/addon-webgl";
import { WebLinksAddon } from "@xterm/addon-web-links";
import { SearchAddon } from "@xterm/addon-search";
import { Unicode11Addon } from "@xterm/addon-unicode11";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { onSshClosed, onSshOutput, sshReady, type ConnType } from "@/api";
import { createSentinelFilter } from "@/utils/sentinel-filter";
import { resolveRenderer } from "@/composables/useRendererPref";
import type { RendererBackend } from "@/composables/useRendererPref";
import { reactive } from "vue";
import { parseOsc7Path } from "@/utils/osc7";

/** Latest OSC 7 working directory per terminal session (sid → path). */
export const terminalOscCwd: Record<string, string> = reactive({});

export interface XtermSessionOptions {
  /** 挂载容器（必须有真实尺寸，否则 fit 会算出错误的列数）。 */
  container: HTMLElement;
  /** 本轮会话 id。 */
  sessionId: string;
  /** 连接类型：本地终端不适用 ssh_ready 握手。 */
  connType?: ConnType;
  /** 渲染后端偏好。 */
  rendererBackend: RendererBackend;
  /** 终端配色（xterm ITheme）。 */
  theme: ITheme;
  /** 选区底色（低透明度时会被提亮，见 visibleSelection）。 */
  selectionBackground: string | undefined;
  /** 终端字体栈。 */
  fontFamily: string;
  /** 终端字号（px）。 */
  fontSize: number;
  /** 回滚缓冲行数。 */
  scrollback: number;
  /** 把尺寸推给后端（ssh_resize / local_resize）。 */
  resizeTo(sessionId: string, cols: number, rows: number): void;
  /** 往终端写一行（cwd 探针用）。 */
  sendTo(sessionId: string, data: string): Promise<void>;
  /** Ctrl+F 打开搜索条。 */
  openSearch(): void;
  /** SSH 会话被远端 / 网络关闭。 */
  onClosed(): void;
}

export interface XtermSession {
  term: Terminal;
  fitAddon: FitAddon;
  searchAddon: SearchAddon;
  /** 重排一次：测量容器 → fit → 返回新的行列。容器过小或 fit 抛错时返回 null。 */
  fit(): { cols: number; rows: number } | null;
  /** 远端 cwd 的哨兵探针：往 PTY 注入一条带哨兵的 echo，从输出流截回。 */
  probeRemoteCwd(): Promise<string | null>;
  /** 导出当前滚动缓冲为纯文本。 */
  exportBufferText(): string;
  /** 开始录制此后的终端输出。 */
  startRecording(): void;
  /** 停止录制并返回已捕获的文本。 */
  stopRecording(): string;
  /** 收场：退订、销毁 xterm。 */
  dispose(): void;
}

/** 选区底色抬亮：很多配色预设给 ~27% 透明度，几乎看不见选中范围。 */
export function visibleSelection(color: string | undefined): string | undefined {
  if (!color) return color;
  // 8-digit #RRGGBBAA → 把低 alpha 字节换成 cc（≈80%）。
  if (/^#[0-9a-fA-F]{8}$/.test(color)) {
    return color.slice(0, 7) + "cc";
  }
  // 6-digit #RRGGBB（不透明）→ 已经够可见，保持原样。
  return color;
}

/** 强制光标色 = 前景色，cursorAccent = 背景色。
 *  前景色按定义就是与背景可读的那一支，用它当光标色在任意显示器上都有
 *  足够对比度（有些配色预设自带的光标色在特定屏上几乎不可见）。 */
export function forceVisibleCursor(theme: ITheme): { cursor?: string; cursorAccent?: string } {
  const out: { cursor?: string; cursorAccent?: string } = {};
  if (theme.foreground) out.cursor = theme.foreground;
  if (theme.background) out.cursorAccent = theme.background;
  return out;
}

/** 创建 xterm 实例并接管输出管道。调用方负责在 dispose 后不再触碰句柄。 */
export function createXtermSession(options: XtermSessionOptions): XtermSession {
  const { container, sessionId: sid, connType } = options;

  const t = new Terminal({
    cursorBlink: true,
    // Bar cursor (a 1-cell-wide vertical line) instead of the default solid
    // block. The bar stays continuously visible even where a filled block
    // would blend into a similar-colored background, and it doesn't depend
    // on focus to render (the DOM renderer only paints the block cursor
    // while focused). Pairs with forceVisibleCursor() — that owns the
    // color, this owns the shape. cursorWidth is in CSS px (1 is a hairline;
    // 2 reads clearly without eating the next glyph).
    cursorStyle: "bar",
    cursorWidth: 2,
    fontSize: options.fontSize,
    fontFamily: options.fontFamily,
    theme: {
      ...options.theme,
      ...forceVisibleCursor(options.theme),
      selectionBackground: visibleSelection(options.selectionBackground),
      // 恒定透明：底色由 .terminal-wrap 的 var(--glass-bg) 承载，
      // xterm 若再画一层实底，玻璃就被彻底挡住了。
      background: "rgba(0, 0, 0, 0)",
    },
    allowProposedApi: true,
    scrollback: options.scrollback,
    // 常开：xterm 背景透明需要它，且与实心度无关 —— 底色恒由玻璃 div 提供。
    allowTransparency: true,
  });

  const fit = new FitAddon();
  t.loadAddon(fit);
  t.loadAddon(new WebLinksAddon());

  // Unicode 11 宽度表：CJK / emoji 按现代终端口径计算（xterm 默认 Unicode 6，
  // 部分中文与 emoji 会错位一列）。allowProposedApi 已开启。
  try {
    t.loadAddon(new Unicode11Addon());
    t.unicode.activeVersion = "11";
  } catch (e) {
    console.warn("[xterm] Unicode11 addon unavailable:", e);
  }

  // 终端内搜索：Ctrl/Cmd+F 由自定义键处理器截获，命中即打开搜索条并阻止
  // 按键继续发往 PTY（否则远端会收到 ^F）。
  const search = new SearchAddon();
  t.loadAddon(search);
  t.attachCustomKeyEventHandler((event) => {
    if (
      event.type === "keydown" &&
      (event.ctrlKey || event.metaKey) &&
      !event.altKey &&
      !event.shiftKey &&
      event.key.toLowerCase() === "f"
    ) {
      options.openSearch();
      return false;
    }
    return true;
  });

  t.open(container);

  // Renderer choice drives the "cursor / selection invisible" reports, so
  // it's user-overridable (see useRendererPref). Default behavior:
  //  • Background image set → WebGL renderer. It redraws every frame, which
  //    is required for clean compositing under allowTransparency: the canvas
  //    renderer leaves ghosts/smearing on transparent backgrounds (input
  //    chars appear to "jump", worst on the local ConPTY path).
  //  • No background image → Canvas renderer (addon-canvas). It paints the
  //    cursor AND the selection directly onto the same canvas as the text —
  //    unlike the WebGL renderer, which draws the cursor on a SEPARATE
  //    transparent 2D-canvas overlay (xtermjs/xterm.js#2614) that can fail
  //    to composite on some GPU/driver + WebView2 combos, making the cursor
  //    and selection never appear. The canvas renderer has no such overlay,
  //    so it's the most robust against this whole class of bug. It also
  //    beats the xterm 5.x default DOM renderer, which only shows the cursor
  //    while focused and has its own known cursor bugs (#3271).
  //  • The DOM renderer is opt-in only (for a user who hits trouble with the
  //    other two). It's the lightest, no-canvas path.
  // Falls back to canvas if a forced WebGL/Canvas renderer isn't usable
  // (old GPU/drivers). Toggling the background-image setting or the
  // renderer pref after open needs a tab reopen to switch renderers (this
  // runs once per terminal build).
  const renderer = resolveRenderer(options.rendererBackend);
  if (renderer === "webgl") {
    try {
      t.loadAddon(new WebglAddon());
    } catch (e) {
      console.warn("[xterm] WebGL renderer unavailable, falling back to canvas:", e);
      try {
        t.loadAddon(new CanvasAddon());
      } catch {
        /* 极罕见：canvas 是兼容性最好的那个，失败就退回 DOM 默认渲染器 */
      }
    }
  } else if (renderer === "canvas") {
    try {
      t.loadAddon(new CanvasAddon());
    } catch (e) {
      console.warn("[xterm] Canvas renderer unavailable, using DOM default:", e);
    }
  }
  // renderer === "dom"：xterm 5.x 的内置 DOM 渲染器是默认，不加载任何 addon。

  // Renderer readiness gate: after swapping in the Canvas/WebGL renderer,
  // xterm's _renderService is briefly undefined during the transition. Any
  // operation that triggers Viewport.syncScrollArea (write, scroll,
  // ResizeObserver) in that gap throws "Cannot read properties of undefined
  // (reading 'dimensions')" — which crashes WebView2's render process,
  // freezing the entire UI. We buffer SSH data until two animation frames
  // pass (ensuring the renderer has settled) or 300ms elapses.
  let rendererReady = false;
  const pendingData: Uint8Array[] = [];
  const flush = () => {
    rendererReady = true;
    for (const d of pendingData) {
      try {
        t.write(d);
      } catch {
        /* renderer still settling */
      }
    }
    pendingData.length = 0;
  };
  requestAnimationFrame(() => requestAnimationFrame(() => flush()));
  // Safety net: if rAF never fires (background tab), force-flush after 300ms.
  setTimeout(flush, 300);

  // OSC 7 (`file://host/path`): shells that emit it report their current
  // working directory on every prompt. Used by SFTP's optional auto-follow.
  t.parser.registerOscHandler(7, (data: string) => {
    const path = parseOsc7Path(data);
    if (path) terminalOscCwd[sid] = path;
    return true;
  });

  // Block OSC 52 clipboard writes from the remote side. Without this,
  // a malicious SSH server can silently replace the user's clipboard
  // (e.g., swap a wallet address) by emitting the OSC 52 escape sequence.
  // Returning true tells xterm the sequence is fully handled — no
  // clipboard mutation occurs.
  t.parser.registerOscHandler(52, () => true);

  setTimeout(() => {
    // Guard against xterm.js race: fit() calls Viewport.syncScrollArea
    // which accesses renderer.dimensions — if the renderer isn't ready
    // yet (canvas init async), this throws "Cannot read properties of
    // undefined (reading 'dimensions')". Wrap in try/catch so the error
    // doesn't crash the WebView2 render process.
    try {
      fit.fit();
    } catch {
      // Retry once after a longer delay — by then the renderer should be ready.
      setTimeout(() => {
        try {
          fit.fit();
        } catch {
          /* give up */
        }
      }, 300);
    }
    options.resizeTo(sid, t.cols, t.rows);
  }, 100);

  // 拖拽上传的 cwd 探针等待者：filterSentinel 在输出流里截到哨兵行时
  // 逐个 resolve。生命周期绑定本轮终端（dispose 时清空并以 null 收场）。
  const cwdWaiters: Array<(cwd: string | null) => void> = [];
  // 取远端 cwd 的 in-flight 哨兵等待；同时只允许一次（拖一堆文件不会并发）。
  let cwdProbe: Promise<string | null> | null = null;

  // ── 哨兵行过滤 ────────────────────────────────────────────────────
  // MCP 的 `__MCP_DONE_<rand>__:$?` 与拖拽上传的 cwd 探针
  // `__MYSHLL_CWD_<rand>__$PWD` 都会在终端里留下用户不需要的回显行，
  // 统一由 utils/sentinel-filter 在数据进 xterm 前删掉。cwd 值经回调
  // 旁路取出给 cwdWaiters（同一个 pass 里取值 + 删行，不会分叉）。
  // 规则与踩过的坑见该模块的文档注释。
  const sentinel = createSentinelFilter((cwd) => {
    if (cwdWaiters.length === 0) return;
    const waiters = cwdWaiters.splice(0);
    for (const w of waiters) w(cwd);
  });
  const filterSentinel = (data: Uint8Array): Uint8Array | null => sentinel.feed(data);

  let closed = false;
  let firstOutputHandled = false;
  let recording = false;
  const recordChunks: string[] = [];
  const recordDecoder = new TextDecoder();
  const firstSyncTimers: Array<ReturnType<typeof setTimeout>> = [];
  let unlistenOutput: UnlistenFn | null = null;
  let unlistenClosed: UnlistenFn | null = null;

  const cwdCapable = connType === "ssh" || connType === "sftp";
  const probeRemoteCwd = cwdCapable ? probeCwd : async () => null;

  onSshOutput(sid, (data) => {
    if (closed) return;
    const filtered = filterSentinel(data);
    if (!filtered) return; // entire chunk was sentinel noise — skip
    if (recording) recordChunks.push(recordDecoder.decode(filtered, { stream: true }));
    if (!rendererReady) {
      pendingData.push(filtered);
      return;
    }
    t.write(filtered);
    if (!firstOutputHandled) {
      firstOutputHandled = true;
      // CRITICAL — push the real cols to the PTY AFTER the shell settles.
      // The PTY starts at 80×24 (main.rs local_connect) and the shell
      // (PSReadLine on pwsh, readline on bash) caches those cols. We MUST
      // overwrite them with the real width once the shell is ready; miss
      // the window and the backend stays at 80 while the frontend is e.g.
      // 120. Input past col 80 then makes the backend wrap while the
      // frontend doesn't, so PSReadLine repaints the edit line into the
      // wrong cells — characters "jump out" / the background "shifts left",
      // recovering only after Enter (a fresh prompt is a single line).
      // This is the classic xterm↔PTY cols desync.
      //
      // The first output frame means the shell drew its prompt (PSReadLine
      // is up), but its resize listener needs a beat to fully take over —
      // and the mount-time 100ms fit/resize usually lands BEFORE PSReadLine
      // initializes, so that one is lost. Re-fit + resize now AND on two
      // increasing delays so a slow shell init can't strand us at 80 cols.
      // (The community writeup that pinned this exact symptom used a 200ms
      // delay; we cover 0/250/600ms for varying shell cold-start times.)
      const syncRealCols = () => {
        try {
          fit.fit();
        } catch {
          /* container mid-transition */
        }
        options.resizeTo(sid, t.cols, t.rows);
      };
      syncRealCols();
      firstSyncTimers.push(setTimeout(syncRealCols, 250), setTimeout(syncRealCols, 600));
    }
  })
    .then((un) => {
      if (closed) un();
      else unlistenOutput = un;
      // Listeners are attached — release the backend's startup hold so the
      // login banner (MOTD / "Last login") captured during connect is
      // delivered. Local tabs have no hold; ssh_ready is a no-op there but
      // skip the IPC anyway.
      if (connType === "ssh" || connType === "sftp") {
        sshReady(sid).catch(() => {});
      }
    })
    .catch((e) => console.error("Failed to subscribe to ssh_output:", e));

  onSshClosed(sid, () => {
    if (closed) return;
    closed = true;
    t.write("\r\n\x1b[31m[Connection closed]\x1b[0m\r\n");
    t.options.cursorBlink = false;
    options.onClosed();
  })
    .then((un) => {
      if (closed) un();
      else unlistenClosed = un;
    })
    .catch((e) => console.error("Failed to subscribe to ssh_closed:", e));

  /** 重排一次：容器尺寸过小或 fit 抛错都直接放弃，不去污染 shell 的列数。
   *  ResizeObserver 与「切到活动标签」两条路径都走它。 */
  function fitNow(): { cols: number; rows: number } | null {
    const w = container.clientWidth;
    const h = container.clientHeight;
    if (w < 80 || h < 40) {
      console.warn(`[xterm] skipping fit — container too small (${w}x${h})`);
      return null;
    }
    const prevCols = t.cols;
    try {
      fit.fit();
    } catch (e) {
      console.warn("[xterm] fit() threw:", e);
      return null;
    }
    // Log suspicious shrinkage for diagnosis. Normal fits don't drop cols
    // by more than a few; a 60→11 drop is the bug we're hunting.
    if (t.cols < prevCols - 10) {
      console.warn(`[xterm] cols shrank ${prevCols}→${t.cols} at container ${w}x${h}`);
    }
    return { cols: t.cols, rows: t.rows };
  }

  // ── 取远端 cwd ────────────────────────────────────────────────────
  // 往 PTY 注入一条带哨兵的 `echo __MCP_CWD_<rand>__$PWD`，从输出流
  // 截回真实 cwd（回显与结果行都被 filterSentinel 挡掉，用户看不到）。
  // 复用 MCP sentinel 的既有通道，不新增后端命令。
  // 哨兵命名约束见 utils/sentinel-filter：必须含 "__MCP" 前缀，否则被
  // chunk 切开的半行不会被缓存；needle 与回显行的区分靠结果行正则。
  // 3s 超时 → resolve(null)，调用方回退 home（"~"，后端 resolve_path 处理）。
  const CWD_PROBE_TIMEOUT_MS = 3000;
  function probeCwd(): Promise<string | null> {
    if (cwdProbe) return cwdProbe;
    const token = Math.random().toString(36).slice(2, 10);
    cwdProbe = new Promise<string | null>((resolve) => {
      let timer: ReturnType<typeof setTimeout> | null = null;
      const done = (v: string | null) => {
        if (timer !== null) clearTimeout(timer);
        const i = cwdWaiters.indexOf(onHit);
        if (i >= 0) cwdWaiters.splice(i, 1);
        cwdProbe = null;
        resolve(v);
      };
      const onHit = (cwd: string | null) => done(cwd);
      cwdWaiters.push(onHit);
      timer = setTimeout(() => done(null), CWD_PROBE_TIMEOUT_MS);
      // 两条隔离手段叠加，覆盖不同的远端配置：
      // 1) 前导空格 —— HISTCONTROL=ignorespace 的机器直接跳过记录；
      // 2) `set +o history` 包裹 —— 没设 HISTCONTROL 时仍能阻止本条及后续
      //    命令写入历史（关闭动作发生在记录本条之前，故本条也不入史）。
      // 每个 set 都带 2>/dev/null：非 bash 登录 shell（sh/dash/fish）没有
      // history 选项，裸 set 会在用户终端打出 "Illegal option" 垃圾行。
      // 实测某台机器 HISTCONTROL 为空，仅靠空格无效，上下键仍会翻出探针。
      options
        .sendTo(sid, ` set +o history 2>/dev/null; echo __MCP_CWD_${token}__$PWD; set -o history 2>/dev/null\n`)
        .catch(() => done(null));
    });
    return cwdProbe;
  }

  /** Export the current xterm scrollback buffer as plain text. */
  function exportBufferText(): string {
    const buf = t.buffer.active;
    const lines: string[] = [];
    for (let i = 0; i < buf.length; i++) {
      const line = buf.getLine(i);
      if (!line) continue;
      lines.push(line.translateToString(true));
    }
    return lines.join("\n").replace(/\s+$/, "");
  }

  function startRecording(): void {
    recordChunks.length = 0;
    recordDecoder.decode();
    recording = true;
  }

  function stopRecording(): string {
    recording = false;
    recordChunks.push(recordDecoder.decode());
    const out = recordChunks.join("");
    recordChunks.length = 0;
    return out;
  }

  function dispose(): void {
    closed = true;
    delete terminalOscCwd[sid];
    // 未完成的 cwd 探针不能挂着：dispose 之后 PTY 输出不会再进来，
    // 等待者会一直挂到 3s 超时。直接以 null 收场。
    cwdWaiters.splice(0).forEach((w) => w(null));
    cwdProbe = null;
    unlistenOutput?.();
    unlistenClosed?.();
    firstSyncTimers.forEach(clearTimeout);
    firstSyncTimers.length = 0;
    t.dispose();
  }

  return {
    term: t,
    fitAddon: fit,
    searchAddon: search,
    fit: fitNow,
    probeRemoteCwd,
    exportBufferText,
    startRecording,
    stopRecording,
    dispose,
  };
}
