// 命令面板：过滤、键盘导航与执行后关闭。用 createApp 直接挂载，
// 不引入额外测试库；Teleport 内容落在 document.body。
import { createApp, nextTick, type App } from "vue";
import { afterEach, describe, expect, it } from "vitest";
import { setupMyUII18n } from "myui";
import { i18n } from "@/i18n";
import CommandPalette from "./CommandPalette.vue";

setupMyUII18n(i18n);

let app: App | null = null;
let host: HTMLElement | null = null;

function mountPalette(run: (id: string) => void, closed: string[]): HTMLElement {
  host = document.createElement("div");
  document.body.appendChild(host);
  app = createApp(CommandPalette, {
    open: true,
    commands: [
      { id: "new-connection", label: "新建连接", run: () => run("new-connection") },
      { id: "settings", label: "打开设置", run: () => run("settings") },
    ],
    onClose: () => closed.push("close"),
  });
  // myui 的输入类组件走 vue-i18n，未装 i18n 实例会在 setup 阶段抛错。
  app.use(i18n);
  app.mount(host);
  return host;
}

afterEach(() => {
  app?.unmount();
  app = null;
  host?.remove();
  host = null;
  document.body.innerHTML = "";
});

function input(): HTMLInputElement {
  const el = document.querySelector<HTMLInputElement>(".palette input");
  if (!el) throw new Error("command palette input not found");
  return el;
}

describe("CommandPalette", () => {
  it("渲染全部命令", async () => {
    mountPalette(() => {}, []);
    await nextTick();
    expect(document.querySelectorAll(".palette-item")).toHaveLength(2);
  });

  it("输入过滤并回车执行当前项", async () => {
    const ran: string[] = [];
    const closed: string[] = [];
    mountPalette((id) => ran.push(id), closed);
    await nextTick();

    const el = input();
    el.value = "设置";
    el.dispatchEvent(new Event("input"));
    await nextTick();

    expect(document.querySelectorAll(".palette-item")).toHaveLength(1);

    el.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    await nextTick();

    expect(ran).toEqual(["settings"]);
    expect(closed).toEqual(["close"]);
  });

  it("方向键切换高亮项", async () => {
    mountPalette(() => {}, []);
    await nextTick();

    input().dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }));
    await nextTick();

    const active = document.querySelector(".palette-item.is-active");
    expect(active?.textContent).toContain("打开设置");
  });

  it("Esc 关闭面板", async () => {
    const closed: string[] = [];
    mountPalette(() => {}, closed);
    await nextTick();

    input().dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    await nextTick();

    expect(closed).toEqual(["close"]);
  });
});
