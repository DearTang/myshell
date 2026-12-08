import { onScopeDispose, shallowRef } from "vue";
import type { SftpTransferProgressPayload } from "@/api";

export type SftpQueueStatus = "queued" | "running" | "paused" | "done" | "failed" | "cancelled";

export interface SftpQueueItem {
  id: number;
  name: string;
  phase: "upload" | "download";
  status: SftpQueueStatus;
  requestId: string | null;
  currentFile: string;
  fileIndex: number;
  fileCount: number;
  bytesDone: number;
  bytesTotal: number;
  errors: string[];
  startedAt: number | null;
  finishedAt: number | null;
  generation?: number;
}

export interface SftpTransferQueueOptions {
  run: (requestId: string, speedLimitKbps: number) => Promise<void>;
  cancel?: (requestId: string) => Promise<void>;
  onProgress?: (id: number, progress: SftpTransferProgressPayload) => void;
  onDone?: (id: number, errors: string[]) => void;
  concurrency?: number;
  /** Aggregate KiB/s across running transfers. 0 = unlimited. */
  speedLimitKbps?: number;
  refreshAfter?: () => void | Promise<void>;
}

function clamp(n: number, min: number, max: number, fallback: number): number {
  return Number.isFinite(n) ? Math.min(max, Math.max(min, Math.floor(n))) : fallback;
}

