import { afterEach, describe, expect, it, vi } from "vitest";
import { createApp, defineComponent, h, nextTick } from "vue";
import type { App } from "vue";
import type * as MyUI from "myui";
import { confirmDialog, setupMyUII18n } from "myui";
import { i18n } from "@/i18n";
import MacroRecorder from "./MacroRecorder.vue";
import { useTerminalMacro } from "@/composables/useTerminalMacro";

setupMyUII18n(i18n);

vi.mock("myui", async (importOriginal) => {
  const actual = await importOriginal<typeof MyUI>();
  return { ...actual, confirmDialog: vi.fn(async () => true) };
});

let app: App | undefined;
let host: HTMLDivElement | undefined;

async function mount(send = vi.fn(async () => {})) {
  let macro!: ReturnType<typeof useTerminalMacro>;
  const played = vi.fn();
  host = document.createElement("div");
  document.body.append(host);
  app = createApp(defineComponent({
    setup() {
      macro = useTerminalMacro({ createId: () => "saved-macro", send });
      return () => h(MacroRecorder, { macro, onPlay: (item: { id: string }) => {
        played(item);
        void macro.play(item.id);
      } });
    },
  }));
  app.use(i18n);
  app.mount(host);
  await nextTick();
  await nextTick();
  return { macro, played, findButton: (text: string) => Array.from(document.querySelectorAll("button"))
    .find((button) => button.getAttribute("aria-label") === text || button.textContent?.trim() === text) as HTMLButtonElement | undefined };
}

afterEach(() => {
  app?.unmount();
  host?.remove();
  app = undefined;
  host = undefined;
  localStorage.clear();
});

describe("MacroRecorder", () => {
  it("录制后停止命名保存，并在确认后发出回放请求", async () => {
    const send = vi.fn(async () => {});
    const { macro, played, findButton } = await mount(send);
    findButton("终端宏")!.click();
    await nextTick();
    findButton("开始录制")!.click();
    await nextTick();
    macro.input("systemctl status api\r");
    macro.input("uptime\r");
    findButton("停止并命名")!.click();
    await nextTick();
    await nextTick();
    const input = document.querySelector<HTMLInputElement>('input[maxlength="80"]')!;
    input.value = "服务巡检";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await nextTick();
    expect(findButton("保存")!.disabled).toBe(false);
    findButton("保存")!.click();
    await nextTick();
    await nextTick();
    expect(macro.macros.value).toEqual([{ id: "saved-macro", name: "服务巡检", steps: ["systemctl status api", "uptime"] }]);
    expect(document.body.textContent).toContain("服务巡检");
    findButton("回放")!.click();
    await nextTick();
    await nextTick();
    expect(confirmDialog).toHaveBeenCalledWith(expect.objectContaining({ title: "回放宏「服务巡检」？" }));
    expect(played).toHaveBeenCalledWith({ id: "saved-macro", name: "服务巡检", steps: ["systemctl status api", "uptime"] });
    expect(send.mock.calls).toEqual([["systemctl status api\r"], ["uptime\r"]]);
    await vi.waitFor(() => expect(macro.playing.value).toBe(false));
    expect(document.body.textContent).toContain("已回放「服务巡检」（2 步）");
  });

  it("上限和空录制不会显示可用的保存成功状态", async () => {
    const { macro, findButton } = await mount();
    findButton("终端宏")!.click();
    await nextTick();
    findButton("开始录制")!.click();
    await nextTick();
    findButton("停止并命名")!.click();
    await nextTick();
    const input = document.querySelector<HTMLInputElement>('input[maxlength="80"]')!;
    input.value = "空宏";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await nextTick();
    expect(findButton("保存")!.disabled).toBe(false);
    findButton("保存")!.click();
    await nextTick();
    await nextTick();
    expect(macro.macros.value).toEqual([]);
    expect(document.body.textContent).toContain("没有可保存的命令");
  });
});
