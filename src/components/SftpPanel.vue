<!-- SFTP/FTP 文件面板（由 src-legacy/components/SftpPanel.tsx 移植）。
     目录浏览 + 上传/下载（传输进度浮层）+ 新建目录/删除/重命名。
     source 分流：ssh 走 russh-sftp 子系统，ftp 走 suppaftp —— 两者共享同一 UI，
     让用户跨连接类型复用肌肉记忆。 -->
<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, shallowRef, watch } from "vue";
import { ui } from "@/store/ui";
import { isTauri } from "@/utils/environment";
import { sortEntries, type SftpSortKey, type SortDirection } from "@/utils/sftpSort";
import { useSftpTransferQueue } from "@/composables/useSftpTransferQueue";
import { sessions, requestTerminalCwd } from "@/store/sessions";
import {
  ftpCancelTransfer,
  ftpDownload,
  ftpListDir,
  ftpMkdir,
  ftpRemove,
  ftpRename,
  ftpUpload,
  onSftpTransferDone,
  onSftpTransferProgress,
  onSshClosed,
  sftpCancelTransfer,
  sftpDownload,
  sftpListDir,
  sftpMkdir,
  sftpRemove,
  sftpRename,
  sftpUpload,
} from "@/api";
import type { FileEntry, SftpTransferProgressPayload, Tab } from "@/api";
import RemoteEditorDialog from "./RemoteEditorDialog.vue";
import { loadRemoteText, saveRemoteText } from "@/api/remoteEditor";
import { getSftpDownloadConcurrency, getSftpFollowCwd } from "@/utils/transfer-settings";
import { terminalOscCwd } from "@/composables/useXtermSession";
import { formatBytes, formatDuration, formatPercent, formatRate } from "@/utils/format";
import {
  MyBadge,
  MyButton,
  MyCheckbox,
  MyDialog,
  MyIcon,
  MyIconButton,
  MyInput,
  MyProgress,
  MySpinner,
  confirmDialog,
  toast,
} from "myui";
import { open } from "@tauri-apps/plugin-dialog";

defineOptions({ name: "SftpPanel" });

const props = withDefaults(
  defineProps<{
    sessionId: string;
    /** "ssh" routes through the russh-sftp subsystem (default). "ftp" routes
     * through suppaftp — both share the same UI surface so the user can reuse
     * muscle memory across connection types. */
    source: "ftp" | "ssh";
    /** When true, the panel stretches to fill its parent — used when an FTP/SFTP
     * connection opens in its own tab. Default (side panel) is fixed-width. */
    fullHeight?: boolean;
    /** Connection status from the parent tab — drives the reconnect overlay. */
    status?: Tab["status"];
    /** ConnectionConfig.id of the parent tab. Used to find the matching
     *  terminal tab whose cwd the toolbar's "sync directory" button reads. */
    connectionId?: string;
  }>(),
  { fullHeight: false },
);

/** SSH channel closed (server EOF / shell exit / network drop) → 父层把标签页
 * 状态点从绿翻红；用户在断连浮层点了重新连接。 */
const emit = defineEmits<{ reconnect: []; disconnected: [] }>();

/** In-flight or finished transfer shown in the overlay. */
interface TransferState {
  phase: "upload" | "download";
  currentFile: string;
  fileIndex: number;
  fileCount: number;
  bytesDone: number;
  bytesTotal: number;
  errors: string[];
  done: boolean;
  startTime: number;
  requestId: string;
}

// FTP servers don't understand "~" — use "/" as the natural root. SSH/SFTP
// honors "~" for the home directory shortcut (resolved server-side).
const initialPath = props.source === "ftp" ? "/" : "~";

const currentPath = ref(initialPath);
const entries = ref<FileEntry[]>([]);
const loading = ref(false);
const error = ref<string | null>(null);
const history = ref<string[]>([initialPath]);
const historyIndex = ref(0);
const newFolderName = ref("");
const showMkdir = ref(false);
// Multi-select for batch download. Stores entry.path so it survives sorting.
const selected = ref<Set<string>>(new Set());
// Queue state is independent of the overlay so failed/paused batches remain recoverable.
const queue = useSftpTransferQueue({
  run: async (requestId, speedLimitKbps) => {
    const itemId = [...itemRequests].find(([, rid]) => rid === requestId)?.[0];
    const pending = itemId === undefined ? undefined : pendingTransfers.get(itemId);
    if (itemId === undefined || !pending) throw new Error("传输任务不存在");
    itemRequests.delete(itemId);
    const t = transfer.value;
    if (t) t.requestId = requestId;
    await startTransfer(requestId, pending.start, speedLimitKbps);
  },
  cancel: cancelTransfer,
  onProgress: (id, p) => {
    const item = queue.items.value.find((entry) => entry.id === id);
    if (item) transfer.value = {
      phase: item.phase, currentFile: p.currentFile, fileIndex: p.fileIndex,
      fileCount: p.fileCount, bytesDone: p.bytesDone, bytesTotal: p.bytesTotal,
      errors: item.errors, done: item.status === "done" || item.status === "failed",
      startTime: item.startedAt ?? Date.now(), requestId: item.requestId ?? "",
    };
  },
  onDone: (id, errors) => {
    const item = queue.items.value.find((entry) => entry.id === id);
    if (!item) return;
    const t = transfer.value;
    if (!t) {
      transfer.value = {
        phase: item.phase, currentFile: item.currentFile, fileIndex: item.fileIndex,
        fileCount: item.fileCount, bytesDone: item.bytesDone, bytesTotal: item.bytesTotal,
        errors, done: true, startTime: item.startedAt ?? Date.now(), requestId: "",
      };
      return;
    }
    // concurrency=1 时只有当前运行项会走到这里；取消会把 item.requestId
    // 置空，旧代码 `t.requestId !== item.id.toString()` 是 UUID 比数字 id，
    // 恒为真，会把取消后的完成直接吞掉（浮层卡死）。
    t.done = true;
    t.errors = errors;
    t.currentFile = item.currentFile;
    t.fileIndex = item.fileIndex;
    t.fileCount = item.fileCount;
    t.bytesDone = item.bytesDone;
    t.bytesTotal = item.bytesTotal;
  },
  concurrency: 1,
  speedLimitKbps: 0,
  refreshAfter: async () => { await loadDir(currentPath.value); },
});
const pendingTransfers = new Map<number, {
  itemId: number;
  start: (requestId: string, speedLimitKbps: number) => Promise<void>;
}>();
const itemRequests = new Map<number, string>();
const transfer = ref<TransferState | null>(null);
/** 队列里还有多少个批次在等待（concurrency=1，浮层只显示当前批次）。 */
const queuedCount = computed(() => queue.items.value.filter((i) => i.status === "queued").length);

