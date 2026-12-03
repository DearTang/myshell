import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createApp, defineComponent, h, nextTick } from "vue";
import { useConnectionDrag, type UseConnectionDrag } from "./useConnectionDrag";
import type { ConnectionConfig } from "@/api";

const cleanups: Array<() => void> = [];
const moveConnection = vi.hoisted(() => vi.fn());
const elementFromPoint = vi.hoisted(() => vi.fn());
const dragCleanups: Array<() => void> = [];
vi.mock("@/api", () => ({ moveConnection }));

const conn = {
  id: "c1",
  name: "测试连接",
  host: "example.test",
  port: 22,
  conn_type: "ssh",
  group_path: "/来源",
} as ConnectionConfig;

function pointer(type: string, pointerId: number, x: number, y: number): PointerEvent {
  const event = new MouseEvent(type, { bubbles: true, cancelable: true, clientX: x, clientY: y }) as PointerEvent;
  Object.defineProperty(event, "pointerId", { value: pointerId });
  return event;
}

function setupDrag(holdMs = 0) {
  const host = document.createElement("div");
  document.body.append(host);
  let drag!: UseConnectionDrag;
  const onMoved = vi.fn();
  const onMoveError = vi.fn();
  const root = document.createElement("div");
  document.body.append(root);
  const app = createApp(defineComponent({
    setup() {
      drag = useConnectionDrag({ onMoved, onMoveError });
      return () => h("div");
    },
  }));
  app.mount(root);
  dragCleanups.push(() => app.unmount());
  return { drag, host, onMoved, onMoveError };
}

afterEach(() => {
  for (const cleanup of [...dragCleanups, ...cleanups].reverse()) cleanup();
  dragCleanups.length = 0;
  cleanups.length = 0;
  vi.useRealTimers();
});

beforeEach(() => {
  vi.useFakeTimers();
  moveConnection.mockReset().mockResolvedValue(undefined);
  elementFromPoint.mockReset();
  Object.defineProperty(document, "elementFromPoint", { configurable: true, value: elementFromPoint });
  document.body.innerHTML = "";
});

describe("useConnectionDrag", () => {
  it("可见手柄第一次移动即完成激活并跟踪指针", () => {
    const { drag, host } = setupDrag();
    const el = host;
    el.setPointerCapture = vi.fn();
    el.hasPointerCapture = vi.fn(() => false);
    Object.defineProperties(el, {
      pointerId: { value: 1 },
      clientX: { value: 10 },
      clientY: { value: 10 },
    });
    const down = pointer("pointerdown", 1, 10, 10);
    Object.defineProperty(down, "currentTarget", { value: el });
    Object.defineProperty(down, "pointerId", { value: 1 });

    const errors: ErrorEvent[] = [];
    const onError = (event: ErrorEvent) => errors.push(event);
    window.addEventListener("error", onError);
    cleanups.push(() => window.removeEventListener("error", onError));

    expect(() => drag.beginDrag(conn, down)).not.toThrow();
    expect(() => el.dispatchEvent(pointer("pointermove", 1, 30, 40))).not.toThrow();
    expect(errors).toHaveLength(0);
    expect(drag.dragState.value).toMatchObject({ connId: "c1", pointerX: 30, pointerY: 40 });
  });

  it("第二根手指的移动与抬起不能激活或结束拖动", async () => {
    const { drag, host } = setupDrag(600);
    const el = host;
    el.setPointerCapture = vi.fn();
    el.hasPointerCapture = vi.fn(() => false);
    const down = pointer("pointerdown", 1, 10, 10);
    Object.defineProperty(down, "currentTarget", { value: el });
    Object.defineProperty(down, "pointerId", { value: 1 });
    drag.beginDrag(conn, down, 600);

    el.dispatchEvent(pointer("pointermove", 2, 50, 50));
    expect(drag.dragState.value).toBeNull();
    vi.advanceTimersByTime(600);
    await nextTick();
    expect(drag.dragState.value).not.toBeNull();

    el.dispatchEvent(pointer("pointermove", 1, 20, 20));
    document.dispatchEvent(pointer("pointerup", 2, 20, 20));
    await nextTick();
    expect(drag.dragState.value).not.toBeNull();
  });

  it("只有原始指针在目标文件夹抬起才提交移动", async () => {
    const { drag, host, onMoved } = setupDrag();
    const el = host;
    const target = document.createElement("div");
    target.dataset.folderPath = "/目标";
    document.body.append(target);
    el.setPointerCapture = vi.fn();
    el.hasPointerCapture = vi.fn(() => false);
    elementFromPoint.mockReturnValue(target);
    const down = pointer("pointerdown", 1, 10, 10);
    Object.defineProperty(down, "currentTarget", { value: el });
    Object.defineProperty(down, "pointerId", { value: 1 });
    drag.beginDrag(conn, down);
    el.dispatchEvent(pointer("pointermove", 1, 30, 40));

    document.dispatchEvent(pointer("pointerup", 2, 30, 40));
    await Promise.resolve();
    expect(moveConnection).not.toHaveBeenCalled();

    document.dispatchEvent(pointer("pointerup", 1, 30, 40));
    await vi.runAllTimersAsync();
    expect(moveConnection).toHaveBeenCalledExactlyOnceWith("c1", "/目标");
    expect(onMoved).toHaveBeenCalledExactlyOnceWith("/目标");
  });
});
