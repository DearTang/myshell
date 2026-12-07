<script setup lang="ts">
import { nextTick, ref, useTemplateRef } from "vue";
import { isImeKeyEvent, MyButton, MyDialog, MyIconButton, MyInput, confirmDialog } from "myui";
import {
  TERMINAL_MACRO_LIMIT,
  TERMINAL_MACRO_STEP_LIMIT,
  type TerminalMacro,
  type TerminalMacroState,
} from "@/composables/useTerminalMacro";

defineOptions({ name: "MacroRecorder" });

const props = defineProps<{
  macro: TerminalMacroState;
  disabled?: boolean;
}>();

const emit = defineEmits<{
  /** 回放前按多行粘贴的同一规则确认，确认后才开始发送。 */
  play: [macro: TerminalMacro];
}>();

const open = ref(false);
const naming = ref(false);
const name = ref("");
const inputRef = useTemplateRef<InstanceType<typeof MyInput>>("inputRef");
const panelRef = ref<HTMLElement | null>(null);

async function beginRecording(): Promise<void> {
  if (props.disabled || props.macro.playing.value) return;
  if (props.macro.recording.value) {
    naming.value = true;
    await nextTick();
    focusName();
    return;
  }
  if (props.macro.atLimit.value) {
    props.macro.start();
    return;
  }
  props.macro.start();
  open.value = true;
}

function focusName(): void {
  const el = inputRef.value?.$el as HTMLElement | undefined;
  el?.querySelector("input")?.focus();
}

async function save(): Promise<void> {
  if (!name.value.trim() || await saveAndClose()) naming.value = false;
}

async function saveAndClose(): Promise<boolean> {
  const saved = props.macro.save(name.value);
  if (!saved) return false;
  open.value = true;
  return true;
}

async function discard(): Promise<void> {
  if (await confirmDialog({
    title: "放弃这次录制？",
    message: "已录制的命令不会保存。",
    type: "warning",
  })) {
    props.macro.stop();
    naming.value = false;
    open.value = true;
  }
}

async function requestClose(): Promise<void> {
  if (!props.macro.recording.value) {
    open.value = false;
    return;
  }
  await save();
}

async function requestPlay(macro: TerminalMacro): Promise<void> {
  const lines = macro.steps.join("\n");
  const ok = await confirmDialog({
    title: `回放宏「${macro.name}」？`,
    message: `将按顺序执行 ${macro.steps.length} 条命令：${lines.slice(0, 240)}${lines.length > 240 ? " …" : ""}`,
    type: "warning",
  });
  if (ok) emit("play", macro);
}

function onKeydown(event: KeyboardEvent): void {
  if (event.key !== "Escape" || event.defaultPrevented || isImeKeyEvent(event)) return;
  event.preventDefault();
  event.stopPropagation();
  if (naming.value) {
    naming.value = false;
    open.value = true;
  } else {
    void requestClose();
  }
}
</script>

<template>
  <MyIconButton
    label="终端宏"
    title="终端宏"
    name="Video"
    size="14"
    :class="{ 'is-recording': macro.recording.value }"
    :active="Boolean(macro.recording.value)"
    :disabled="disabled"
    @click="open = true"
  />

  <MyDialog
    :model-value="open"
    title="终端宏"
    size="md"
    dismissable
    :close-on-click-modal="false"
    @cancel="requestClose"
  >
    <div ref="panelRef" class="macro-panel" @keydown="onKeydown">
      <div class="macro-heading">
        <div>
          <div class="macro-title">录制命令，按需回放</div>
          <p class="macro-hint">只录制你在终端里输入的命令；遇到密码或隐藏输入会立即停止且不保存。</p>
        </div>
        <span class="macro-count">{{ macro.macros.value.length }} / {{ TERMINAL_MACRO_LIMIT }}</span>
      </div>

      <div class="macro-recorder" :class="{ 'is-active': macro.recording.value }">
        <div class="macro-status" role="status" aria-live="polite">
          <span class="macro-dot" aria-hidden="true"></span>
          <span v-if="macro.playing.value">正在回放…</span>
          <span v-else-if="macro.recording.value">正在录制 · {{ macro.count.value }} / {{ TERMINAL_MACRO_STEP_LIMIT }} 步</span>
          <span v-else>未在录制</span>
          <MyButton
            v-if="macro.playing.value"
            variant="ghost"
            size="small"
            @click="macro.cancelPlayback()"
          >停止回放</MyButton>
          <MyButton
            v-else
            :variant="macro.recording.value ? 'primary' : 'secondary'"
            size="small"
            :disabled="disabled || (!macro.recording.value && macro.atLimit.value)"
            @click="beginRecording"
          >{{ macro.recording.value ? "停止并命名" : "开始录制" }}</MyButton>
        </div>
        <ol v-if="macro.draftSteps.value.length" class="macro-steps" aria-label="本次录制的命令">
          <li v-for="(step, index) in macro.draftSteps.value" :key="index">
            <span class="macro-step-index">{{ index + 1 }}</span>
            <code>{{ step }}</code>
          </li>
        </ol>
      </div>

      <p v-if="macro.notice.value" class="macro-notice" role="status" aria-live="polite">
        {{ macro.notice.value }}
      </p>

      <div class="macro-list-heading">
        <span>已保存</span>
        <span class="macro-muted">回放前会先确认</span>
      </div>
      <p v-if="!macro.macros.value.length" class="macro-empty">还没有宏。开始录制后，在终端输入命令并按回车。</p>
      <ul v-else class="macro-list" aria-label="已保存的终端宏">
        <li v-for="item in macro.macros.value" :key="item.id" class="macro-item">
          <div class="macro-item-copy">
            <div class="macro-item-name">{{ item.name }}</div>
            <div class="macro-item-detail">{{ item.steps.length }} 步 · {{ item.steps[0] }}</div>
          </div>
          <div class="macro-item-actions">
            <MyButton
              variant="secondary"
              size="small"
              :disabled="!macro.canPlay.value || disabled"
              @click="requestPlay(item)"
            >回放</MyButton>
            <MyIconButton
              label="删除宏"
              :title="`删除宏「${item.name}」`"
              name="Delete"
              size="14"
              :disabled="!macro.canPlay.value"
              @click="macro.remove(item.id)"
            />
          </div>
        </li>
      </ul>
    </div>
  </MyDialog>

  <MyDialog
    :model-value="naming"
    title="保存终端宏"
    size="sm"
    dismissable
    :close-on-click-modal="false"
    @cancel="naming = false"
  >
    <form class="macro-name-form" @submit.prevent="save">
      <MyInput
        ref="inputRef"
        v-model="name"
        label="宏名称"
        :maxlength="80"
        placeholder="例如：查看服务状态"
        @keydown.enter.prevent="save"
      />
      <div class="macro-name-actions">
        <MyButton variant="ghost" size="small" @click="discard">放弃录制</MyButton>
        <MyButton variant="primary" size="small" :disabled="!name.trim()" @click="save">保存</MyButton>
      </div>
    </form>
  </MyDialog>