function cancelQueued(): void {
  for (const item of queue.items.value) {
    if (item.status === "queued") queue.cancel(item.id);
  }
}
const editorOpen = ref(false);
const editorPath = ref("");
// Unlisteners for the active transfer's events — cleared on overlay close.
let transferUnlisten: Array<() => void> = [];

// 1s tick to keep elapsed/ETA live in the transfer overlay（等价 React 强制重渲）。
const tickNow = ref(Date.now());
let tickTimer: ReturnType<typeof setInterval> | null = null;

// ── 协议分流：FTP sessions don't live in the SSH session map，后端 FTP 传输
//    发出相同的 progress/done 事件，浮层逻辑完全复用。 ──
function listDir(sessionId: string, path: string): Promise<FileEntry[]> {
  return props.source === "ftp" ? ftpListDir(sessionId, path) : sftpListDir(sessionId, path);
}
function makeDir(sessionId: string, path: string): Promise<void> {
  return props.source === "ftp" ? ftpMkdir(sessionId, path) : sftpMkdir(sessionId, path);
}
function removeEntry(sessionId: string, path: string, isDir: boolean): Promise<void> {
  return props.source === "ftp" ? ftpRemove(sessionId, path, isDir) : sftpRemove(sessionId, path);
}
function renameEntry(sessionId: string, oldPath: string, newPath: string): Promise<void> {
  return props.source === "ftp"
    ? ftpRename(sessionId, oldPath, newPath)
    : sftpRename(sessionId, oldPath, newPath);
}
function uploadFiles(
  sessionId: string,
  localPaths: string[],
  remoteDestDir: string,
  requestId: string,
  speedLimitKbps: number,
): Promise<void> {
  return props.source === "ftp"
    ? ftpUpload(sessionId, localPaths, remoteDestDir, requestId)
    : sftpUpload(sessionId, localPaths, remoteDestDir, requestId, true, "restart", speedLimitKbps);
}
function downloadFiles(
  sessionId: string,
  remotePaths: string[],
  localDestDir: string,
  requestId: string,
  speedLimitKbps: number,
): Promise<void> {
  return props.source === "ftp"
    ? ftpDownload(sessionId, remotePaths, localDestDir, requestId, getSftpDownloadConcurrency())
    : sftpDownload(
        sessionId, remotePaths, localDestDir, requestId, getSftpDownloadConcurrency(),
        true, "restart", speedLimitKbps,
      );
}
function cancelTransfer(requestId: string): Promise<void> {
  return props.source === "ftp" ? ftpCancelTransfer(requestId) : sftpCancelTransfer(requestId);
}

// 目录切换的请求序号：连续点击目录/后退前进时，先发后至的旧响应不能覆盖
// 当前目录（否则地址栏与列表对不上）。只有最后一次请求的结果会落库。
let loadSeq = 0;
async function loadDir(path: string): Promise<void> {
  const seq = ++loadSeq;
  loading.value = true;
  error.value = null;
  try {
    const files = await listDir(props.sessionId, path);
    if (seq !== loadSeq) return;
    entries.value = files;
    currentPath.value = path;
  } catch (e) {
    if (seq !== loadSeq) return;
    error.value = String(e);
  } finally {
    if (seq === loadSeq) loading.value = false;
  }
}

// ── 文件列表虚拟滚动 ──
// 大目录（/var/log、构建产物）一次挂几万行 DOM 会卡住数秒。行高由 CSS 固定
// 28px，这里只渲染可视区 ± 8 行；entries 本身仍是完整数组（选择/排序不受影响）。
const FILE_ROW_HEIGHT = 28;
const FILE_OVERSCAN = 8;
const fileListRef = ref<HTMLElement | null>(null);
const fileScrollTop = ref(0);
const fileViewportHeight = ref(0);
let fileListRo: ResizeObserver | null = null;

// 排序状态：默认名称升序、目录优先。不持久化（每次打开面板重置）。
const sortKey = ref<SftpSortKey>("name");
const sortDir = ref<SortDirection>("asc");
const sortedEntries = computed(() => sortEntries(entries.value, sortKey.value, sortDir.value));

function toggleSort(key: SftpSortKey): void {
  if (sortKey.value === key) {
    sortDir.value = sortDir.value === "asc" ? "desc" : "asc";
  } else {
    sortKey.value = key;
    sortDir.value = "asc";
  }
  // 排序后行号全部变化，回到顶部，避免停在一个毫无意义的中间位置。
  fileScrollTop.value = 0;
  fileListRef.value?.scrollTo({ top: 0 });
}

function sortIndicator(key: SftpSortKey): string {
  if (sortKey.value !== key) return "";
  return sortDir.value === "asc" ? "↑" : "↓";
}

function onFileScroll(e: Event): void {
  fileScrollTop.value = (e.currentTarget as HTMLElement).scrollTop;
}

const virtualWindow = computed(() => {
  const items = sortedEntries.value;
  const total = items.length;
  const start = Math.max(
    0,
    Math.floor(fileScrollTop.value / FILE_ROW_HEIGHT) - FILE_OVERSCAN,
  );
  const end = Math.min(
    total,
    Math.ceil((fileScrollTop.value + fileViewportHeight.value) / FILE_ROW_HEIGHT) + FILE_OVERSCAN,
  );
  return {
    items: items.slice(start, end),
    offsetY: start * FILE_ROW_HEIGHT,
    totalHeight: total * FILE_ROW_HEIGHT,
  };
});

// ── 窗口级拖拽上传 ──
// Tauri 的拖放是窗口级原生事件（tauri://drag-*），不是 DOM drop。载荷坐标是
// **物理像素**，getBoundingClientRect 是 CSS 像素，必须按 devicePixelRatio
// 换算。隐藏标签也保持挂载（tab-stack.is-hidden），所以还要用祖先 class
// 排除不可见面板 —— 否则一次拖入会同时命中活动和隐藏面板。
const panelEl = ref<HTMLElement | null>(null);
const fileDropActive = ref(false);
let dragUnlisten: Array<() => void> = [];
let dragDisposed = false;

interface DragPayload {
  paths?: string[];
  position?: { x: number; y: number };
}

