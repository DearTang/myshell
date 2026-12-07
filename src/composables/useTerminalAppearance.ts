// 终端外观：主题 / 字体 / 字号 / 回滚缓冲的响应式派生与热更新。
// xterm 实例本身不进响应式系统；这里只通过 getter 读取当前生命周期的
// term / fitAddon / container，在设置变化时原地更新，不重建会话。
import { computed, watch } from "vue";
import type { ComputedRef } from "vue";
import type { FitAddon } from "@xterm/addon-fit";
import type { Terminal } from "@xterm/xterm";
import { getActivePalette } from "@/store/appearance";
import { ui } from "@/store/ui";
import { primaryFont, resolveFontStack, terminalFontSize } from "@/composables/useTerminalFont";
import { forceVisibleCursor, visibleSelection } from "@/composables/useXtermSession";

export interface TerminalAppearanceOptions {
  getFontOverride(): string | undefined;
  getTerm(): Terminal | null;
  getFitAddon(): FitAddon | null;
  getContainer(): HTMLElement | null;
  getSessionId(): string;
  resizeTo(sessionId: string, cols: number, rows: number): Promise<void>;
}

export interface TerminalAppearance {
  terminalTheme: ComputedRef<ReturnType<typeof getActivePalette>["dark"]["terminal"]>;
  fontFamily: ComputedRef<string>;
  /** 字体就绪后重新测量字符格；Nerd Font 异步加载完成时也必须走一次。 */
  refitAfterFontSettle(): void;
}

export function useTerminalAppearance(options: TerminalAppearanceOptions): TerminalAppearance {
  const activePalette = computed(() => getActivePalette());
  const terminalTheme = computed(() =>
    (ui.isDark ? activePalette.value.dark : activePalette.value.light).terminal,
  );
  const fontFamily = computed(() => {
    const override = options.getFontOverride();
    return override ? resolveFontStack(override) : resolveFontStack(primaryFont.value);
  });

  /** 字体设置后的重排。xterm re-measures the cell width when fontFamily changes
   * but does NOT recompute cols, so cols × cellWidth silently drifts from the
   * container width. The terminal then keeps reporting stale cols to the PTY;
   * pwsh's PSReadLine absolutely-positions the cursor on EVERY keystroke and
   * repaints the whole input line against those stale cols — so glyphs land in
   * the wrong cells. On the transparent background + background-image path
   * those mis-drawn glyphs float over the wrong part of the image, which reads
   * as "characters typed beside the background, pushing it left" (worst when
   * input nears the right margin).
   *
   * The same drift bites the INITIAL fit: Nerd Font files load asynchronously,
   * so the mount-time fit() (100ms) can measure against the fallback font and
   * be wrong the instant the real font finishes loading. Waiting on
   * document.fonts.ready covers both the first-paint race and later font
   * switches. */
  function refitAfterFontSettle(): void {
    const t = options.getTerm();
    const fit = options.getFitAddon();
    if (!t || !fit) return;
    t.options.fontFamily = fontFamily.value;

    const refit = () => {
      const container = options.getContainer();
      // Same tiny-size guard as the ResizeObserver — don't fit against a
      // collapsed container (tab hidden mid-transition) and poison cols.
      if (!container || container.clientWidth < 80 || container.clientHeight < 40) return;
      try {
        fit.fit();
      } catch {
        return;
      }
      options.resizeTo(options.getSessionId(), t.cols, t.rows).catch(() => {});
    };

    if (typeof document !== "undefined" && document.fonts?.ready) {
      // document.fonts.ready resolves once all pending font loads settle; if
      // the font is already loaded it resolves immediately. catch → refit
      // anyway so a failed/never-resolving font load can't leave us on the
      // fallback metrics forever.
      document.fonts.ready.then(refit).catch(refit);
    } else {
      refit();
    }
  }

  // Live font update: apply a newly chosen terminal font to the existing
  // terminal without re-creating it. xterm.js re-rasterizes glyphs when
  // fontFamily changes, so the new font (and its Nerd Font glyphs) shows up
  // immediately on open tabs. Must refit after the change (see
  // refitAfterFontSettle for why).
  watch(fontFamily, () => {
    if (!options.getTerm()) return;
    refitAfterFontSettle();
  });

  // 字号变化同样要重排（字符格尺寸变了，列数必须重算），走同一条
  // refitAfterFontSettle 延迟路径。
  watch(terminalFontSize, (px) => {
    const t = options.getTerm();
    if (!t) return;
    t.options.fontSize = px;
    refitAfterFontSettle();
  });

  // 回滚缓冲热更新：xterm 支持在实例上改 scrollback，已滚出的历史保留。
  watch(
    () => ui.terminalScrollback,
    (n) => {
      const t = options.getTerm();
      if (!t) return;
      t.options.scrollback = n;
    },
  );

  // Live theme update: when the user switches palette or toggles dark/light
  // (applyTheme 会改 html[data-theme] 并重跑 applyColorPreset), update the
  // existing terminal theme without losing scrollback.
  // xterm.js 5.x supports live `term.options.theme` mutation.
  watch([() => activePalette.value.id, () => ui.isDark], () => {
    const t = options.getTerm();
    if (!t) return;

    // NOTE: must be a real alpha-0 color, not the "transparent" keyword — the
    // WebGL renderer can't parse "transparent" (canvas could), and falls back
    // to an opaque black clearColor, hiding the background image.
    const theme = terminalTheme.value;
    t.options.theme = {
      ...theme,
      ...forceVisibleCursor(theme),
      // 恒透明：底色由 .terminal-wrap 的玻璃承载（见样式段注释）。
      background: "rgba(0, 0, 0, 0)",
      selectionBackground: visibleSelection(theme.selectionBackground),
    };
    t.options.allowTransparency = true;
  });

  return { terminalTheme, fontFamily, refitAfterFontSettle };
}
