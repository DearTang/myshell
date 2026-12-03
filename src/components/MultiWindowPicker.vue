<!-- 多窗口会话选择器：从已连接的 SSH 终端 tab 里勾选要进入网格的会话。
     从 src-legacy/components/MultiWindowPicker.tsx 原样移植（会话列表改从 sessions store 读取）。
     超容量提示逻辑原在旧 App.tsx（mwOverflowPrompt）——现收进本组件：读取 localStorage 的
     myshell-multiwindow-cols/rows 计算容量（旧 getMultiWindowGridConfig 逻辑），超出时经
     myui confirmDialog 确认，用户确认后 emit 全部 ids。 -->
<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref } from "vue";
import { MyButton, MyCheckbox, MyIcon, confirmDialog } from "myui";
import type { Tab } from "@/api";
import { sessions } from "@/store/sessions";
import { isFocusInOverlayDialog } from "@/utils/dialogLayers";

defineOptions({ name: "MultiWindowPicker" });

const emit = defineEmits<{ close: []; confirm: [ids: string[]] }>();

/** Read multi-window grid rows/cols from localStorage (defaults: 2 rows x 3 cols). */
function getMultiWindowGridConfig(): { rows: number; cols: number } {
  const r = parseInt(localStorage.getItem("myshell-multiwindow-rows") ?? "2", 10);
  const col = parseInt(localStorage.getItem("myshell-multiwindow-cols") ?? "3", 10);
  return {
    rows: isNaN(r) || r < 1 ? 2 : Math.min(r, 6),
    cols: isNaN(col) || col < 1 ? 3 : Math.min(col, 6),
  };
}

/** Max visible windows = rows * cols. */
function getMultiWindowCapacity(): number {
  const { rows, cols } = getMultiWindowGridConfig();
  return rows * cols;
}

// Candidate sessions: only connected SSH terminal tabs.
const candidates = computed<Tab[]>(() =>
  sessions.tabs.filter(
    (t) => t.type === "terminal" && t.status === "connected" && t.connType === "ssh",
  ),
);

// Keep selection in sync if tabs change while the picker is open.
// （旧版仅在挂载时以候选集初始化一次，之后不再跟随 tabs 变化）
const selected = ref<Set<string>>(new Set(candidates.value.map((t) => t.id)));
const panelRef = ref<HTMLElement | null>(null);
const previousFocus = ref<HTMLElement | null>(null);

function onKey(e: KeyboardEvent): void {
  if (e.key === "Escape") {
    if (e.defaultPrevented || isFocusInOverlayDialog()) return;
    e.preventDefault();
    e.stopPropagation();
    emit("close");
    return;
  }
  if (e.key !== "Tab") return;
  const controls = Array.from(
    panelRef.value?.querySelectorAll<HTMLElement>('button:not(:disabled), input:not(:disabled), [tabindex]:not([tabindex="-1"])') ?? [],
  ).filter((el) => el.getClientRects().length > 0);
  const first = controls[0];
  const last = controls[controls.length - 1];
  if (!first) return;
  if (e.shiftKey && document.activeElement === first) {
    e.preventDefault();
    last.focus();
  } else if (!e.shiftKey && document.activeElement === last) {
    e.preventDefault();
    first.focus();
  }
}
function onFocusOut(e: FocusEvent): void {
  if (!e.relatedTarget || (!panelRef.value?.contains(e.relatedTarget as Node) && !isFocusInOverlayDialog(e.relatedTarget))) {
    void nextTick(() => panelRef.value?.focus());
  }
}
onMounted(() => {
  previousFocus.value = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  document.addEventListener("keydown", onKey, true);
  void nextTick(() => panelRef.value?.focus());
});
onUnmounted(() => {
  document.removeEventListener("keydown", onKey, true);
  previousFocus.value?.focus({ preventScroll: true });
});

function toggle(id: string): void {
  const next = new Set(selected.value);
  if (next.has(id)) next.delete(id);
  else next.add(id);
  selected.value = next;
}

function toggleAll(): void {
  if (selected.value.size === candidates.value.length) {
    selected.value = new Set();
  } else {
    selected.value = new Set(candidates.value.map((t) => t.id));
  }
}

async function onConfirmClick(): Promise<void> {
  const ids = Array.from(selected.value);
  const cap = getMultiWindowCapacity();
  if (ids.length > cap) {
    const ok = await confirmDialog({
      title: "窗口数量超出网格容量",
      message: `当前网格最多展示 ${cap} 个窗口，你选了 ${ids.length} 个。多出的窗口会排在下方，需滚动查看。是否继续？`,
      type: "warning",
      confirmButtonText: "继续",
      cancelButtonText: "取消",
    });
    if (!ok) return;
  }
  emit("confirm", ids);
}
</script>

