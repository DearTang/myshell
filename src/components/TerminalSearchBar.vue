// 终端内搜索条（Ctrl+F）。纯展示：搜索状态与 SearchAddon 的交互在
// useTerminalSearch，本组件只负责输入框、按钮与样式。
<script setup lang="ts">
import { nextTick, onMounted, ref } from "vue";
import { MyIconButton, MyInput } from "myui";

defineProps<{
  query: string;
  miss: boolean;
}>();

const emit = defineEmits<{
  "update:query": [value: string];
  step: [direction: 1 | -1];
  close: [];
}>();

const inputRef = ref<{ focus: () => void } | null>(null);

onMounted(() => {
  void nextTick(() => inputRef.value?.focus());
});

function onKeydown(event: KeyboardEvent): void {
  if (event.key === "Enter") {
    event.preventDefault();
    emit("step", event.shiftKey ? -1 : 1);
  }
}
</script>

<template>
  <div class="terminal-search" role="search" @keydown.esc.stop.prevent="emit('close')">
    <MyInput
      ref="inputRef"
      :model-value="query"
      size="small"
      bare
      class="search-input"
      placeholder="在终端中查找"
      aria-label="在终端中查找"
      @update:model-value="(value: string | number | boolean) => { emit('update:query', String(value)); emit('step', 1); }"
      @keydown="onKeydown"
    />
    <span v-if="miss" class="search-miss" role="status" aria-live="polite">无结果</span>
    <MyIconButton label="上一个匹配" title="上一个匹配 (Shift+Enter)" name="ArrowUp" size="14" @click="emit('step', -1)" />
    <MyIconButton label="下一个匹配" title="下一个匹配 (Enter)" name="ArrowDown" size="14" @click="emit('step', 1)" />
    <MyIconButton label="关闭搜索" title="关闭 (Esc)" name="Close" size="14" @click="emit('close')" />
  </div>
</template>

<style scoped>
.terminal-search {
  position: absolute;
  top: 6px;
  right: 6px;
  z-index: 40;
  display: flex;
  align-items: center;
  gap: 4px;
  padding: 4px 6px;
  border-radius: var(--radius-md);
  background: var(--glass-bg-popup);
  border: 1px solid var(--glass-border);
  box-shadow: var(--shadow-md);
  backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  -webkit-backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
}

.search-input {
  width: 180px;
}

.search-miss {
  padding: 0 4px;
  font-size: var(--fs-2xs);
  color: var(--warning);
  white-space: nowrap;
}
</style>
