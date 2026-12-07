<!-- 命令面板：Ctrl+Shift+P 打开，列出壳层可执行动作，支持过滤与键盘导航。
     动作列表由 App.vue 注入（面板本身不认识任何业务 store）。 -->
<script setup lang="ts">
import { computed, nextTick, ref, watch } from "vue";
import { MyInput } from "myui";

interface PaletteCommand {
  id: string;
  label: string;
  hint?: string;
  run: () => void;
}

const props = defineProps<{
  open: boolean;
  commands: PaletteCommand[];
}>();

const emit = defineEmits<{ close: [] }>();

const query = ref("");
const activeIndex = ref(0);
const inputRef = ref<{ focus: () => void } | null>(null);

const filtered = computed<PaletteCommand[]>(() => {
  const q = query.value.trim().toLowerCase();
  if (!q) return props.commands;
  return props.commands.filter(
    (c) => c.label.toLowerCase().includes(q) || c.id.toLowerCase().includes(q),
  );
});

watch(
  () => props.open,
  (open) => {
    if (!open) {
      query.value = "";
      activeIndex.value = 0;
      return;
    }
    activeIndex.value = 0;
    void nextTick(() => inputRef.value?.focus());
  },
);

watch(filtered, () => {
  activeIndex.value = 0;
});

function run(cmd: PaletteCommand): void {
  emit("close");
  cmd.run();
}

function onKeydown(event: KeyboardEvent): void {
  if (event.key === "Escape") {
    event.preventDefault();
    emit("close");
    return;
  }
  if (event.key === "ArrowDown") {
    event.preventDefault();
    const n = filtered.value.length;
    if (n > 0) activeIndex.value = (activeIndex.value + 1) % n;
    return;
  }
  if (event.key === "ArrowUp") {
    event.preventDefault();
    const n = filtered.value.length;
    if (n > 0) activeIndex.value = (activeIndex.value - 1 + n) % n;
    return;
  }
  if (event.key === "Enter") {
    event.preventDefault();
    const cmd = filtered.value[activeIndex.value];
    if (cmd) run(cmd);
  }
}
</script>

<template>
  <Teleport to="body">
    <div v-if="open" class="palette-scrim" @click.self="emit('close')">
      <div class="palette" role="dialog" aria-modal="true" aria-label="命令面板">
        <MyInput
          ref="inputRef"
          v-model="query"
          placeholder="输入命令…"
          aria-label="搜索命令"
          @keydown="onKeydown"
        />
        <ul class="palette-list" role="listbox" aria-label="命令">
          <li
            v-for="(cmd, i) in filtered"
            :key="cmd.id"
            class="palette-item"
            :class="{ 'is-active': i === activeIndex }"
            role="option"
            :aria-selected="i === activeIndex"
            @click="run(cmd)"
            @mouseenter="activeIndex = i"
          >
            <span class="palette-label">{{ cmd.label }}</span>
            <kbd v-if="cmd.hint" class="palette-hint">{{ cmd.hint }}</kbd>
          </li>
          <li v-if="filtered.length === 0" class="palette-empty">没有匹配的命令</li>
        </ul>
      </div>
    </div>
  </Teleport>
</template>

<style scoped>
.palette-scrim {
  position: fixed;
  inset: 0;
  z-index: 9000;
  display: flex;
  justify-content: center;
  align-items: flex-start;
  padding-top: 14vh;
  background: var(--scrim, rgba(0, 0, 0, 0.45));
}

.palette {
  width: min(560px, calc(100vw - 48px));
  max-height: 60vh;
  display: flex;
  flex-direction: column;
  gap: 10px;
  padding: 14px;
  border: 1px solid var(--glass-border);
  border-radius: var(--radius-lg, 12px);
  background: var(--bg-elevated, #1c1c22);
  box-shadow: var(--shadow-lg, 0 18px 48px rgba(0, 0, 0, 0.4));
}

.palette-list {
  list-style: none;
  margin: 0;
  padding: 0;
  overflow-y: auto;
}

.palette-item {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 8px 10px;
  border-radius: var(--radius-sm, 6px);
  font-size: var(--fs-sm, 13px);
  color: var(--text-primary);
  cursor: pointer;
}

.palette-item.is-active {
  background: var(--accent-subtle, rgba(120, 160, 255, 0.16));
  color: var(--accent-primary);
}

.palette-hint {
  font-family: var(--font-mono, ui-monospace, monospace);
  font-size: var(--fs-2xs, 11px);
  color: var(--text-tertiary);
}

.palette-empty {
  padding: 12px 10px;
  color: var(--text-tertiary);
  font-size: var(--fs-sm, 13px);
}
</style>