function dropHitSelf(position?: { x: number; y: number }): boolean {
  const el = panelEl.value;
  if (!position || !el) return false;
  if (el.closest(".tab-stack.is-hidden")) return false;
  const dpr = window.devicePixelRatio || 1;
  const rect = el.getBoundingClientRect();
  const x = position.x / dpr;
  const y = position.y / dpr;
  return x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom;
}

async function onWindowDrop(payload: DragPayload): Promise<void> {
  fileDropActive.value = false;
  const paths = payload.paths;
  if (!paths?.length || !dropHitSelf(payload.position)) return;
  await runTransfer("upload", (rid, speed) =>
    uploadFiles(props.sessionId, paths, currentPath.value, rid, speed),
  );
}

async function subscribeWindowDrop(): Promise<void> {
  if (!isTauri()) return;
  const { listen } = await import("@tauri-apps/api/event");
  const subs = await Promise.all([
    listen<DragPayload>("tauri://drag-enter", (e) => {
      fileDropActive.value = !!e.payload.paths?.length && dropHitSelf(e.payload.position);
    }),
    listen<DragPayload>("tauri://drag-over", (e) => {
      fileDropActive.value = dropHitSelf(e.payload.position);
    }),
    listen<DragPayload>("tauri://drag-leave", () => {
      fileDropActive.value = false;
    }),
    listen<DragPayload>("tauri://drag-drop", (e) => {
      void onWindowDrop(e.payload);
    }),
  ]);
  if (dragDisposed) {
    subs.forEach((u) => u());
    return;
  }
  dragUnlisten.push(...subs);
}

onMounted(() => {
  const el = fileListRef.value;
  if (el) {
    fileViewportHeight.value = el.clientHeight;
    fileListRo = new ResizeObserver(() => {
      fileViewportHeight.value = el.clientHeight;
    });
    fileListRo.observe(el);
  }
  void subscribeWindowDrop();
});

// Initial load；sessionId 变化（重连拿到新 session）时重新从初始目录加载。
watch(
  () => props.sessionId,
  () => {
    void loadDir(initialPath);
  },
  { immediate: true },
);

// Clear selection when the directory changes — stale paths would be invalid.
watch(currentPath, () => {
  selected.value = new Set();
  fileScrollTop.value = 0;
  fileListRef.value?.scrollTo({ top: 0 });
});

// Cleanup any active transfer listeners on unmount.
onUnmounted(() => {
  dragDisposed = true;
  dragUnlisten.forEach((u) => u());
  dragUnlisten = [];
  fileListRo?.disconnect();
  fileListRo = null;
  transferUnlisten.forEach((u) => u());
  transferUnlisten = [];
  if (tickTimer) {
    clearInterval(tickTimer);
    tickTimer = null;
  }
});

// ── Subscribe to ssh_closed so the tab's status dot flips to red when the
//    underlying SSH channel dies (server EOF, shell exit, network drop).
//    Without this, SFTP tabs stay green forever because only TerminalPanel
//    subscribed to ssh_closed — SftpPanel rendered in its own tab never heard it.
//    重连会换 sessionId，这里跟随重新订阅。 ──
let unlistenClosed: (() => void) | null = null;
let closedSeq = 0;
watch(
  () => [props.sessionId, props.source] as const,
  ([sid, src]) => {
    unlistenClosed?.();
    unlistenClosed = null;
    const seq = ++closedSeq;
    if (src !== "ssh") return;
    onSshClosed(sid, () => {
      emit("disconnected");
    }).then((u) => {
      if (seq !== closedSeq) {
        // Component unmounted / session swapped before the promise resolved — clean up immediately.
        u();
      } else {
        unlistenClosed = u;
      }
    });
  },
  { immediate: true },
);
onUnmounted(() => {
  closedSeq++;
  unlistenClosed?.();
  unlistenClosed = null;
});

watch(
  () => [props.connectionId, ui.mcpActivity?.operationId, ui.mcpActivity?.status] as const,
  ([connectionId, , status]) => {
    if (connectionId && status === "succeeded" && ui.mcpActivity?.connectionId === connectionId && !transfer.value) {
      void loadDir(currentPath.value);
    }
  },
);

function navigateTo(path: string): void {
  const newHistory = history.value.slice(0, historyIndex.value + 1);
  newHistory.push(path);
  history.value = newHistory;
  historyIndex.value = newHistory.length - 1;
  void loadDir(path);
}

function onEntryDoubleClick(entry: FileEntry): void {
  if (entry.is_dir) {
    navigateTo(entry.path);
    return;
  }
  editorPath.value = entry.path;
  editorOpen.value = true;
}

function onEditorSaved(): void {
  void loadDir(currentPath.value);
}

function goBack(): void {
  if (historyIndex.value > 0) {
    const newIndex = historyIndex.value - 1;
    historyIndex.value = newIndex;
    void loadDir(history.value[newIndex]);
  }
}

function goForward(): void {
  if (historyIndex.value < history.value.length - 1) {
    const newIndex = historyIndex.value + 1;
    historyIndex.value = newIndex;
    void loadDir(history.value[newIndex]);
  }
}

function goUp(): void {
  const parts = currentPath.value.replace(/\/$/, "").split("/");
  if (parts.length > 1) {
    const parent = parts.slice(0, -1).join("/") || "/";
    navigateTo(parent);
  }
}

// 新建目录输入条出现时自动聚焦（等价旧 autoFocus）。
const mkdirInputRef = ref<InstanceType<typeof MyInput> | null>(null);
watch(showMkdir, (v) => {
  if (v) void nextTick(() => mkdirInputRef.value?.focus());
});

async function handleMkdir(): Promise<void> {
  if (!newFolderName.value.trim()) return;
  const fullPath = currentPath.value.endsWith("/")
    ? currentPath.value + newFolderName.value
    : currentPath.value + "/" + newFolderName.value;
  try {
    await makeDir(props.sessionId, fullPath);
    showMkdir.value = false;
    newFolderName.value = "";
    void loadDir(currentPath.value);
  } catch (e) {
    toast(`创建失败: ${e}`, { type: "error" });
  }
}

async function handleDelete(entry: FileEntry): Promise<void> {
  const ok = await confirmDialog({
    message: `确认删除 "${entry.name}"？`,
    title: "删除",
    type: "warning",
  });
  if (!ok) return;
  try {
    await removeEntry(props.sessionId, entry.path, entry.is_dir);
    void loadDir(currentPath.value);
  } catch (e) {
    toast(`删除失败: ${e}`, { type: "error" });
  }
}

// 旧版用 window.prompt（Tauri webview 不支持）——按迁移约定改为本地对话框。
const renameOpen = ref(false);
const renameName = ref("");
const renameTarget = ref<FileEntry | null>(null);

