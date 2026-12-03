<!-- AI 供应商左列表 — 选择 / 双击重命名 / 启用开关（从旧 AiSection 拆出）。 -->
<script setup lang="ts">
import { ref } from "vue";
import { MyButton, MyInput, MyToggle, isImeKeyEvent } from "myui";
import type { AiModel } from "@/api";

defineOptions({ name: "AiSupplierList" });

defineProps<{
  suppliers: AiModel[];
  selectedId: number | null;
  loading: boolean;
}>();

const emit = defineEmits<{
  select: [id: number];
  create: [];
  toggle: [m: AiModel];
  rename: [m: AiModel, name: string];
}>();

// 供应商名双击进入内联重命名。
const renamingId = ref<number | null>(null);
const renameBuf = ref("");

function startRename(m: AiModel): void {
  renamingId.value = m.id;
  renameBuf.value = m.name;
}

async function onRenameBlur(m: AiModel): Promise<void> {
  if (renameBuf.value.trim() && renameBuf.value !== m.name) {
    emit("rename", m, renameBuf.value.trim());
  }
  renamingId.value = null;
}

function onRenameKeydown(e: KeyboardEvent): void {
  // 重命名输入框里按 Enter 确认候选词 ≠ 提交新名字；Escape 同理（组合期
  // 按 Esc 是取消候选词，不该顺带退出重命名）。
  if (isImeKeyEvent(e)) return;
  if (e.key === "Enter") (e.target as HTMLInputElement).blur();
  if (e.key === "Escape") renamingId.value = null;
}
</script>

<template>
  <div class="supplier-col">
    <MyButton variant="primary" class="new-supplier-btn" @click="emit('create')">
      <span class="plus">＋</span> 新建供应商
    </MyButton>
    <div class="supplier-list">
      <div
        v-for="m in suppliers"
        :key="m.id"
        class="supplier-item"
        :class="{ selected: selectedId === m.id }"
        @click="emit('select', m.id)"
        @dblclick.stop="startRename(m)"
      >
        <!-- 行 1：名称 + 启用/禁用开关 -->
        <div class="supplier-row">
          <span class="supplier-name" :class="{ selected: selectedId === m.id }">
            <MyInput
              v-if="renamingId === m.id"
              v-model="renameBuf"
              bare
              size="small"
              class="rename-input"
              autofocus
              @click.stop
              @blur="onRenameBlur(m)"
              @keydown="onRenameKeydown"
            />
            <template v-else>
              <span>{{ m.name }}</span>
              <span v-if="!m.isEnabled" class="disabled-badge">已禁用</span>
            </template>
          </span>
          <span class="supplier-toggle" @click.stop>
            <MyToggle
              :model-value="m.isEnabled"
              bare
              size="small"
              :label="`${m.isEnabled ? '禁用' : '启用'}供应商 ${m.name}`"
              :aria-label="`${m.isEnabled ? '禁用' : '启用'}供应商 ${m.name}`"
              :title="m.isEnabled ? '点击禁用' : '点击启用'"
              role="switch"
              @update:model-value="emit('toggle', m)"
            />
          </span>
        </div>
      </div>
      <div v-if="suppliers.length === 0 && !loading" class="supplier-empty">
        暂无供应商
      </div>
    </div>
  </div>
</template>

<style scoped>
.supplier-col {
  width: 240px;
  max-width: 100%;
  flex-shrink: 0;
  display: flex;
  flex-direction: column;
  gap: 8px;
  padding-right: 16px;
  border-right: 1px solid var(--border-subtle);
}

.new-supplier-btn {
  width: 100%;
}

.plus {
  font-size: var(--fs-md);
}

.supplier-list {
  flex: 1;
  overflow-y: auto;
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.supplier-item {
  padding: 8px 10px;
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-md);
  background: var(--bg-elevated);
  cursor: pointer;
}

.supplier-item:hover {
  border-color: var(--border-strong);
}

.supplier-item.selected {
  border-color: var(--accent);
  background: var(--accent-subtle);
}

.supplier-row {
  display: flex;
  align-items: center;
  gap: 6px;
}

.supplier-name {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  font-size: var(--fs-sm);
  font-weight: 400;
  color: var(--text-primary);
  text-overflow: ellipsis;
  white-space: nowrap;
}

.supplier-name.selected {
  font-weight: 600;
  color: var(--accent);
}

.disabled-badge {
  margin-left: 4px;
  font-size: var(--fs-xs);
  color: var(--text-tertiary);
}

.supplier-toggle {
  flex-shrink: 0;
  display: inline-flex;
  align-items: center;
}

.rename-input {
  width: 100%;
  min-width: 0;
}

.supplier-empty {
  padding: 20px;
  font-size: var(--fs-xs);
  color: var(--text-tertiary);
  text-align: center;
}
</style>