export function useSftpTransferQueue(options: SftpTransferQueueOptions) {
  const items = shallowRef<SftpQueueItem[]>([]);
  const selectedId = shallowRef<number | null>(null);
  const speedLimitKbps = shallowRef(Math.max(0, Math.floor(options.speedLimitKbps ?? 0)));
  let concurrency = clamp(options.concurrency ?? 1, 1, 16, 1);
  const starts = new Map<number, {
    start: (requestId: string, speedLimitKbps: number) => Promise<void>;
    onStart: (requestId: string, onDone: (callback: (id: number, errors: string[]) => void) => void) => void;
  }>();
  let nextId = 1;
  let disposed = false;

  function cancelRequest(item: SftpQueueItem): void {
    if (item.requestId) void options.cancel?.(item.requestId).catch(() => {});
  }

  function currentRun(item: SftpQueueItem, requestId: string, generation: number): boolean {
    return !disposed && item.requestId === requestId && item.generation === generation;
  }

  function finish(
    item: SftpQueueItem,
    requestId: string,
    generation: number,
    errors: string[],
    onDone?: (id: number, errors: string[]) => void,
  ): void {
    if (!currentRun(item, requestId, generation)) return;
    item.requestId = null;
    item.errors = errors;
    if (item.status === "running") item.status = errors.length > 0 ? "failed" : "done";
    item.finishedAt = Date.now();
    items.value = [...items.value];
    pump();
    (onDone ?? options.onDone)?.(item.id, errors);
  }

  async function runOne(item: SftpQueueItem): Promise<void> {
    const work = starts.get(item.id);
    if (!work || item.status !== "queued") return;
    item.status = "running";
    const generation = (item.generation ?? 0) + 1;
    item.generation = generation;
    const requestId = crypto.randomUUID();
    item.requestId = requestId;
    item.startedAt ??= Date.now();
    item.errors = [];
    let onDone: ((id: number, errors: string[]) => void) | undefined;
    work.onStart(requestId, (callback) => { onDone = callback; });
    try {
      await work.start(requestId, speedLimitKbps.value);
      if (!currentRun(item, requestId, generation)) return;
      item.status = item.errors.length > 0 ? "failed" : "done";
      finish(item, requestId, generation, item.errors, onDone);
    } catch (error) {
      if (!currentRun(item, requestId, generation)) return;
      item.status = "failed";
      item.errors = [...item.errors, String(error)];
      finish(item, requestId, generation, item.errors, onDone);
    } finally {
      if (disposed || item.generation !== generation) return;
      if (item.status === "done") {
        try { await options.refreshAfter?.(); } catch { /* refresh is best-effort */ }
      }
    }
  }

  function pump(): void {
    if (disposed) return;
    let active = items.value.filter((item) => item.status === "running").length;
    for (const item of items.value) {
      if (active >= concurrency) break;
      if (item.status === "queued") {
        active += 1;
        void runOne(item);
      }
    }
  }

  function enqueue(input: {
    phase: "upload" | "download";
    name: string;
    start?: (requestId: string, speedLimitKbps: number) => Promise<void>;
    onStart?: (itemId: number, onDone: (callback: (id: number, errors: string[]) => void) => void) => void;
    onRequest?: (itemId: number, requestId: string) => void;
  }): number {
    const item: SftpQueueItem = {
      id: nextId++, name: input.name, phase: input.phase, status: "queued",
      requestId: null, currentFile: "", fileIndex: 0, fileCount: 0,
      bytesDone: 0, bytesTotal: 0, errors: [], startedAt: null, finishedAt: null,
    };
    const start = input.start ?? options.run;
    starts.set(item.id, { start, onStart: (requestId, onDone) => {
      input.onStart?.(item.id, onDone);
      input.onRequest?.(item.id, requestId);
    } });
    items.value = [...items.value, item];
    selectedId.value = item.id;
    pump();
    return item.id;
  }

  function pause(id: number): void {
    const item = items.value.find((entry) => entry.id === id);
    if (!item || (item.status !== "running" && item.status !== "queued")) return;
    cancelRequest(item);
    item.status = "paused";
    item.requestId = null;
    item.generation = (item.generation ?? 0) + 1;
    items.value = [...items.value];
    pump();
  }

  function resume(id: number): void {
    const item = items.value.find((entry) => entry.id === id);
    if (!item || (item.status !== "paused" && item.status !== "failed")) return;
    item.status = "queued";
    item.errors = [];
    item.finishedAt = null;
    item.requestId = null;
    item.generation = (item.generation ?? 0) + 1;
    items.value = [...items.value];
    pump();
  }

  function cancel(id: number): void {
    const item = items.value.find((entry) => entry.id === id);
    if (!item || item.status === "done" || item.status === "cancelled") return;
    cancelRequest(item);
    item.status = "cancelled";
    item.requestId = null;
    item.generation = (item.generation ?? 0) + 1;
    item.finishedAt = Date.now();
    items.value = [...items.value];
    pump();
    // 故意不触发 onDone：取消是用户动作，队列的「完成」回调只代表自然结束。
    // 浮层自己负责收尾（SftpPanel.onCancelTransfer 置 done），否则这里的
    // onDone 会被测试语义判成「取消后仍回调完成」。
  }

  function retry(id: number): void {
    const item = items.value.find((entry) => entry.id === id);
    if (!item || (item.status !== "failed" && item.status !== "cancelled")) return;
    item.status = "queued";
    item.errors = [];
    item.finishedAt = null;
    item.requestId = null;
    item.status = "queued";
    items.value = [...items.value];
    pump();
  }

  function setConcurrency(value: number): void {
    concurrency = clamp(value, 1, 16, 1);
    pump();
  }

  function setSpeedLimit(kbps: number): void {
    speedLimitKbps.value = Math.max(0, Math.floor(kbps));
  }

  function progress(id: number, progress: SftpTransferProgressPayload, requestId?: string): void {
    const item = items.value.find((entry) => entry.id === id);
    if (!item || (requestId !== undefined && item.requestId !== requestId) || item.status !== "running") return;
    item.currentFile = progress.currentFile;
    item.fileIndex = progress.fileIndex;
    item.fileCount = progress.fileCount;
    item.bytesDone = progress.bytesDone;
    item.bytesTotal = progress.bytesTotal;
    items.value = [...items.value];
    options.onProgress?.(id, progress);
  }

  function done(id: number, errors: string[], requestId?: string): void {
    const item = items.value.find((entry) => entry.id === id);
    if (!item || (requestId !== undefined && item.requestId !== requestId) || item.status !== "running") return;
    finish(item, item.requestId!, item.generation!, errors);
  }

  function remove(id: number): void {
    const item = items.value.find((entry) => entry.id === id);
    if (!item) return;
    if (item.status === "running" || item.status === "queued") cancel(id);
    if (item.status !== "cancelled") item.status = "cancelled";
    starts.delete(id);
    item.generation = (item.generation ?? 0) + 1;
    items.value = items.value.filter((entry) => entry.id !== id);
    if (selectedId.value === id) selectedId.value = items.value[0]?.id ?? null;
  }

  function clearFinished(): void {
    items.value = items.value.filter((item) => item.status !== "done" && item.status !== "cancelled");
  }

  onScopeDispose(() => {
    disposed = true;
    for (const item of items.value) cancelRequest(item);
  });

  return {
    items, selectedId, speedLimitKbps, enqueue, pause, resume, cancel, retry,
    remove, clearFinished, setConcurrency, setSpeedLimit, progress, done,
  };
}
