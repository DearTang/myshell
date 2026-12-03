import { afterEach, describe, expect, it, vi } from "vitest";
import { createApp, defineComponent, h, nextTick } from "vue";
import { MyDialog } from "myui";
import MultiWindowPicker from "./MultiWindowPicker.vue";
import PasswordVerifyDialog from "./PasswordVerifyDialog.vue";
import SessionDropdownPanel from "./SessionDropdownPanel.vue";
import { i18n } from "@/i18n";
import { setupMyUII18n } from "myui";
import { sessions } from "@/store/sessions";
import type { Tab } from "@/api";

setupMyUII18n(i18n);
const cleanups: Array<() => void> = [];
afterEach(() => {
  for (const cleanup of cleanups.splice(0).reverse()) cleanup();
  document.body.innerHTML = "";
  sessions.tabs = [];
});

function mountComponent(component: Parameters<typeof h>[0], props: Record<string, unknown>): HTMLElement {
  const host = document.createElement("div");
  document.body.append(host);
  const app = createApp(defineComponent({
    setup: () => () => h(component, props),
  }));
  app.use(i18n);
  app.mount(host);
  cleanups.push(() => {
    app.unmount();
    host.remove();
  });
  return host;
}

async function mountPicker() {
  sessions.tabs = [{
    id: "t1", name: "终端一", type: "terminal", status: "connected", connType: "ssh", sessionId: "s1",
  } as unknown as Tab];
  const closed = vi.fn();
  mountComponent(MultiWindowPicker, { onClose: closed });
  await nextTick();
  await nextTick();
  return { closed };
}

async function mountVerify() {
  const closed = vi.fn();
  mountComponent(PasswordVerifyDialog, { onClose: closed });
  await nextTick();
  await nextTick();
  return { closed };
}

async function upperDialog(): Promise<HTMLElement> {
  const root = document.createElement("div");
  document.body.append(root);
  const app = createApp(defineComponent({
    setup: () => () => h(MyDialog, {
      modelValue: true,
      title: "上层确认",
      dismissable: true,
      confirmAutofocus: true,
    }, { default: () => h("button", { class: "upper-action" }, "继续") }),
  }));
  app.use(i18n);
  app.mount(root);
  cleanups.push(() => {
    app.unmount();
    root.remove();
  });
  await nextTick();
  await nextTick();
  const button = document.querySelector<HTMLElement>(".upper-action")!;
  expect(button).not.toBeNull();
  button.focus();
  return document.querySelector<HTMLElement>(".my-dialog")!;
}

describe("浮层 Escape 优先级", () => {
  it("多窗口确认框获得焦点时 Escape 不关闭选择器", async () => {
    const { closed } = await mountPicker();
    const upperDialogElement = await upperDialog();
    const upperButton = document.querySelector<HTMLElement>(".upper-action")!;
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    expect(closed).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(upperButton);
    expect(upperDialogElement.contains(document.activeElement)).toBe(true);
  });

  it("会话面板自身处理 Escape 时阻止事件继续传播", async () => {
    const closed = vi.fn();
    const propagated = vi.fn();
    document.addEventListener("keydown", propagated);
    cleanups.push(() => document.removeEventListener("keydown", propagated));
    mountComponent(SessionDropdownPanel, {
      title: "当前会话",
      iconName: "Document",
      rows: [],
      activeTabId: null,
      anchorRect: { right: 300, top: 50 },
      onSelect: vi.fn(),
      onClose: closed,
    });
    await nextTick();
    await nextTick();
    const event = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
    document.dispatchEvent(event);
    expect(closed).toHaveBeenCalledOnce();
    expect(event.defaultPrevented).toBe(true);
    expect(propagated).not.toHaveBeenCalled();
  });

  it("上层对话框获得焦点时 Escape 不关闭会话面板", async () => {
    const closed = vi.fn();
    mountComponent(SessionDropdownPanel, {
      title: "当前会话",
      iconName: "Document",
      rows: [],
      activeTabId: null,
      anchorRect: { right: 300, top: 50 },
      onSelect: vi.fn(),
      onClose: closed,
    });
    await nextTick();
    await nextTick();
    const upperDialogElement = await upperDialog();
    const upperButton = document.querySelector<HTMLElement>(".upper-action")!;
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    expect(closed).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(upperButton);
    expect(upperDialogElement.contains(document.activeElement)).toBe(true);
  });

  it("密码验证层处理 Escape 时阻止事件继续传播", async () => {
    const { closed } = await mountVerify();
    const event = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
    document.dispatchEvent(event);
    expect(closed).toHaveBeenCalledOnce();
    expect(event.defaultPrevented).toBe(true);
  });

  it("上层对话框获得焦点时 Escape 不关闭密码验证层", async () => {
    const { closed } = await mountVerify();
    const upperDialogElement = await upperDialog();
    const upperButton = document.querySelector<HTMLElement>(".upper-action")!;
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    expect(closed).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(upperButton);
    expect(upperDialogElement.contains(document.activeElement)).toBe(true);
  });
});