</template>

<style scoped>
.macro-heading,
.macro-recorder,
.macro-status,
.macro-list-heading,
.macro-item,
.macro-item-actions,
.macro-name-actions {
  display: flex;
  align-items: center;
}

.macro-heading,
.macro-status,
.macro-item,
.macro-list-heading,
.macro-name-actions {
  justify-content: space-between;
}

.macro-heading,
.macro-status,
.macro-item,
.macro-list-heading {
  gap: 12px;
}

.macro-title,
.macro-item-name {
  color: var(--text-primary);
  font-weight: 600;
}

.macro-hint,
.macro-empty,
.macro-muted {
  color: var(--text-secondary);
  font-size: var(--fs-xs);
}

.macro-hint {
  margin: 6px 0 0;
  line-height: 1.6;
}

.macro-count {
  flex-shrink: 0;
  color: var(--text-tertiary);
  font-size: var(--fs-xs);
}

.macro-recorder {
  align-items: stretch;
  flex-direction: column;
  margin-top: 14px;
  padding: 12px;
  border: 1px solid var(--border-default);
  border-radius: var(--radius-md);
  background: var(--bg-surface);
}

.macro-recorder.is-active {
  border-color: var(--danger);
}

.macro-dot {
  width: 8px;
  height: 8px;
  flex-shrink: 0;
  border-radius: 50%;
  background: var(--text-tertiary);
}

.is-active .macro-dot {
  background: var(--danger);
}

.macro-status > span:nth-child(2) {
  flex: 1;
  color: var(--text-primary);
  font-size: var(--fs-xs);
}

.macro-steps,
.macro-list {
  list-style: none;
  margin: 0;
  padding: 0;
}

.macro-steps {
  max-height: 180px;
  overflow: auto;
  border-top: 1px solid var(--border-default);
}

.macro-steps li {
  display: flex;
  gap: 8px;
  padding: 6px 0;
  border-bottom: 1px solid var(--border-default);
}

.macro-steps li:last-child {
  border-bottom: 0;
}

.macro-step-index {
  min-width: 18px;
  color: var(--text-tertiary);
  font-size: var(--fs-2xs);
}

.macro-steps code,
.macro-item-detail {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-family: "Cascadia Code", Consolas, monospace;
  font-size: var(--fs-xs);
}

.macro-notice {
  margin: 10px 0 0;
  color: var(--text-secondary);
  font-size: var(--fs-xs);
  line-height: 1.6;
}

.macro-list-heading {
  margin-top: 16px;
  color: var(--text-primary);
  font-size: var(--fs-xs);
}

.macro-empty {
  padding: 18px 0;
  text-align: center;
}

.macro-list {
  max-height: min(42vh, 360px);
  overflow: auto;
}

.macro-item {
  padding: 10px 0;
  border-bottom: 1px solid var(--border-default);
}

.macro-item:last-child {
  border-bottom: 0;
}

.macro-item-copy {
  min-width: 0;
  flex: 1;
}

.macro-item-name {
  font-size: var(--fs-sm);
}

.macro-item-detail {
  margin-top: 3px;
  color: var(--text-secondary);
}

.macro-item-actions {
  flex-shrink: 0;
  gap: 4px;
}

.macro-name-form {
  display: flex;
  flex-direction: column;
  gap: 16px;
}

.macro-name-actions {
  gap: 8px;
}

.is-recording {
  color: var(--danger);
}

@media (max-width: 560px) {
  .macro-item {
    align-items: flex-start;
    flex-direction: column;
  }
}
</style>
