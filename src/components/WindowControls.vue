<!-- 窗口控制三联钮 ─ □ ✕。
     顶栏与保险库门禁页共用：门禁页是全屏覆盖层（z-index 5000），顶栏尚未渲染，
     若不共用，用户在解锁/设置密码阶段既不能最小化也不能关闭窗口。

     2026-10-09：改用 myui 的 MyWindowControls（v0.29.0 新增）。此前本文件
     自绘三个 <button> + 内联 SVG，是因为 myui 既无 caption 按钮条组件、
     图标注册表也没有 Maximize / Restore / Minus 三枚字形（EP 的 FullScreen
     是四角外扩角括号，语义是"进全屏"，用作最大化按钮属语义错配）。
     现两者都已补齐，图标与 Windows 规范字形由库提供。

     MyWindowControls 只 emit 事件、不碰窗口系统——本文件仍自己接
     getCurrentWindow()，myui 保持零桌面运行时依赖。 -->
<script setup lang="ts">
import { onMounted, onUnmounted, ref } from "vue";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { MyWindowControls } from "myui";
import type { UnlistenFn } from "@tauri-apps/api/event";

defineOptions({ name: "WindowControls" });

/** 门禁页叠在全局壁纸上，按钮使用比顶栏更醒目的覆盖层配色。 */
withDefaults(defineProps<{ tone?: "topbar" | "overlay" }>(), { tone: "topbar" });

/** 惰性取窗口句柄：`getCurrentWindow()` 在非 Tauri 环境（裸浏览器预览、
 *  单元测试）会因缺少 `__TAURI_INTERNALS__` 直接抛异常。放在 setup 顶层
 *  同步调用时，该异常会中断整个 AppShell 的 setup —— 表现为整页白屏而非
 *  仅窗口按钮失效，故推迟到首次使用时再取，失败只让按钮退化为不可用。 */
let win: ReturnType<typeof getCurrentWindow> | null = null;
function currentWin(): ReturnType<typeof getCurrentWindow> | null {
  if (win === null) {
    try {
      win = getCurrentWindow();
    } catch {
      return null;
    }
  }
  return win;
}
const isMaximized = ref(false);
let unlistenResized: UnlistenFn | null = null;

function minimizeWin(): void {
  void currentWin()?.minimize().catch(() => {
    /* best-effort */
  });
}

function toggleMaximize(): void {
  void currentWin()?.toggleMaximize().catch(() => {
    /* best-effort */
  });
}

function closeWin(): void {
  void currentWin()?.close().catch(() => {
    /* best-effort */
  });
}

onMounted(() => {
  const w = currentWin();
  if (!w) return;
  void w
    .isMaximized()
    .then((m) => {
      isMaximized.value = m;
    })
    .catch(() => {
      /* 权限缺失时按钮退化为普通图标 */
    });
  void w
    .onResized(async () => {
      isMaximized.value = await w.isMaximized().catch(() => isMaximized.value);
    })
    .then((fn) => {
      unlistenResized = fn;
    })
    .catch(() => {
      /* best-effort */
    });
});

onUnmounted(() => {
  unlistenResized?.();
  unlistenResized = null;
});
</script>

<template>
  <MyWindowControls
    class="window-controls"
    :class="`is-${tone}`"
    :maximized="isMaximized"
    @minimize="minimizeWin"
    @toggle-maximize="toggleMaximize"
    @close="closeWin"
  />
</template>

<style scoped>
/* ── MyWindowControls 之上叠两处 MyShell 的刻意偏离 ──

   1) 按钮全高：库默认 46×32（贴合常见标题栏），本项目顶栏与门禁页覆盖层
      都是 44px，按钮需 `height: 100%` 才与栏等高。**注意这条只对顶栏成立**
      —— 浮层的父容器是全屏的 `position: fixed; inset: 0`，绝对定位元素的
      `height: 100%` 会解析成整窗高，故 `.is-overlay` 必须显式把根高度钉回
      `--chrome-top-height`（见下）。
   2) 关闭钮悬停用系统红 `#e81123` 而非库默认的 `var(--danger)`——
      用户对 ─ □ ✕ 的红有肌肉记忆，主题色会认不出。这是早于 myui
      接入就存在的刻意选择，保留。

   两者都要下钻到 `.my-window-controls__btn`：MyWindowControls 是
   `inheritAttrs:false` + 根节点 mergeProps，所以根上的 .window-controls
   直接生效，子按钮是库内部结构，只能 :deep()。若 myui 日后改按钮类名，
   这两条会静默失效。 */
.window-controls {
  height: 100%;
}

.window-controls :deep(.my-window-controls__btn) {
  height: 100%;
  border-radius: 0;
  font-family: inherit;
  user-select: none;
  -webkit-user-select: none;
}

/* 关闭钮的红底是 Windows 系统语义色（#e81123 是 Win11 关闭按钮的实测值），
   不随主题色走；前景用 myui v1.9.5 起的 --danger-fg（双主题恒白），与库内
   MyWindowControls 的默认值同源，避免两处各写一份 #fff。 */
.window-controls :deep(.my-window-controls__btn.is-close:hover) {
  background: #e81123;
  color: var(--danger-fg, #fff);
}

.window-controls :deep(.my-window-controls__btn.is-close:active) {
  background: #f1707a;
  color: var(--danger-fg, #fff);
}

/* 门禁页顶边通铺一条中性灰条：只有右缘三枚窗口键，其余区域保持拖动。
   不用壁纸玻璃或深色浮层，避免登录页出现一块发黑的悬浮按钮盒。 */
.window-controls.is-overlay {
  position: absolute;
  top: 0;
  left: 0;
  right: 0;
  z-index: 1;
  height: var(--chrome-top-height);
  justify-content: flex-end;
  background: var(--bg-elevated);
  border-bottom: 1px solid var(--border-subtle);
}

.window-controls.is-overlay :deep(.my-window-controls__btn) {
  color: var(--text-primary);
}

.window-controls.is-overlay :deep(.my-window-controls__btn:hover) {
  background: var(--accent-primary-muted);
  color: var(--accent-primary-hover);
}

/* 关闭钮的系统红必须排在通用浮层 hover 之后，否则同权重规则会盖掉红底。 */
.window-controls.is-overlay :deep(.my-window-controls__btn.is-close:hover) {
  background: #e81123;
  color: var(--danger-fg, #fff);
}

.window-controls.is-overlay :deep(.my-window-controls__btn.is-close:active) {
  background: #f1707a;
  color: var(--danger-fg, #fff);
}
</style>