function openRenameDialog(entry: FileEntry): void {
  renameTarget.value = entry;
  renameName.value = entry.name;
  renameOpen.value = true;
}

function onRenameConfirm(): void {
  const entry = renameTarget.value;
  const newName = renameName.value;
  if (!entry || !newName || newName === entry.name) return;
  const parentDir = currentPath.value.endsWith("/") ? currentPath.value : currentPath.value + "/";
  const newPath = parentDir + newName;
  renameEntry(props.sessionId, entry.path, newPath)
    .then(() => {
      void loadDir(currentPath.value);
    })
    .catch((e) => {
      toast(`重命名失败: ${e}`, { type: "error" });
    });
}

function toggleSelected(path: string): void {
  const next = new Set(selected.value);
  if (next.has(path)) next.delete(path);
  else next.add(path);
  selected.value = next;
}

// Download accepts files AND folders — folders are expanded recursively
// on the Rust side (subtree mirrors under <dest>/<folder-name>/...).
const selectedFileEntries = computed(() => entries.value.filter((e) => selected.value.has(e.path)));

async function startTransfer(
  requestId: string,
  start: (requestId: string, speedLimitKbps: number) => Promise<void>,
  _speedLimitKbps: number,
): Promise<void> {
  const unP = await onSftpTransferProgress(requestId, (p: SftpTransferProgressPayload) => {
    const item = queue.items.value.find((entry) => entry.requestId === requestId);
    if (!item) return;
    queue.progress(item.id, p, requestId);
  });
  const unD = await onSftpTransferDone(requestId, (errors) => {
    const item = queue.items.value.find((entry) => entry.requestId === requestId);
    if (!item) return;
    queue.done(item.id, errors, requestId);
  });
  transferUnlisten.push(unP, unD);
  try {
    await start(requestId, _speedLimitKbps);
    const item = queue.items.value.find((entry) => entry.requestId === requestId);
    if (item && item.status === "running") queue.done(item.id, [], requestId);
  } finally {
    unP();
    unD();
    const i = transferUnlisten.indexOf(unP);
    if (i >= 0) transferUnlisten.splice(i, 2);
  }
}

/** Enqueue a batch while keeping the existing progress overlay lifecycle. */
async function runTransfer(
  phase: "upload" | "download",
  start: (requestId: string, speedLimitKbps: number) => Promise<void>,
): Promise<void> {
  queue.enqueue({
    phase,
    name: phase === "upload" ? "上传" : "下载",
    start,
    onStart: (itemId, registerDone) => {
      const item = queue.items.value.find((entry) => entry.id === itemId);
      if (!item) return;
      registerDone((id, errors) => {
        if (id !== itemId || transfer.value?.requestId !== item.requestId) return;
        transfer.value = {
          ...transfer.value, done: true, errors,
          currentFile: item.currentFile, fileIndex: item.fileIndex, fileCount: item.fileCount,
          bytesDone: item.bytesDone, bytesTotal: item.bytesTotal,
        };
      });
      transfer.value = {
        phase, currentFile: "准备中…", fileIndex: 0, fileCount: 0, bytesDone: 0,
        bytesTotal: 0, errors: [], done: false, startTime: item.startedAt ?? Date.now(),
        requestId: item.requestId ?? "",
      };
    },
    onRequest: (itemId, requestId) => {
      pendingTransfers.set(itemId, { itemId, start });
      itemRequests.set(itemId, requestId);
    },
  });
  selected.value = new Set();
}

async function handleUpload(): Promise<void> {
  const picked = await open({ multiple: true, title: "选择要上传的文件" });
  if (!picked) return;
  const paths = Array.isArray(picked) ? picked : [picked];
  if (paths.length === 0) return;
  await runTransfer("upload", (rid, speed) => uploadFiles(props.sessionId, paths, currentPath.value, rid, speed));
}

async function handleDownload(): Promise<void> {
  if (selectedFileEntries.value.length === 0) {
    toast("请先勾选要下载的文件或文件夹", { type: "warning" });
    return;
  }
  const dest = await open({ directory: true, title: "选择保存位置" });
  if (!dest) return;
  const destDir = typeof dest === "string" ? dest : Array.isArray(dest) ? dest[0] : "";
  if (!destDir) return;
  const paths = selectedFileEntries.value.map((e) => e.path);
  await runTransfer("download", (rid, speed) => downloadFiles(props.sessionId, paths, destDir, rid, speed));
}

function closeTransfer(): void {
  transferUnlisten.forEach((u) => u());
  transferUnlisten = [];
  transfer.value = null;
}

function onCancelTransfer(): void {
  const t = transfer.value;
  if (!t) return;
  const item = queue.items.value.find((entry) => entry.requestId === t.requestId);
  if (item) queue.cancel(item.id);
  // 取消是浮层的终态：队列不会为取消触发 onDone（过期完成事件也不应覆盖
  // 状态），所以这里自己收尾，否则 done 永远 false、没有关闭按钮、tick 不停。
  t.done = true;
  t.errors = [...t.errors, "已取消"];
}

// 传输进行中每秒走一次 tick；done 后停表（elapsed 冻结在完成时刻）。
watch(
  () => [transfer.value?.done ?? true, transfer.value?.startTime ?? 0] as const,
  ([done]) => {
    if (done || !transfer.value) {
      if (tickTimer) {
        clearInterval(tickTimer);
        tickTimer = null;
      }
      return;
    }
    tickNow.value = Date.now();
    if (!tickTimer) {
      tickTimer = setInterval(() => {
        tickNow.value = Date.now();
      }, 1000);
    }
  },
);

function formatClock(epochMs: number): string {
  if (!epochMs) return "—";
  const d = new Date(epochMs);
  return [d.getHours(), d.getMinutes(), d.getSeconds()]
    .map((n) => String(n).padStart(2, "0"))
    .join(":");
}

function formatSize(bytes: number): string {
  return bytes === 0 ? "—" : formatBytes(bytes);
}

