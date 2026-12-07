// 10 万行终端输出基线：统计真实 xterm.js 的解析与 DOM 更新，不生成海量字符串再计时。
// 仅通过 npm run bench:terminal 手动或在 CI 运行，不混进普通单测。
import { afterAll, describe, expect, it } from "vitest";
import { Terminal } from "@xterm/xterm";

const LINE = "2026-12-05T10:00:00Z INFO  [worker] handled request in 12ms status=200\r\n";
const LINE_COUNT = 100_000;
const PAYLOAD = LINE.repeat(LINE_COUNT);
const PAYLOAD_BYTES = new TextEncoder().encode(PAYLOAD).byteLength;

// jsdom 缺少 xterm 启动所需的浏览器 API；这里只补环境，不替代真实渲染。
if (!window.matchMedia) {
  window.matchMedia = (query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addListener() {},
    removeListener() {},
    addEventListener() {},
    removeEventListener() {},
    dispatchEvent: () => false,
  });
}
Object.defineProperty(HTMLCanvasElement.prototype, "getContext", {
  configurable: true,
  value(this: HTMLCanvasElement) {
    return {
      canvas: this,
      measureText: (text: string) => ({ width: text.length * 8 }),
      fillRect() {},
      clearRect() {},
      fillText() {},
      save() {},
      restore() {},
      scale() {},
      translate() {},
      drawImage() {},
      getImageData: () => ({ data: new Uint8ClampedArray(4) }),
      createImageData: () => ({ data: new Uint8ClampedArray(4) }),
      putImageData() {},
      setTransform() {},
    };
  },
});

// jsdom 没有 canvas / WebGL，这里测的是 xterm 默认 DOM 渲染器。
const term = new Terminal({
  cols: 120,
  rows: 30,
  scrollback: 10_000,
  allowProposedApi: true,
});
const host = document.createElement("div");
document.body.append(host);
term.open(host);

afterAll(() => {
  term.dispose();
  host.remove();
});

async function writeLines(): Promise<void> {
  await new Promise<void>((resolve) => term.write(PAYLOAD, resolve));
}

describe("xterm 输出基线", () => {
  it("10 万行文本完整解析并写入 DOM", async () => {
    // 预热 JIT 与渲染器；预热不计入结果。
    term.reset();
    await writeLines();

    for (let run = 1; run <= 3; run++) {
      term.reset();
      const started = performance.now();
      await writeLines();
      // 把回调后的额外 DOM 渲染也计入；xterm 主渲染节流间隔约 16ms。
      await new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve())));
      const elapsedMs = performance.now() - started;
      const bufferLines = term.buffer.active.length;
      // buffer.active.length 含可见视口；回滚上限仍是配置的 10000 行。
      expect(bufferLines).toBe(10_000 + term.rows);
      console.info(
        `[terminal-bench] run=${run} lines=${LINE_COUNT} bytes=${PAYLOAD_BYTES} elapsedMs=${elapsedMs.toFixed(1)} bufferLines=${bufferLines}`,
      );
    }
  }, 120_000);
});