<template>
  <Teleport to="body">
  <div class="overlay">
    <div
      ref="panelRef"
      class="panel"
      role="dialog"
      aria-modal="true"
      aria-labelledby="multi-window-title"
      tabindex="-1"
      @click.stop
      @focusout="onFocusOut"
    >
      <!-- Header -->
      <div class="header">
        <div class="header-title" id="multi-window-title">
          <MyIcon class="header-icon" :size="16" name="Grid" aria-hidden="true" />
          多窗口会话选择
        </div>
        <div class="header-right">
          <span class="count-text">已选 {{ selected.size }} / {{ candidates.length }}</span>
          <MyButton variant="ghost" size="small" class="select-all-btn" @click="toggleAll">
            {{ selected.size === candidates.length ? "取消全选" : "全选" }}
          </MyButton>
        </div>
      </div>

      <!-- List -->
      <div class="list">
        <div v-if="candidates.length === 0" class="empty-state">
          没有已连接的 SSH 终端会话。
          <br />
          请先连接至少一个会话。
        </div>
        <template v-else>
          <div
            v-for="tab in candidates"
            :key="tab.id"
            class="row"
            :class="{ 'is-checked': selected.has(tab.id) }"
          >
            <MyCheckbox
              :model-value="selected.has(tab.id)"
              class="row-checkbox"
              bare
              :aria-label="`选择会话 ${tab.name}`"
              @update:model-value="toggle(tab.id)"
            />
            <span class="row-name" :title="tab.name">{{ tab.name }}</span>
          </div>
        </template>
      </div>

      <!-- Footer -->
      <div class="footer">
        <MyButton variant="secondary" @click="emit('close')">取消</MyButton>
        <MyButton variant="primary" :disabled="selected.size === 0" @click="onConfirmClick">
          开始多窗口
        </MyButton>
      </div>
    </div>
  </div>
  </Teleport>
</template>

<style scoped>
.overlay {
  position: fixed;
  inset: 0;
  background: var(--scrim);
  display: flex;
  align-items: center;
  justify-content: center;
  z-index: 10000;
  backdrop-filter: blur(2px);
  -webkit-backdrop-filter: blur(2px);
}

.panel {
  background: var(--glass-bg-popup);
  border: 1px solid var(--glass-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--glass-highlight), var(--shadow-lg);
  backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  -webkit-backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  width: min(480px, calc(100vw - 32px));
  max-height: min(70dvh, 640px);
  display: flex;
  flex-direction: column;
}

.panel:focus {
  outline: none;
}

.panel:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: 2px;
}

.header {
  padding: 16px;
  border-bottom: 1px solid var(--border-subtle);
  display: flex;
  align-items: center;
  justify-content: space-between;
}

.header-title {
  font-size: var(--fs-lg);
  font-weight: 600;
  color: var(--text-primary);
  display: flex;
  align-items: center;
  gap: 6px;
}

.header-title .header-icon {
  color: var(--text-secondary);
}

.header-right {
  display: flex;
  align-items: center;
  gap: 8px;
}

.count-text {
  font-size: var(--fs-xs);
  color: var(--text-tertiary);
}

.select-all-btn {
  flex-shrink: 0;
}

.list {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 4px;
}

.empty-state {
  padding: 32px 20px;
  text-align: center;
  color: var(--text-tertiary);
  font-size: var(--fs-sm);
  line-height: 1.6;
}

.row {
  display: flex;
  align-items: center;
  min-height: 40px;
  gap: 8px;
  padding: 8px 12px;
  border-radius: var(--radius-md);
  cursor: pointer;
  transition: background var(--duration-fast) var(--ease-in-out);
}

.row-checkbox {
  /* bare 只去掉字段说明，MyFieldShell 的满宽规则仍在；这里把宽度还给复选框本身。 */
  flex: 0 0 auto;
  width: auto;
}

.row:hover {
  background: var(--surface-translucent-hover);
}

.row.is-checked {
  background: var(--accent-primary-muted);
}

.row:focus-within {
  outline: 2px solid var(--accent);
  outline-offset: -2px;
}

.row-name {
  flex: 1;
  min-width: 0;
  font-size: var(--fs-sm);
  color: var(--text-primary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.footer {
  padding: 12px 16px;
  border-top: 1px solid var(--border-subtle);
  display: flex;
  justify-content: flex-end;
  gap: 10px;
  flex-shrink: 0;
}

</style>
