import { computed, onBeforeUnmount, shallowRef, watch } from "vue";

export const REMOTE_EDITOR_MAX_BYTES = 2 * 1024 * 1024;

export type RemoteEditorSource = "ssh" | "ftp";

export interface RemoteEditorTarget {
  sessionId: string;
  source: RemoteEditorSource;
  path: string;
}

export interface RemoteEditorOptions {
  modelValue: boolean;
  sessionId: string;
  source: RemoteEditorSource;
  path: string;
  maxBytes?: number;
  loadFile: (target: RemoteEditorTarget) => Promise<string>;
  saveFile: (target: RemoteEditorTarget, content: string) => Promise<void>;
  /** Return true to allow discarding edits / overwriting a destination. */
  confirmDiscard?: () => Promise<boolean>;
  onClose: () => void;
}

export function useRemoteEditor(options: RemoteEditorOptions) {
  const content = shallowRef("");
  const savedContent = shallowRef("");
  const activeTarget = shallowRef<RemoteEditorTarget | null>(null);
  const loading = shallowRef(false);
  const saving = shallowRef(false);
  const loadError = shallowRef("");
  const saveError = shallowRef("");
  const saveAsOpen = shallowRef(false);
  const saveAsPath = shallowRef("");
  const opened = shallowRef(false);
  const maxBytes = options.maxBytes ?? REMOTE_EDITOR_MAX_BYTES;
  let revision = 0;

  const dirty = computed(() => opened.value && content.value !== savedContent.value);
  const oversized = computed(() => new TextEncoder().encode(content.value).byteLength > maxBytes);
  const target = computed<RemoteEditorTarget>(() => ({
    sessionId: options.sessionId,
    source: options.source,
    path: activeTarget.value?.path ?? options.path,
  }));

  async function mayDiscard(): Promise<boolean> {
    if (!dirty.value) return true;
    return options.confirmDiscard ? options.confirmDiscard() : false;
  }

  async function load(): Promise<void> {
    if (!options.modelValue || saving.value) return;
    if (!(await mayDiscard())) return;
    const current = ++revision;
    opened.value = true;
    activeTarget.value = { sessionId: options.sessionId, source: options.source, path: options.path };
    loading.value = true;
    loadError.value = "";
    saveError.value = "";
    saveAsOpen.value = false;
    saveAsPath.value = "";
    content.value = "";
    savedContent.value = "";
    try {
      const text = await options.loadFile(activeTarget.value);
      if (current !== revision) return;
      content.value = text;
      savedContent.value = text;
      if (new TextEncoder().encode(text).byteLength > maxBytes) {
        loadError.value = `文件超过 ${Math.round(maxBytes / 1024)} KiB 上限，请下载后编辑。`;
      }
    } catch (error) {
      if (current === revision) loadError.value = `读取失败：${String(error)}`;
    } finally {
      if (current === revision) loading.value = false;
    }
  }

  async function save(path?: string): Promise<boolean> {
    if (saving.value || loading.value || oversized.value || !opened.value) return false;
    const destination = (path ?? target.value.path).trim();
    if (!destination) {
      saveError.value = "另存为路径不能为空。";
      return false;
    }
    if (!path && !dirty.value) return true;
    const current = ++revision;
    const snapshot = content.value;
    saving.value = true;
    saveError.value = "";
    try {
      await options.saveFile({ ...target.value, path: destination }, snapshot);
      if (current !== revision) return false;
      activeTarget.value = { ...target.value, path: destination };
      savedContent.value = snapshot;
      saveAsOpen.value = false;
      return true;
    } catch (error) {
      if (current === revision) saveError.value = `保存失败：${String(error)}`;
      return false;
    } finally {
      if (current === revision) saving.value = false;
    }
  }

  async function close(): Promise<boolean> {
    if (saving.value || !(await mayDiscard())) return false;
    revision++;
    opened.value = false;
    loading.value = false;
    saving.value = false;
    content.value = "";
    savedContent.value = "";
    loadError.value = "";
    saveError.value = "";
    saveAsOpen.value = false;
    activeTarget.value = null;
    return true;
  }

  async function requestClose(): Promise<void> {
    if (await close()) options.onClose();
  }

  function startSaveAs(): void {
    saveAsPath.value = target.value.path;
    saveAsOpen.value = true;
  }

  watch(() => options.modelValue, (open) => { if (open) void load(); }, { immediate: true });
  watch(() => [options.sessionId, options.source, options.path] as const, () => {
    if (options.modelValue) void load();
  });
  onBeforeUnmount(() => { revision++; });

  return {
    content, activeTarget, target, loading, saving, loadError, saveError, saveAsOpen,
    saveAsPath, opened, dirty, oversized, load, save, close, requestClose, startSaveAs,
  };
}
