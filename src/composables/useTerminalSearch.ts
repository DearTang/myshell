// 终端内搜索（Ctrl+F）：搜索条只在本面板打开时渲染；命中结果由 xterm 自身
// 滚动并选中，不引入额外的装饰色（xterm 的 decorations 只接受 #RRGGBB 字面量，
// 会把令牌体系撕开一道口子）。
import { nextTick, ref } from "vue";
import type { Ref } from "vue";
import type { SearchAddon } from "@xterm/addon-search";
import type { Terminal } from "@xterm/xterm";

export interface TerminalSearchController {
  open: Ref<boolean>;
  query: Ref<string>;
  miss: Ref<boolean>;
  inputRef: Ref<{ focus: () => void } | null>;
  openSearch(): void;
  closeSearch(): void;
  step(direction: 1 | -1): void;
  onInput(): void;
}

/**
 * @param getAddon 取当前生命周期的 SearchAddon（会话重建后句柄会换）。
 * @param getTerm   取当前生命周期的 Terminal（closeSearch 要把焦点还给终端）。
 */
export function useTerminalSearch(
  getAddon: () => SearchAddon | null,
  getTerm: () => Terminal | null,
): TerminalSearchController {
  const open = ref(false);
  const query = ref("");
  const miss = ref(false);
  const inputRef = ref<{ focus: () => void } | null>(null);

  function openSearch(): void {
    open.value = true;
    void nextTick(() => inputRef.value?.focus());
  }

  function closeSearch(): void {
    open.value = false;
    miss.value = false;
    getAddon()?.clearDecorations();
    getTerm()?.focus();
  }

  function step(direction: 1 | -1): void {
    const addon = getAddon();
    const q = query.value;
    if (!addon) return;
    if (!q) {
      addon.clearDecorations();
      miss.value = false;
      return;
    }
    const hit = direction === 1 ? addon.findNext(q, { incremental: true }) : addon.findPrevious(q);
    miss.value = !hit;
  }

  function onInput(): void {
    step(1);
  }

  return { open, query, miss, inputRef, openSearch, closeSearch, step, onInput };
}
