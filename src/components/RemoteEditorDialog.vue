<script setup lang="ts">
import { computed, nextTick, useTemplateRef } from "vue";
import { isImeKeyEvent, MyButton, MyDialog, MyIcon, confirmDialog } from "myui";
import {
  REMOTE_EDITOR_MAX_BYTES,
  useRemoteEditor,
  type RemoteEditorSource,
  type RemoteEditorTarget,
} from "@/composables/useRemoteEditor";

defineOptions({ name: "RemoteEditorDialog" });

const props = withDefaults(defineProps<{
  modelValue: boolean;
  sessionId: string;
  source: RemoteEditorSource;
  path: string;
  connectionName?: string;
  readonly?: boolean;
  maxBytes?: number;
  loadFile: (target: RemoteEditorTarget) => Promise<string>;
  saveFile: (target: RemoteEditorTarget, content: string) => Promise<void>;
  confirmDiscard?: () => Promise<boolean>;
  confirmOverwrite?: (target: RemoteEditorTarget) => Promise<boolean>;
}>(), {
  connectionName: "",
  readonly: false,
  maxBytes: REMOTE_EDITOR_MAX_BYTES,
});

const emit = defineEmits<{
  close: [];
  saved: [target: RemoteEditorTarget];
}>();

const editor = useRemoteEditor({
  get modelValue() { return props.modelValue; },
  get sessionId() { return props.sessionId; },
  get source() { return props.source; },
  get path() { return props.path; },
  get maxBytes() { return props.maxBytes; },
  loadFile: (target) => props.loadFile(target),
  saveFile: (target, content) => props.saveFile(target, content),
  confirmDiscard: async () => props.confirmDiscard
    ? props.confirmDiscard()
    : confirmDialog({ title: "放弃未保存的修改？", message: "当前修改尚未保存，关闭后将丢失。", type: "warning" }),
  onClose: () => emit("close"),
});

const textarea = useTemplateRef<HTMLTextAreaElement>("textarea");
const editable = computed(() => !props.readonly && !editor.oversized.value && !editor.loadError.value);
const {
  content, target, loading, saving, loadError, saveError, saveAsOpen, saveAsPath,
  opened, dirty, oversized, startSaveAs,
} = editor;
const requestClose = editor.requestClose;

async function save(): Promise<void> {
  if (!editable.value || await editor.save()) emit("saved", target.value);
}

async function saveAs(): Promise<void> {
  const destination = saveAsPath.value.trim();
  if (!destination || destination === target.value.path) {
    saveAsOpen.value = false;
    return;
  }
  const nextTarget = { ...target.value, path: destination };
  if (props.confirmOverwrite && !(await props.confirmOverwrite(nextTarget))) return;
  if (await editor.save(destination)) emit("saved", nextTarget);
}

async function reload(): Promise<void> {
  await editor.load();
  await nextTick();
  textarea.value?.focus();
}

async function onKeydown(event: KeyboardEvent): Promise<void> {
  if (isImeKeyEvent(event) || event.isComposing) return;
  if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "s") {
    event.preventDefault();
    await save();
  }
}
</script>

<template>
  <MyDialog
    :model-value="modelValue"
    :title="readonly ? '只读预览' : '编辑远端文件'"
    size="xl"
    dismissable
    draggable
    fullscreenable
    :close-on-click-modal="false"
    body-scroll
    :body-max-height="'min(65vh, 640px)'"
    body-class="remote-editor-body"
    footer-class="remote-editor-footer"
    @cancel="requestClose"
  >
    <div class="remote-editor">
      <div class="file-meta">
        <MyIcon :size="15" name="Document" />
        <strong class="file-path" :title="path">{{ path }}</strong>
        <span class="session-label">{{ connectionName || sessionId }} · {{ source.toUpperCase() }}</span>
        <span v-if="dirty" class="dirty-mark">未保存</span>
      </div>

      <div v-if="loadError" class="editor-error" role="alert">{{ loadError }}</div>
      <div v-if="saveError" class="editor-error" role="alert">{{ saveError }}</div>
      <div v-if="saveAsOpen" class="save-as-bar">
        <input
          v-model="saveAsPath"
          class="path-input"
          aria-label="另存为远端路径"
          @keydown.enter.prevent="saveAs"
        />
        <MyButton size="small" :loading="saving" @click="saveAs">保存到新路径</MyButton>
        <MyButton size="small" variant="ghost" @click="saveAsOpen = false">取消</MyButton>
      </div>
      <textarea
        ref="textarea"
        :value="content"
        class="editor-textarea"
        :readonly="!editable"
        :disabled="loading"
        :aria-label="`远端文件内容：${path}`"
        spellcheck="false"
        wrap="off"
        @input="content = ($event.target as HTMLTextAreaElement).value"
        @keydown="onKeydown"
      />
    </div>

    <template #footer>
      <div class="editor-actions">
        <MyButton variant="ghost" :disabled="loading || saving || !opened" @click="reload">重新加载</MyButton>
        <MyButton v-if="!readonly" variant="ghost" :disabled="!editable || saving" @click="startSaveAs">另存为</MyButton>
        <span class="action-spacer" />
        <MyButton :disabled="saving" @click="requestClose">关闭</MyButton>
        <MyButton v-if="!readonly" variant="primary" :disabled="!editable || !dirty" :loading="saving" @click="save">保存</MyButton>
      </div>
    </template>
  </MyDialog>
</template>

<style scoped>
.remote-editor { display: flex; flex-direction: column; gap: 10px; min-width: 0; }
.file-meta { display: flex; align-items: center; gap: 8px; min-width: 0; color: var(--text-secondary, #9aa0a6); font-size: 12px; }
.file-path { overflow: hidden; color: var(--text-primary, #ddd); font-family: ui-monospace, SFMono-Regular, Consolas, monospace; text-overflow: ellipsis; white-space: nowrap; }
.session-label { flex: none; }
.dirty-mark { color: var(--accent-primary, #6ea8fe); }
.editor-error { padding: 8px 10px; border-radius: 6px; color: #f5222d; background: rgba(245, 34, 45, .1); font-size: 13px; }
.save-as-bar { display: flex; gap: 8px; }
.path-input { flex: 1; min-width: 0; padding: 6px 9px; border: 1px solid var(--border-color, #444); border-radius: 6px; color: inherit; background: var(--bg-input, #222); font-family: ui-monospace, SFMono-Regular, Consolas, monospace; }
.editor-textarea { width: 100%; min-height: 48vh; resize: vertical; padding: 12px; border: 1px solid var(--border-color, #444); border-radius: 8px; outline: none; color: var(--text-primary, #ddd); background: var(--bg-input, #1e1e1e); font: 13px/1.6 ui-monospace, SFMono-Regular, Consolas, "Microsoft YaHei", monospace; tab-size: 4; white-space: pre; }
.editor-textarea:focus { border-color: var(--accent-primary, #6ea8fe); }
.editor-actions { display: flex; align-items: center; gap: 8px; width: 100%; }
.action-spacer { flex: 1; }
</style>
