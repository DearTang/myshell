import { afterEach, describe, expect, it, vi } from "vitest";
import { effectScope } from "vue";
import type { EffectScope } from "vue";
import { useSftpTransferQueue, type SftpTransferQueueOptions } from "./useSftpTransferQueue";

function deferred() {
  let resolve!: () => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<void>((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

const scopes: EffectScope[] = [];
afterEach(() => {
  for (const scope of scopes.splice(0)) scope.stop();
  vi.restoreAllMocks();
});

function setup(options: SftpTransferQueueOptions) {
  const scope = effectScope();
  scopes.push(scope);
  return scope.run(() => useSftpTransferQueue(options))!;
}

const flush = async () => { await Promise.resolve(); await Promise.resolve(); };

describe("useSftpTransferQueue", () => {
  it("runs FIFO and starts later work as soon as an earlier transfer finishes", async () => {
    const first = deferred();
    const calls: string[] = [];
    const queue = setup({
      concurrency: 1,
      run: async (requestId) => {
        calls.push(requestId);
        if (calls.length === 1) await first.promise;
      },
    });
    const a = queue.enqueue({ phase: "upload", name: "a" });
    const b = queue.enqueue({ phase: "download", name: "b" });
    expect(calls).toHaveLength(1);
    expect(queue.items.value.map((item) => item.status)).toEqual(["running", "queued"]);
    first.resolve();
    await flush();
    expect(calls).toHaveLength(2);
    expect(queue.items.value.map((item) => item.id)).toEqual([a, b]);
    expect(queue.items.value.map((item) => item.status)).toEqual(["done", "done"]);
  });

  it("pause cancels the active request, frees the slot, and resume retries with a new id", async () => {
    const active = deferred();
    const cancelled: string[] = [];
    const calls: string[] = [];
    const queue = setup({
      concurrency: 1,
      cancel: async (requestId) => { cancelled.push(requestId); },
      run: async (requestId) => {
        calls.push(requestId);
        if (calls.length === 1) await active.promise;
      },
    });
    const a = queue.enqueue({ phase: "upload", name: "a" });
    queue.enqueue({ phase: "download", name: "b" });
    const firstId = queue.items.value[0].requestId!;
    queue.pause(a);
    expect(cancelled).toEqual([firstId]);
    expect(queue.items.value[0].status).toBe("paused");
    expect(queue.items.value[1].status).toBe("running");
    active.resolve();
    await flush();
    expect(queue.items.value[1].status).toBe("done");
    queue.resume(a);
    await flush();
    expect(calls).toHaveLength(3);
    expect(calls[2]).not.toBe(firstId);
    expect(queue.items.value[a - 1].status).toBe("done");
  });

  it("retries a failed request after later queued items without poisoning the queue", async () => {
    const calls: string[] = [];
    const queue = setup({
      concurrency: 1,
      run: async (requestId) => {
        calls.push(requestId);
        if (calls.length === 1) throw new Error("connection reset");
      },
    });
    const a = queue.enqueue({ phase: "download", name: "a" });
    queue.enqueue({ phase: "upload", name: "b" });
    await flush();
    expect(queue.items.value.map((item) => item.status)).toEqual(["failed", "done"]);
    queue.retry(a);
    await flush();
    expect(calls).toHaveLength(3);
    expect(queue.items.value[0].status).toBe("done");
    expect(queue.items.value[0].errors).toEqual([]);
  });

  it("cancel and remove cannot start the removed task later", async () => {
    const active = deferred();
    const calls: string[] = [];
    const queue = setup({
      concurrency: 1,
      run: async (requestId) => { calls.push(requestId); await active.promise; },
    });
    const a = queue.enqueue({ phase: "upload", name: "a" });
    const b = queue.enqueue({ phase: "download", name: "b" });
    queue.remove(b);
    queue.cancel(a);
    queue.remove(a);
    active.resolve();
    await flush();
    expect(calls).toHaveLength(1);
    expect(queue.items.value).toEqual([]);
  });

  it("pause ignores stale progress/done and keeps the resumed request active", async () => {
    const active = deferred();
    const resumed = deferred();
    const calls: string[] = [];
    const onDone = vi.fn();
    const queue = setup({
      run: async (requestId) => {
        calls.push(requestId);
        if (calls.length === 1) await active.promise;
        else await resumed.promise;
      },
      onDone,
    });
    const id = queue.enqueue({ phase: "upload", name: "a" });
    const firstRequest = queue.items.value[0].requestId!;
    queue.pause(id);
    queue.progress(id, {
      requestId: firstRequest, phase: "upload", currentFile: "stale", fileIndex: 1,
      fileCount: 1, bytesDone: 99, bytesTotal: 100,
    }, firstRequest);
    queue.done(id, [], firstRequest);
    expect(queue.items.value[0].currentFile).toBe("");
    expect(queue.items.value[0].status).toBe("paused");
    expect(onDone).not.toHaveBeenCalled();

    queue.resume(id);
    const secondRequest = queue.items.value[0].requestId!;
    queue.done(id, [], firstRequest);
    expect(queue.items.value[0].status).toBe("running");
    queue.progress(id, {
      requestId: secondRequest, phase: "upload", currentFile: "new", fileIndex: 1,
      fileCount: 1, bytesDone: 1, bytesTotal: 100,
    }, secondRequest);
    expect(queue.items.value[0].currentFile).toBe("new");
    active.resolve();
    await flush();
    expect(queue.items.value[0].status).toBe("running");
    expect(queue.items.value[0].requestId).toBe(secondRequest);
    resumed.resolve();
    await flush();
    expect(queue.items.value[0].status).toBe("done");
  });

  it("cancel ignores stale completion without overwriting a newer run", async () => {
    const active = deferred();
    const calls: string[] = [];
    const onDone = vi.fn();
    const queue = setup({
      run: async (requestId) => { calls.push(requestId); await active.promise; },
      onDone,
    });
    const id = queue.enqueue({ phase: "upload", name: "a" });
    const requestId = queue.items.value[0].requestId!;
    queue.cancel(id);
    queue.done(id, [], requestId);
    queue.progress(id, {
      requestId, phase: "upload", currentFile: "stale", fileIndex: 1,
      fileCount: 1, bytesDone: 1, bytesTotal: 1,
    }, requestId);
    active.resolve();
    await flush();
    expect(queue.items.value[0].status).toBe("cancelled");
    expect(queue.items.value[0].currentFile).toBe("");
    expect(onDone).not.toHaveBeenCalled();
  });

  it("reports startup failures through the per-run overlay callback", async () => {
    const onDone = vi.fn();
    const overlayDone = vi.fn();
    const queue = setup({ run: async () => { throw new Error("channel unavailable"); }, onDone });
    queue.enqueue({
      phase: "upload", name: "a", onStart: (_id, registerDone) => registerDone(overlayDone),
    });
    await flush();
    expect(queue.items.value[0].status).toBe("failed");
    expect(queue.items.value[0].errors.join()).toContain("channel unavailable");
    expect(overlayDone).toHaveBeenCalledWith(queue.items.value[0].id, queue.items.value[0].errors);
    expect(onDone).not.toHaveBeenCalled();
  });

  it("caps concurrency at 16 and forwards the aggregate speed setting", async () => {
    const gates = Array.from({ length: 20 }, () => deferred());
    const speeds: number[] = [];
    let active = 0;
    let peak = 0;
    const queue = setup({
      concurrency: 99,
      speedLimitKbps: 256,
      run: async (_requestId, speed) => {
        speeds.push(speed);
        active += 1;
        peak = Math.max(peak, active);
        await gates[active - 1].promise;
        active -= 1;
      },
    });
    for (let i = 0; i < 20; i += 1) queue.enqueue({ phase: "download", name: String(i) });
    expect(peak).toBe(16);
    expect(speeds.every((speed) => speed === 256)).toBe(true);
    gates.forEach((gate) => gate.resolve());
    await flush();
  });
});