/** Derive a short type label from the file name extension. */
function fileType(name: string, isDir: boolean): string {
  if (isDir) return "目录";
  const dot = name.lastIndexOf(".");
  if (dot <= 0 || dot === name.length - 1) return "文件";
  const ext = name.slice(dot + 1).toLowerCase();
  const map: Record<string, string> = {
    sh: "Shell", bash: "Shell", py: "Python", rb: "Ruby", pl: "Perl",
    js: "JS", ts: "TS", jsx: "JSX", tsx: "TSX", vue: "Vue", svelte: "Svelte",
    rs: "Rust", go: "Go", java: "Java", kt: "Kotlin", c: "C", cpp: "C++",
    h: "Header", cs: "C#", swift: "Swift", php: "PHP", lua: "Lua",
    html: "HTML", htm: "HTML", css: "CSS", scss: "SCSS", less: "Less",
    json: "JSON", yaml: "YAML", yml: "YAML", toml: "TOML", xml: "XML",
    md: "Markdown", txt: "文本", log: "日志", csv: "CSV", sql: "SQL",
    gz: "压缩", zip: "压缩", tar: "压缩", tgz: "压缩", "7z": "压缩", rar: "压缩",
    png: "图片", jpg: "图片", jpeg: "图片", gif: "图片", svg: "图片", webp: "图片", ico: "图片",
    mp3: "音频", wav: "音频", flac: "音频", aac: "音频", ogg: "音频",
    mp4: "视频", mkv: "视频", avi: "视频", mov: "视频", webm: "视频",
    pdf: "PDF", doc: "Word", docx: "Word", xls: "Excel", xlsx: "Excel",
    ppt: "PPT", pptx: "PPT",
    conf: "配置", cfg: "配置", ini: "配置", env: "配置", service: "配置",
    pem: "证书", key: "证书", crt: "证书", cert: "证书",
    dockerfile: "Docker", gitignore: "Git",
  };
  return map[ext] || ext.toUpperCase();
}

