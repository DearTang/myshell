import { afterEach, describe, expect, it, vi } from "vitest";
import { createApp, defineComponent, h, nextTick, reactive, type App } from "vue";
import { REMOTE_EDITOR_MAX_BYTES, useRemoteEditor, type RemoteEditorOptions } from "./useRemoteEditor";

interface EditorState {
  content: { value: string };
  dirty: { value: boolean };
  oversized: { value: boolean };
  loadError: { value: string };
  saveError: { value: string };
  loading: { value: boolean };
  saving: { value: boolean };
  opened: { value: boolean };
  target: { value: { sessionId: string; source: string; path: string } };
  save(path?: string): Promise<boolean>;
  requestClose(): Promise<void>;
}

let app: App | undefined;
let host: HTMLDivElement | undefined;

function mount(overrides: Partial<RemoteEditorOptions> = {}): { options: RemoteEditorOptions; editor: EditorState } {
  const options = reactive<RemoteEditorOptions>({
    modelValue: true,
    sessionId: "session-1",
    source: "ssh",
    path: "/tmp/配置.txt",
    loadFile: vi.fn(async () => "原始内容"),
    saveFile: vi.fn(async () => {}),
    onClose: vi.fn(),
    ...overrides,
  });
  let editor!: EditorState;
  host = document.createElement("div");
  document.body.append(host);
  app = createApp(defineComponent({
    setup() {
      editor = useRemoteEditor(options);
      return () => h("div");
    },
  }));
  app.mount(host);
  return { options, editor };
}

async function settle(): Promise<void> {
  await nextTick();
  await Promise.resolve();
  await nextTick();
}

afterEach(() => {
  app?.unmount();
  host?.remove();
  app = undefined;
  host = undefined;
});

describe("useRemoteEditor", () => {
  it("加载后编辑变脏，保存后清除未保存标记", async () => {
    const saveFile = vi.fn(async () => {});
    const { editor, options } = mount({ saveFile });
    await settle();
    expect(editor.content.value).toBe("原始内容");
    expect(editor.dirty.value).toBe(false);

    editor.content.value = "修改后的中文\n第二行";
    expect(editor.dirty.value).toBe(true);
    expect(await editor.save()).toBe(true);
    expect(saveFile).toHaveBeenCalledWith(
      { sessionId: "session-1", source: "ssh", path: "/tmp/配置.txt" },
      "修改后的中文\n第二行",
    );
    expect(editor.dirty.value).toBe(false);
    options.modelValue = false;
  });

  it("保存期间的后续输入保持未保存状态", async () => {
    let finishSave!: () => void;
    const saveFile = vi.fn(() => new Promise<void>((resolve) => { finishSave = resolve; }));
    const { editor } = mount({ saveFile });
    await settle();
    editor.content.value = "保存时的内容";
    const pending = editor.save();
    editor.content.value = "保存期间新增的内容";
    finishSave();
    expect(await pending).toBe(true);
    expect(saveFile).toHaveBeenCalledWith(
      { sessionId: "session-1", source: "ssh", path: "/tmp/配置.txt" },
      "保存时的内容",
    );
    expect(editor.content.value).toBe("保存期间新增的内容");
    expect(editor.dirty.value).toBe(true);
  });

  it("未保存关闭被拦截，确认后才关闭并通知父级", async () => {
    const confirmDiscard = vi.fn(async () => false);
    const onClose = vi.fn();
    const { editor } = mount({ confirmDiscard, onClose });
    await settle();
    editor.content.value = "有修改";
    await editor.requestClose();
    expect(confirmDiscard).toHaveBeenCalledOnce();
    expect(onClose).not.toHaveBeenCalled();
    expect(editor.opened.value).toBe(true);

    confirmDiscard.mockResolvedValue(true);
    await editor.requestClose();
    expect(onClose).toHaveBeenCalledOnce();
    expect(editor.opened.value).toBe(false);
  });

  it("按 UTF-8 字节执行 2 MiB 上限，超限只读且不能保存", async () => {
    expect(REMOTE_EDITOR_MAX_BYTES).toBe(2 * 1024 * 1024);
    const saveFile = vi.fn(async () => {});
    const { editor } = mount({ loadFile: async () => "中".repeat(700000), saveFile });
    await settle();
    expect(editor.oversized.value).toBe(true);
    expect(editor.loadError.value).toContain("超过 2048 KiB");
    expect(await editor.save()).toBe(false);
    expect(saveFile).not.toHaveBeenCalled();
  });

  it("写失败保留修改并展示错误，重试成功后清除", async () => {
    const saveFile = vi.fn()
      .mockRejectedValueOnce(new Error("permission denied"))
      .mockResolvedValueOnce(undefined);
    const { editor } = mount({ saveFile });
    await settle();
    editor.content.value = "待保存";
    expect(await editor.save()).toBe(false);
    expect(editor.saveError.value).toContain("保存失败");
    expect(editor.saveError.value).toContain("permission denied");
    expect(editor.dirty.value).toBe(true);
    expect(editor.saving.value).toBe(false);
    expect(editor.content.value).toBe("待保存");

    expect(await editor.save()).toBe(true);
    expect(editor.saveError.value).toBe("");
    expect(editor.dirty.value).toBe(false);
  });

  it("另存为新路径后切换当前目标", async () => {
    const saveFile = vi.fn(async () => {});
    const { editor } = mount({ saveFile });
    await settle();
    editor.content.value = "副本";
    expect(await editor.save("/tmp/copy.txt")).toBe(true);
    expect(saveFile).toHaveBeenCalledWith(
      { sessionId: "session-1", source: "ssh", path: "/tmp/copy.txt" }, "副本",
    );
    expect(editor.target.value.path).toBe("/tmp/copy.txt");
  });

  it("读取失败不会显示可编辑空文件", async () => {
    const { editor } = mount({ loadFile: async () => { throw new Error("session closed"); } });
    await settle();
    expect(editor.loadError.value).toContain("session closed");
    expect(editor.loading.value).toBe(false);
  });
});