/** Format a Unix timestamp (seconds) to a readable local time string. */
function formatTime(ts: number): string {
  if (!ts) return "-";
  const d = new Date(ts * 1000);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** Truncate a permissions string (e.g. "drwxr-xr-x") to fit. */
function truncatePerm(p: string): string {
  if (p.length <= 10) return p;
  return p.slice(0, 10);
}

const currentTransferItem = computed(() => queue.items.value.find((item) => item.requestId === transfer.value?.requestId));
const canRetryTransfer = computed(() => {
  const item = currentTransferItem.value;
  return !!item && (item.status === "failed" || item.status === "cancelled");
});
function retryTransfer(): void {
  const item = currentTransferItem.value;
  if (!item) return;
  queue.retry(item.id);
  transfer.value = {
    ...transfer.value!, done: false, errors: [], currentFile: "等待重试…", requestId: "",
  };
}

const pctDone = computed(() => {
  const t = transfer.value;
  if (!t || t.bytesTotal <= 0) return 0;
  return Math.min(100, Math.round((t.bytesDone / t.bytesTotal) * 100));
});

const elapsed = computed(() => {
  const t = transfer.value;
  if (!t || t.startTime <= 0) return 0;
  return (tickNow.value - t.startTime) / 1000;
});

const speed = computed(() => (elapsed.value > 1 ? (transfer.value?.bytesDone ?? 0) / elapsed.value : 0));

const remaining = computed(() => {
  const t = transfer.value;
  const sp = speed.value;
  return sp > 0 && t !== null && t.bytesTotal > 0 ? (t.bytesTotal - t.bytesDone) / sp : Infinity;
});

// ── 同步终端目录 ──
const syncBusy = ref(false);

/** 同一 connectionId 下正在连接的活动终端；没有就不显示同步入口。 */
const linkedTerminalSessionId = computed(() => {
  if (props.source !== "ssh" || !props.connectionId) return undefined;
  return sessions.tabs.find(
    (t) =>
      t.connectionId === props.connectionId &&
      t.type === "terminal" &&
      t.status === "connected" &&
      !!t.sessionId,
  )?.sessionId;
});

/** 读取同一连接活动终端的远端 cwd 并跳转。探针由 TerminalPanel 注册，
 *  复用拖拽上传的哨兵通道（3s 超时）；只在用户点按钮时触发，避免在用户
 *  正输入命令时往 PTY 插一条查询。 */
// 自动跟随：开启后监听同连接活动终端的 OSC 7 目录变化。
watch(
  () => {
    const sid = linkedTerminalSessionId.value;
    return sid ? terminalOscCwd[sid] : undefined;
  },
  (path) => {
    if (!path || syncBusy.value || !getSftpFollowCwd()) return;
    navigateTo(path);
  },
);

async function syncWithTerminal(): Promise<void> {
  const sid = linkedTerminalSessionId.value;
  if (!sid || syncBusy.value) return;
  syncBusy.value = true;
  try {
    const path = await requestTerminalCwd(sid);
    if (!path) {
      toast("未能读取终端当前目录（终端可能正忙，或 shell 不支持 $PWD）", { type: "warning" });
      return;
    }
    navigateTo(path);
  } finally {
    syncBusy.value = false;
  }
}
</script>

<template>
  <div
    ref="panelEl"
    class="sftp-panel"
    :class="{ 'full-height': fullHeight, 'is-drop-active': fileDropActive }"
  >
    <!-- Toolbar -->
    <div class="toolbar">
      <MyIconButton
        title="后退"
        class="nav-btn"
        label="后退"
        size="14"
        name="Back"
        :disabled="historyIndex <= 0"
        @click="goBack"
      />
      <MyIconButton
        title="前进"
        class="nav-btn"
        label="前进"
        size="14"
        name="Right"
        :disabled="historyIndex >= history.length - 1"
        @click="goForward"
      />
      <MyIconButton
        title="上级目录" class="nav-btn" label="上级目录" size="14" name="Top" @click="goUp" />
      <MyIconButton
        title="刷新" class="nav-btn" label="刷新" size="14" name="RefreshRight" @click="loadDir(currentPath)" />
      <MyIconButton
        v-if="linkedTerminalSessionId"
        title="跳转到同一连接终端的当前目录"
        class="nav-btn"
        label="同步终端目录"
        size="14"
        name="Aim"
        :disabled="syncBusy"
        @click="syncWithTerminal"
      />
      <div class="toolbar-sep" />
      <MyIconButton
        title="新建文件夹"
        class="nav-btn"
        label="新建文件夹"
        size="14"
        name="FolderAdd"
        @click="showMkdir = !showMkdir"
      />
      <template v-if="source === 'ssh'">
        <div class="toolbar-sep" />
        <MyIconButton
          title="上传文件（可多选）"
          class="nav-btn"
          label="上传文件（可多选）"
          size="14"
          name="Upload"
          @click="handleUpload"
        />
        <MyIconButton
          :title="
            selectedFileEntries.length > 0
              ? `下载 ${selectedFileEntries.length} 个选中文件`
              : '下载选中文件（先勾选文件）'
          "
          class="nav-btn"
          :label="
            selectedFileEntries.length > 0
              ? `下载 ${selectedFileEntries.length} 个选中文件`
              : '下载选中文件（先勾选文件）'
          "
          size="14"
          name="Download"
          :disabled="selectedFileEntries.length === 0"
          @click="handleDownload"
        >
          <MyBadge
            v-if="selectedFileEntries.length > 0"
            class="nav-count"
            type="primary"
            :value="selectedFileEntries.length"
          />
        </MyIconButton>
      </template>
    </div>

    <!-- Path Bar -->
    <div class="path-bar">
      <!-- Terminal/server prefix — reinforces "remote filesystem" vs sidebar's local tree -->
      <svg
        class="term-glyph"
        width="13"
        height="13"
        viewBox="0 0 16 16"
        fill="none"
        stroke="var(--text-muted)"
        stroke-width="1.2"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <polyline points="4 5 7 8 4 11" />
        <line x1="9" y1="11" x2="12" y2="11" />
      </svg>
      <MyInput
        v-model="currentPath"
        bare
        size="small"
        class="path-input"
        @keydown.enter="navigateTo(currentPath)"
      />
    </div>

    <!-- Mkdir Input -->
    <div v-if="showMkdir" class="mkdir-bar">
      <MyInput
        ref="mkdirInputRef"
        v-model="newFolderName"
        bare
        size="small"
        class="mkdir-input"
        placeholder="文件夹名称"
        @keydown.enter="handleMkdir"
        @keydown.esc="showMkdir = false"
      />
      <MyButton variant="primary" size="small" @click="handleMkdir">创建</MyButton>
    </div>

    <!-- Column Headers -->
    <div class="column-headers">
      <span v-if="source === 'ssh'" class="hdr-check" />
      <span class="hdr-icon" />
      <button type="button" class="hdr-sort hdr-name" @click="toggleSort('name')">
        名称<span class="sort-ind">{{ sortIndicator("name") }}</span>
      </button>
      <button type="button" class="hdr-sort hdr-size" @click="toggleSort('size')">
        大小<span class="sort-ind">{{ sortIndicator("size") }}</span>
      </button>
      <button type="button" class="hdr-sort hdr-type" @click="toggleSort('type')">
        类型<span class="sort-ind">{{ sortIndicator("type") }}</span>
      </button>
      <button type="button" class="hdr-sort hdr-mtime" @click="toggleSort('modified')">
        修改时间<span class="sort-ind">{{ sortIndicator("modified") }}</span>
      </button>
      <span class="hdr-perm">权限</span>
      <span class="hdr-actions" />
    </div>

    <!-- File List（虚拟滚动：行高固定 28px，只渲染可视区 ± 缓冲） -->
    <div class="file-list" ref="fileListRef" @scroll="onFileScroll">
      <div v-if="loading" class="list-note">
        <MySpinner :size="16" />
        加载中...
      </div>
      <div v-else-if="error" class="list-note error-note">{{ error }}</div>
      <template v-else>
        <div class="file-virtual" :style="{ height: `${virtualWindow.totalHeight}px` }">
          <div class="file-virtual-window" :style="{ transform: `translateY(${virtualWindow.offsetY}px)` }">
        <div
          v-for="entry in virtualWindow.items"
          :key="entry.path"
          class="file-row"
          :class="{ selected: selected.has(entry.path) }"
          @dblclick="onEntryDoubleClick(entry)"
        >
          <!-- Checkbox — files only (folders aren't transferable, files-only contract). -->
          <span v-if="source === 'ssh'" class="col-check">
            <MyCheckbox
              v-if="!entry.is_dir"
              class="row-check"
              :model-value="selected.has(entry.path)"
              @click.stop
              @update:model-value="toggleSelected(entry.path)"
            />
          </span>
          <!-- Icon — dirs use accent-primary (blue), files a neutral muted glyph,
              so SFTP and SSH tabs read as one surface. -->
          <span class="col-icon" :class="entry.is_dir ? 'is-dir' : 'is-file'">
            <MyIcon :size="entry.is_dir ? 15 : 14" :icon="entry.is_dir ? 'Folder' : 'Document'" />
          </span>
          <!-- Name — dirs get accent-primary color + medium weight to match the
              SSH visual grammar (accent = navigable/interactive). -->
          <span class="col-name" :class="{ 'is-dir': entry.is_dir }">{{ entry.name }}</span>
          <!-- Size — right-aligned. Directories show dash. tabular-nums keeps the column aligned. -->
          <span class="col-size" :class="{ 'is-dir': entry.is_dir }">
            {{ entry.is_dir ? "—" : formatSize(entry.size) }}
          </span>
          <!-- Type — subtle text label (no badge). -->
          <span class="col-type" :class="{ 'is-dir': entry.is_dir }">{{ fileType(entry.name, entry.is_dir) }}</span>
          <!-- Modified — monospace for alignment -->
          <span class="col-mtime">{{ entry.modified ? formatTime(Number(entry.modified)) : "—" }}</span>
          <!-- Permissions — monospace, dimmer -->
          <span class="col-perm">{{ entry.permissions ? truncatePerm(entry.permissions) : "—" }}</span>
          <!-- Actions -->
          <span class="col-actions">
            <button type="button" class="row-action rename" title="重命名" aria-label="重命名" @click.stop="openRenameDialog(entry)">
              <MyIcon :size="12" name="Edit" />
            </button>
            <button type="button" class="row-action delete" title="删除" aria-label="删除" @click.stop="handleDelete(entry)">
              <MyIcon :size="13" name="Close" />
            </button>
          </span>
        </div>
          </div>
        </div>
        <div v-if="entries.length === 0" class="list-note">空目录</div>
      </template>
    </div>

    <!-- Transfer overlay — 4-row layout matching ZmodemProgressOverlay -->
    <div v-if="transfer" class="transfer-overlay">
      <!-- Row 1: direction + filename + cancel/close -->
      <div class="tx-row1">
        <div class="tx-left">
          <span class="tx-arrow">{{ transfer.phase === "upload" ? "↑" : "↓" }}</span>
          <span class="tx-label">
            {{ transfer.done ? (transfer.errors.length ? (transfer.phase === "upload" ? "上传结束" : "下载结束") : (transfer.phase === "upload" ? "上传完成" : "下载完成")) : (transfer.phase === "upload" ? "SFTP 上传" : "SFTP 下载") }}
          </span>
          <span v-if="transfer.fileCount > 1" class="tx-count">
            {{ Math.min(transfer.fileIndex + (transfer.done ? 0 : 1), transfer.fileCount) }}/{{ transfer.fileCount }}
          </span>
          <span class="tx-file">{{ transfer.currentFile || "准备中…" }}</span>
          <span v-if="queuedCount > 0" class="tx-count">另有 {{ queuedCount }} 个排队</span>
        </div>
        <MyButton v-if="transfer.done" variant="primary" size="small" @click="closeTransfer">关闭</MyButton>
        <MyButton v-else variant="danger" size="small" @click="onCancelTransfer">取消</MyButton>
        <MyButton v-if="queuedCount > 0" variant="secondary" size="small" @click="cancelQueued">取消排队</MyButton>
        <MyButton v-if="transfer.done" size="small" :disabled="!canRetryTransfer" @click="retryTransfer">重试</MyButton>
      </div>

      <!-- Row 2: progress bar -->
      <MyProgress class="tx-bar" :percentage="pctDone" :stroke-width="8" :show-text="false" />

      <!-- Row 3: bytes + percent + speed -->
      <div class="tx-row3">
        <span>
          {{ formatSize(transfer.bytesDone) }} / {{ formatSize(transfer.bytesTotal) }}<template v-if="transfer.bytesTotal > 0"> ({{ formatPercent(pctDone) }})</template>
        </span>
        <span class="tx-num">{{ speed >= 1 ? formatRate(speed) : "—" }}</span>
      </div>

      <div class="tx-row4">
        <span>开始 {{ formatClock(transfer.startTime) }}</span>
        <span>已用 {{ formatDuration(elapsed) }}</span>
        <span>剩余 {{ transfer.done ? "—" : formatDuration(remaining) }}</span>
      </div>

      <!-- Errors (only when done) -->
      <div v-if="transfer.done && transfer.errors.length > 0" class="tx-errors">
        <div v-for="(er, i) in transfer.errors.slice(0, 3)" :key="i">• {{ er }}</div>
        <div v-if="transfer.errors.length > 3">…等 {{ transfer.errors.length }} 个错误</div>
      </div>
    </div>

    <RemoteEditorDialog
      v-model="editorOpen"
      :session-id="sessionId"
      :source="source"
      :path="editorPath"
      :connection-name="`${source === 'ftp' ? 'FTP' : 'SFTP'} ${sessionId}`"
      :load-file="loadRemoteText"
      :save-file="saveRemoteText"
      @saved="onEditorSaved"
    />

    <!-- Disconnected overlay — shown when the SSH channel dies.
        Covers the file list so the user can't interact with a dead session. -->
    <div v-if="status === 'disconnected' || status === 'error'" class="dead-overlay">
      <span class="dead-text">{{ status === "error" ? "连接失败" : "连接已断开" }}</span>
      <MyButton variant="primary" @click="emit('reconnect')">重新连接</MyButton>
    </div>
  </div>
</template>

<style scoped>
.sftp-panel {
  position: relative;
  width: 360px;
  min-width: 360px;
  /* 会话框内不再叠第二层玻璃：默认透明，让 .shell-work 的
     --surface-translucent 透出（与终端同一表面）。 */
  background: transparent;
  border-left: 1px solid var(--border-default);
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

.sftp-panel.full-height {
  width: 100%;
  min-width: 0;
  border-left: none;
}

/* 拖入本地文件时的落点提示：虚线内描边，不影响布局。 */
.sftp-panel.is-drop-active {
  outline: 2px dashed var(--accent-primary);
  outline-offset: -4px;
}

/* ─── 工具条 ─── */
.toolbar {
  padding: 6px 8px;
  border-bottom: 1px solid var(--border-default);
  display: flex;
  align-items: center;
  gap: 2px;
  flex-wrap: wrap;
  flex-shrink: 0;
}

/* 工具栏导航钮：外观（悬停/按下/禁用/焦点环）由 MyIconButton 承担，
   这里只保留工具栏密度与「禁用时明显变淡」的额外弱化
   （库的 disabled 只降色，导航类按钮需要更强的不可用暗示）。 */
.nav-btn {
  padding: 5px 6px;
  color: var(--text-secondary);
}

.nav-btn:hover:not(:disabled) {
  background: var(--bg-surface-hover);
  color: var(--text-primary);
  border-color: var(--border-default);
}

.nav-btn:disabled {
  opacity: 0.35;
}

.nav-count {
  margin-left: 2px;
  font-size: var(--fs-2xs);
}

.toolbar-sep {
  width: 1px;
  height: 20px;
  background: var(--border-default);
  margin: 0 4px;
}

/* ─── 路径条 ─── */
.path-bar {
  padding: 5px 8px;
  border-bottom: 1px solid var(--border-default);
  display: flex;
  align-items: center;
  gap: 6px;
  flex-shrink: 0;
}

.term-glyph {
  flex-shrink: 0;
}

/* 路径栏：外观由 MyInput 的 bare+small 承担，这里只留布局与等宽字体
   （路径是代码性文本，比例字体会让 / 与数字对不齐）。 */
.path-input {
  flex: 1;
  min-width: 0;
  font-family: "JetBrains Mono", "Cascadia Code", "Fira Code", ui-monospace, monospace;
  letter-spacing: -0.01em;
}

/* ─── 新建目录条 ─── */
.mkdir-bar {
  padding: 5px 8px;
  border-bottom: 1px solid var(--border-default);
  display: flex;
  align-items: center;
  gap: 4px;
  flex-shrink: 0;
}

.mkdir-input {
  flex: 1;
  min-width: 0;
}

/* ─── 列头 ─── */
.column-headers {
  display: flex;
  align-items: center;
  padding: 6px 10px 6px 12px;
  border-bottom: 1px solid var(--border-subtle);
  font-size: var(--fs-2xs);
  font-weight: 600;
  letter-spacing: 0.06em;
  text-transform: uppercase;
  color: var(--text-muted);
  gap: 10px;
  user-select: none;
  flex-shrink: 0;
}

.hdr-check {
  width: 18px;
  flex-shrink: 0;
}

.hdr-icon {
  width: 20px;
  flex-shrink: 0;
}

.hdr-name {
  flex: 1;
  min-width: 0;
}

/* 可排序的表头：按钮语义，但外观与普通列头一致。 */
.hdr-sort {
  appearance: none;
  border: 0;
  background: transparent;
  padding: 0;
  font: inherit;
  color: inherit;
  cursor: pointer;
  white-space: nowrap;
}

.hdr-sort:hover {
  color: var(--accent-primary);
}

.sort-ind {
  margin-left: 2px;
  font-size: var(--fs-2xs);
}

.hdr-size {
  width: 64px;
  text-align: right;
  flex-shrink: 0;
}

.hdr-type {
  width: 50px;
  text-align: center;
  flex-shrink: 0;
}

.hdr-mtime {
  width: 110px;
  text-align: right;
  flex-shrink: 0;
}

.hdr-perm {
  width: 76px;
  text-align: right;
  flex-shrink: 0;
}

.hdr-actions {
  width: 52px;
  flex-shrink: 0;
}

/* ─── 文件列表 ─── */
.file-list {
  flex: 1;
  overflow-y: auto;
}

/* 虚拟滚动的两层容器：外层撑出总高度，内层按 translateY 定位到可视区。 */
.file-virtual {
  position: relative;
}

.file-virtual-window {
  position: absolute;
  top: 0;
  left: 0;
  right: 0;
}

.list-note {
  padding: 24px;
  text-align: center;
  color: var(--text-muted);
  font-size: var(--fs-xs);
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 8px;
}

.error-note {
  color: var(--error);
}

.file-row {
  height: 28px;
  box-sizing: border-box;
  padding: 5px 10px 5px 12px;
  display: flex;
  align-items: center;
  gap: 10px;
  font-size: var(--fs-xs);
  cursor: pointer;
  color: var(--text-primary);
  transition: background var(--duration-fast) var(--ease-in-out);
}

.file-row:hover:not(.selected) {
  background: var(--bg-surface-hover);
}

.file-row.selected {
  background: var(--accent-primary-muted);
}

.col-check {
  width: 18px;
  flex-shrink: 0;
  display: flex;
  align-items: center;
}

/* 复选框本体与强调色由 MyCheckbox 承担，这里只留行内对齐。 */
.row-check {
  margin: 0;
}

.col-icon {
  width: 20px;
  flex-shrink: 0;
  display: flex;
  align-items: center;
  justify-content: center;
}

.col-icon.is-dir {
  color: var(--accent-primary);
}

.col-icon.is-file {
  color: var(--text-tertiary);
}

.col-name {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: var(--fs-xs);
  letter-spacing: 0.01em;
}

.col-name.is-dir {
  color: var(--accent-primary);
  font-weight: 500;
}

.col-size {
  width: 64px;
  text-align: right;
  flex-shrink: 0;
  color: var(--text-secondary);
  font-size: var(--fs-2xs);
  font-variant-numeric: tabular-nums;
}

.col-size.is-dir {
  color: var(--text-muted);
}

.col-type {
  width: 50px;
  text-align: center;
  flex-shrink: 0;
  font-size: var(--fs-2xs);
  letter-spacing: 0.02em;
  color: var(--text-tertiary);
}

.col-type.is-dir {
  color: var(--accent-secondary);
}

.col-mtime {
  width: 110px;
  text-align: right;
  flex-shrink: 0;
  color: var(--text-secondary);
  font-size: var(--fs-2xs);
  font-family: "JetBrains Mono", "Cascadia Code", "Fira Code", ui-monospace, monospace;
  font-variant-numeric: tabular-nums;
  letter-spacing: -0.01em;
}

.col-perm {
  width: 76px;
  text-align: right;
  flex-shrink: 0;
  color: var(--text-muted);
  font-size: var(--fs-2xs);
  font-family: "JetBrains Mono", "Cascadia Code", "Fira Code", ui-monospace, monospace;
  letter-spacing: -0.02em;
}

.col-actions {
  width: 52px;
  flex-shrink: 0;
  display: flex;
  align-items: center;
  gap: 4px;
  justify-content: flex-end;
}

.row-action {
  width: 24px;
  height: 24px;
  padding: 0;
  border: none;
  border-radius: var(--radius-sm);
  background: transparent;
  color: var(--text-secondary);
  cursor: pointer;
  line-height: 1;
  display: flex;
  align-items: center;
  justify-content: center;
  transition:
    color var(--duration-fast) var(--ease-in-out),
    background var(--duration-fast) var(--ease-in-out);
}

.row-action:hover,
.row-action:focus-visible {
  color: var(--text-primary);
  background: var(--bg-surface-hover);
}

.row-action.delete:hover,
.row-action.delete:focus-visible {
  color: var(--error);
  background: var(--error-muted);
}

.row-action:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: -2px;
}

/* ─── 传输浮层 ─── */
.transfer-overlay {
  position: absolute;
  left: 12px;
  right: 12px;
  bottom: 12px;
  background: var(--glass-bg-popup);
  border: 1px solid var(--glass-border);
  border-radius: var(--radius-lg);
  box-shadow: var(--glass-highlight), var(--shadow-lg);
  backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  -webkit-backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  padding: 8px 16px 10px;
  font-size: var(--fs-xs);
  font-family: "Cascadia Code", Consolas, monospace;
  z-index: 10;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.tx-row1 {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 12px;
}

.tx-left {
  display: flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
}

.tx-arrow {
  color: var(--accent-primary);
  font-size: var(--fs-lg);
  line-height: 1;
}

.tx-label {
  color: var(--success);
  font-weight: 600;
  white-space: nowrap;
}

.tx-count {
  color: var(--text-tertiary);
  white-space: nowrap;
}

.tx-file {
  color: var(--text-secondary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.tx-bar :deep(.my-progress__bar) {
  background: var(--bg-surface-active);
  border-radius: 4px;
}

@media (prefers-reduced-motion: reduce) {
  .tx-bar :deep(.my-progress__inner) {
    transition: none !important;
  }
}

html.motion-off .tx-bar :deep(.my-progress__inner) {
  transition: none !important;
}

.tx-row3 {
  display: flex;
  justify-content: space-between;
  gap: 12px;
  color: var(--text-secondary);
  font-variant-numeric: tabular-nums;
}

.tx-row3 > span,
.tx-row4 > span {
  text-align: right;
}

.tx-row4 {
  display: flex;
  justify-content: space-between;
  gap: 12px;
  color: var(--text-tertiary);
  font-size: var(--fs-2xs);
  font-variant-numeric: tabular-nums;
}

.tx-num {
  text-align: right;
}

.tx-errors {
  color: var(--error);
  max-height: 42px;
  overflow-y: auto;
  line-height: 1.4;
}

/* ─── 断连浮层 ─── */
.dead-overlay {
  position: absolute;
  inset: 0;
  background: var(--scrim);
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 12px;
  z-index: 15;
}

.dead-text {
  color: var(--text-secondary);
  font-size: var(--fs-sm);
}
</style>
