// 终端面板：装配 xterm 生命周期、ZMODEM、拖拽上传、搜索、外观与动作。
// 所有跨会话 / 可测试的逻辑都在 composables 里；本文件只保留 props/emit、
// 与业务耦合的键盘处理、广播尺寸同步和模板。
<script setup lang="ts">
import { MyButton, MyDialog, MyIcon, confirmDialog, toast } from "myui";
import { save } from "@tauri-apps/plugin-dialog";
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import type { FitAddon } from "@xterm/addon-fit";
import type { SearchAddon } from "@xterm/addon-search";
import type { Terminal } from "@xterm/xterm";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { addCommandHistory, auditRecordCommand, localResize, localSend, onSshOutput, sshResize, sshSend, telnetResize, telnetSend, serialResize, serialSend, writeExportFile } from "@/api";
import { useTerminalMacro } from "@/composables/useTerminalMacro";
import type { ConnType, Tab } from "@/api";
import type { RendererBackend } from "@/composables/useRendererPref";
import { recordKeystroke } from "@/utils/cmd-buffer";
import { refreshCommandHistory, registerCwdProbe, unregisterCwdProbe } from "@/store/sessions";
import { ui } from "@/store/ui";
import { terminalFontSize } from "@/composables/useTerminalFont";
import { useDropUpload } from "@/composables/useDropUpload";
import { useTerminalSearch } from "@/composables/useTerminalSearch";
import { createXtermSession } from "@/composables/useXtermSession";
import { useTerminalAppearance } from "@/composables/useTerminalAppearance";
import { useTerminalActions } from "@/composables/useTerminalActions";
import { useZmodemSession } from "@/composables/useZmodemSession";
import CommandBar from "./CommandBar.vue";
import MacroRecorder from "./MacroRecorder.vue";
import TerminalDropOverlay from "./TerminalDropOverlay.vue";
import TerminalSearchBar from "./TerminalSearchBar.vue";
import ZmodemProgressOverlay from "./ZmodemProgressOverlay.vue";
import "@xterm/xterm/css/xterm.css";

const props = withDefaults(
  defineProps<{
    tabId: string;
    sessionId: string;
    connType?: ConnType;
    connectionId: string;
    fontOverride?: string;
    rendererBackend: RendererBackend;
    broadcastTargets: string[];
    active: boolean;
    status?: Tab["status"];
    connectionName?: string;
    reconnectSnapshot?: string;
    commandBar?: boolean;
    inputEnabled?: boolean;
    resizeEnabled?: boolean;
  }>(),
  { commandBar: true, inputEnabled: true, resizeEnabled: true },
);

const emit = defineEmits<{
  (e: "terminal-ready", sessionId: string, term: Terminal): void;
  (e: "terminal-gone", sessionId: string): void;
  (e: "reconnect"): void;
  (e: "snapshot-consumed"): void;
  (e: "disconnected"): void;
  (e: "open-quick-commands-manage", connectionId: string): void;
}>();

// ── 非响应式句柄：xterm/插件实例一律用普通 let，禁止进响应式系统 ──
const containerRef = ref<HTMLDivElement | null>(null);
let term: Terminal | null = null;
let fitAddon: FitAddon | null = null;
let searchAddon: SearchAddon | null = null;
let disposeFn: (() => void) | null = null;
/** 当前是否没有活动终端生命周期（ZMODEM 的迟到提示据此收声）。 */
let terminalClosed = true;

// 命令历史击键缓冲。非响应式 —— 每次击键都不能触发重渲染。
const cmdBufRef = { current: "" };
const ansiEscRef = { current: false };

// Route send/resize to the ssh_* or local_* backend depending on the tab's
// connection type. Read live from props so the closures bound in setupTerminal
// always hit the right backend (connType is fixed per tab in practice).
const isSsh = (): boolean => props.connType === "ssh" || props.connType === "sftp";
const sendTo = (sid: string, data: string): Promise<void> => {
  if (props.connType === "local") return localSend(sid, data);
  if (props.connType === "telnet") return telnetSend(sid, data);
  if (props.connType === "serial") return serialSend(sid, data);
  return sshSend(sid, data);
};
const resizeTo = (sid: string, cols: number, rows: number): Promise<void> => {
  if (props.connType === "local") return localResize(sid, cols, rows);
  if (props.connType === "telnet") return telnetResize(sid, cols, rows);
  if (props.connType === "serial") return serialResize(sid, cols, rows);
  return sshResize(sid, cols, rows);
};
const macro = useTerminalMacro({
  send: async (command) => {
    if (props.inputEnabled === false) throw new Error("终端输入已禁用");
    const targets = props.broadcastTargets.length > 0 ? props.broadcastTargets : [props.sessionId];
    await Promise.allSettled(targets.map((targetSid) => sendTo(targetSid, command)));
  },
});

// ── ZMODEM 会话（原生 Rust 通道）──
let cwdProbeImpl: (() => Promise<string | null>) | null = null;
const dropUpload = useDropUpload({
  getSessionId: () => props.sessionId,
  isLocalTerminal: () => !isSsh(),
  isZmodemActive: () => zmodem.isActive(),
  sendTo,
  probeRemoteCwd: () => (cwdProbeImpl ? cwdProbeImpl() : Promise.resolve(null)),
});
const {
  fileDropActive,
  dropPreparing,
  dropTransfer,
  dropTickNow,
  pendingDrop,
  capsUnavailable,
  dragZmodemActive,
  panelEl,
} = dropUpload;

const zmodem = useZmodemSession({
  getSessionId: () => props.sessionId,
  write: (message) => term?.write(message),
  isClosed: () => terminalClosed,
  takeAutoUploadPaths: () => dropUpload.takeAutoUploadPaths(),
  isDragZmodemActive: () => dragZmodemActive.value,
  clearDragZmodem: () => { dragZmodemActive.value = false; },
});
const zmodemStatus = zmodem.status;

// ── 搜索 / 外观 / 动作 ──
const search = useTerminalSearch(
  () => searchAddon,
  () => term,
);
const { open: searchOpen, query: searchQuery, miss: searchMiss, openSearch, closeSearch, step: searchStep } = search;

const { terminalTheme, fontFamily, refitAfterFontSettle } = useTerminalAppearance({
  getFontOverride: () => props.fontOverride,
  getTerm: () => term,
  getFitAddon: () => fitAddon,
  getContainer: () => containerRef.value,
  getSessionId: () => props.sessionId,
  resizeTo,
});

const { screenshotCapturing, handleScreenshot } = useTerminalActions({
  getTerm: () => term,
  getSessionId: () => props.sessionId,
  getConnectionName: () => props.connectionName,
  sendTo,
});

let xtermSession: ReturnType<typeof createXtermSession> | null = null;
const recording = ref(false);

async function saveTerminalText(text: string, suffix: string): Promise<void> {
  const path = await save({
    defaultPath: `myshell-terminal-${Date.now()}${suffix}`,
    filters: [{ name: "文本文件", extensions: ["txt"] }],
  });
  if (!path) return;
  try {
    await writeExportFile(path, text);
    toast(`已保存：${path}`, { type: "success" });
  } catch (e) {
    toast(`保存失败: ${e}`, { type: "error" });
  }
}

async function handleExportBuffer(): Promise<void> {
  if (!xtermSession) return;
  await saveTerminalText(xtermSession.exportBufferText(), ".txt");
}

async function handleToggleRecording(): Promise<void> {
  if (!xtermSession) return;
  if (!recording.value) {
    xtermSession.startRecording();
    recording.value = true;
    toast("已开始录制终端输出，再次点击按钮停止", { type: "info" });
    return;
  }
  const text = xtermSession.stopRecording();
  recording.value = false;
  await saveTerminalText(text, "-recording.txt");
}

// ── 终端生命周期：一次 setup = 旧版 [sessionId] effect 的一次运行 ──
function setupTerminal(): void {
  const container = containerRef.value;
  if (!container) return;

  const sid = props.sessionId;
  let closed = false;
  terminalClosed = false;
  let disposeZmodem: (() => void) | null = null;
  let dragEventUnlisten: UnlistenFn[] = [];
  let outputUnlisten: UnlistenFn | null = null;

  // xterm 实例与输出管道（渲染器、就绪门控、OSC 52、尺寸同步、输出订阅、
  // 哨兵过滤、cwd 探针）都在 createXtermSession；这里只保留与业务耦合的
  // 键盘处理、广播与命令历史。
  const session = createXtermSession({
    container,
    sessionId: sid,
    connType: props.connType,
    rendererBackend: props.rendererBackend,
    theme: terminalTheme.value,
    selectionBackground: terminalTheme.value.selectionBackground,
    fontFamily: fontFamily.value,
    fontSize: terminalFontSize.value,
    scrollback: ui.terminalScrollback,
    resizeTo: (targetSid, cols, rows) => resizeTo(targetSid, cols, rows).catch(() => {}),
    sendTo,
    openSearch,
    onClosed: () => emit("disconnected"),
  });
  const t = session.term;
  fitAddon = session.fitAddon;
  searchAddon = session.searchAddon;

  // 多行粘贴确认：xterm 默认把剪贴板内容直接送进 PTY。从网页复制的一段
  // 多行命令（教程 / 工单里很常见）会一次排进 shell 并逐行执行，rm -rf
  // 之类没有回头路。单行粘贴不打扰；多行先让人看一眼前几行再放行。
  const onPasteCapture = (event: ClipboardEvent): void => {
    const text = event.clipboardData?.getData("text") ?? "";
    const lines = text.split(/\r?\n/).filter((line) => line.trim().length > 0);
    if (lines.length < 2) return;
    event.preventDefault();
    event.stopPropagation();
    const preview = lines.slice(0, 4).join(" | ");
    void confirmDialog({
      title: "粘贴多行命令",
      message: `剪贴板包含 ${lines.length} 行内容，确认后一次性送进终端：${preview}${lines.length > 4 ? " …" : ""}`,
      type: "warning",
    }).then((ok) => {
      if (ok && !closed) t.paste(text);
    });
  };
  container.addEventListener("paste", onPasteCapture, true);

  // 输出仅用于识别密码提示；宏本身只采集 t.onData 的用户输入。
  void onSshOutput(sid, (data) => macro.observeOutput(data)).then((unlisten) => {
    if (closed) unlisten();
    else outputUnlisten = unlisten;
  }).catch(() => {});

  // Handle user input. In ZMODEM mode, swallow keystrokes so the user
  // can't corrupt the protocol stream by typing into the terminal.
  t.onData((data) => {
    if (zmodem.isActive() && data !== "\x03") return;
    if (zmodem.isActive() && data === "\x03") zmodem.cancel();
    if (props.inputEnabled === false || zmodem.isActive()) return;
    macro.input(data);
    const targets = props.broadcastTargets;
    const destinations = targets.length > 0 ? targets : [props.sessionId];
    void Promise.allSettled(destinations.map((targetSid) => sendTo(targetSid, data)));

    if (props.connectionId) {
      recordKeystroke(data, cmdBufRef, ansiEscRef, (cmd) => {
        if (isSsh()) zmodem.noteIntent(cmd);
        addCommandHistory(props.connectionId, cmd)
          .then(() => refreshCommandHistory(props.connectionId))
          .catch(() => {});
        void auditRecordCommand({
          createdAt: Date.now(),
          connectionId: props.connectionId,
          connectionName: props.connectionName || props.connectionId,
          source: "manual",
          command: cmd,
          exitCode: null,
          result: "命令已发送，退出码未知",
        }).catch(() => {});
      });
    }
  });

  // 容器尺寸变化 → 重排并把新尺寸推给远端。fit 的尺寸护栏在
  // createXtermSession.fit() 里（容器过小 / fit 抛错都直接放弃）。
  const resizeObserver = new ResizeObserver(() => {
    const size = session.fit();
    if (!size) return;
    if (props.resizeEnabled === false) return;
    resizeTo(props.sessionId, size.cols, size.rows).catch(() => {});
    for (const targetSid of props.broadcastTargets) {
      if (targetSid !== props.sessionId) resizeTo(targetSid, size.cols, size.rows).catch(() => {});
    }
  });
  resizeObserver.observe(container);

  // SFTP 面板的「同步终端目录」与拖拽上传共用 xterm 会话里的 cwd 探针。
  xtermSession = session;
  term = t;
  cwdProbeImpl = isSsh() ? session.probeRemoteCwd : null;
  if (isSsh()) registerCwdProbe(sid, session.probeRemoteCwd);
  if (isSsh()) disposeZmodem = zmodem.setup(sid);

  if (props.reconnectSnapshot) {
    t.write(props.reconnectSnapshot);
    t.write("\r\n\x1b[33m[—— 以上为重连前历史，连接已重建 ——]\x1b[0m\r\n");
    emit("snapshot-consumed");
  }

  emit("terminal-ready", sid, t);
  t.focus();
  const focusRetry = setTimeout(() => {
    if (!closed) t.focus();
  }, 150);

  const onWindowFocus = () => {
    if (props.active && !closed) t.focus();
  };
  window.addEventListener("focus", onWindowFocus);

  // 窗口级拖放事件订阅。Tauri 的 drag-drop 载荷是物理像素，落点判定
  // （DPR 换算）在 useDropUpload 里。
  void (async () => {
    if (!isSsh()) return;
    const { listen } = await import("@tauri-apps/api/event");
    const dragEvents: Array<[string, (e: never) => void]> = [
      ["tauri://drag-enter", dropUpload.dragHandlers.onDragEnter as (e: never) => void],
      ["tauri://drag-over", dropUpload.dragHandlers.onDragOver as (e: never) => void],
      ["tauri://drag-leave", dropUpload.dragHandlers.onDragLeave as (e: never) => void],
      ["tauri://drag-drop", dropUpload.dragHandlers.onDrop as (e: never) => void],
    ];
    const unlisteners = await Promise.all(
      dragEvents.map(([name, fn]) => listen(name, fn as (e: unknown) => void)),
    );
    if (closed) {
      unlisteners.forEach((u) => u());
      return;
    }
    dragEventUnlisten.push(...unlisteners);
  })();

  disposeFn = () => {
    closed = true;
    terminalClosed = true;
    xtermSession = null;
    recording.value = false;
    clearTimeout(focusRetry);
    dragEventUnlisten.forEach((u) => u());
    dragEventUnlisten = [];
    outputUnlisten?.();
    outputUnlisten = null;
    cwdProbeImpl = null;
    dropUpload.dispose();
    window.removeEventListener("focus", onWindowFocus);
    disposeZmodem?.();
    disposeZmodem = null;
    resizeObserver.disconnect();
    container.removeEventListener("paste", onPasteCapture, true);
    unregisterCwdProbe(sid);
    searchAddon = null;
    session.dispose();
    emit("terminal-gone", sid);
  };

  refitAfterFontSettle();
}

function teardownTerminal(): void {
  disposeFn?.();
  disposeFn = null;
  term = null;
  fitAddon = null;
}

// Active-tab transitions: refit on show and grab focus so the user can type
// immediately. Blur on hide so keystrokes don't leak to an invisible terminal.
function handleActiveChange(): void {
  const t = term;
  if (!t) return;
  if (props.active) {
    const container = containerRef.value;
    if (!container || container.clientWidth < 80 || container.clientHeight < 40) return;
    if (!t.element || !t.element.parentElement) return;
    try {
      fitAddon?.fit();
    } catch {
      return;
    }
    if (props.resizeEnabled !== false) {
      resizeTo(props.sessionId, t.cols, t.rows).catch(() => {});
      for (const targetSid of props.broadcastTargets) {
        if (targetSid !== props.sessionId) resizeTo(targetSid, t.cols, t.rows).catch(() => {});
      }
    }
    if (props.inputEnabled !== false) t.focus();
  } else {
    t.blur();
  }
}

watch(() => props.active, handleActiveChange);

// Broadcast membership change: push current cols to the other members.
// Gate on `active`: an inactive tab's cols may be stale / zero and would
// collapse everyone's COLUMNS.
function syncBroadcastDims(): void {
  if (!props.active) return;
  const t = term;
  if (!t || t.cols < 20) return;
  for (const targetSid of props.broadcastTargets) {
    if (targetSid !== props.sessionId) resizeTo(targetSid, t.cols, t.rows).catch(() => {});
  }
}

watch(() => [props.broadcastTargets.join(","), props.active] as const, syncBroadcastDims);

const showCommandBar = computed(() => props.commandBar);

function onZmodemCancel(): void {
  zmodem.cancel();
}

onMounted(() => {
  setupTerminal();
  handleActiveChange();
  syncBroadcastDims();
});

watch(
  () => props.sessionId,
  () => {
    teardownTerminal();
    macro.cancelPlayback();
    macro.stop();
    setupTerminal();
  },
);

onUnmounted(() => {
  teardownTerminal();
});
</script>

<template>
  <div class="terminal-panel" ref="panelEl">
    <div class="terminal-wrap">
      <div ref="containerRef" class="xterm-container" />
      <TerminalSearchBar
        v-if="searchOpen"
        :query="searchQuery"
        :miss="searchMiss"
        @update:query="searchQuery = $event"
        @step="searchStep($event)"
        @close="closeSearch()"
      />
      <ZmodemProgressOverlay v-if="isSsh()" :status="zmodemStatus" @cancel="onZmodemCancel" />
      <MacroRecorder
        :macro="macro"
        :disabled="!active || inputEnabled === false || status === 'disconnected' || status === 'error'"
        @play="macro.play($event.id)"
      />
    </div>

    <CommandBar
      v-if="showCommandBar && connectionId"
      :session-id="sessionId"
      :connection-id="connectionId"
      :conn-type="connType"
      :broadcast-targets="broadcastTargets"
      :status="status"
      :tab-id="tabId"
      @reconnect="emit('reconnect')"
      @open-quick-commands-manage="emit('open-quick-commands-manage', connectionId)"
      @screenshot="handleScreenshot"
      :recording="recording"
      @export-buffer="handleExportBuffer"
      @toggle-recording="handleToggleRecording"
    />

    <div v-if="screenshotCapturing" class="screenshot-banner is-capturing">
      <span class="spinner"><MyIcon :size="14" name="Loading" spin /></span>
      <span>正在截取终端...</span>
    </div>

    <TerminalDropOverlay
      v-if="isSsh()"
      :file-drop-active="fileDropActive"
      :drop-preparing="dropPreparing"
      :transfer="dropTransfer"
      :now="dropTickNow"
      @cancel="dropUpload.cancelTransfer()"
      @close="dropUpload.closeDropTransfer()"
    />

    <MyDialog
      :model-value="capsUnavailable !== null"
      title="无法上传：服务器缺少传输组件"
      size="sm"
      @update:model-value="(v: boolean) => { if (!v) capsUnavailable = null; }"
    >
      <div v-if="capsUnavailable" class="caps-body">
        <p class="caps-msg">{{ capsUnavailable.message }}</p>
        <template v-if="capsUnavailable.hint">
          <p class="caps-step">在服务器上安装 lrzsz：</p>
          <div class="caps-cmd-row">
            <code class="caps-cmd">{{ capsUnavailable.hint }}</code>
            <MyButton variant="secondary" size="small" @click="dropUpload.copyInstallHint()">复制</MyButton>
          </div>
        </template>
        <p class="caps-alt">
          或者让服务端启用 SFTP 子系统：确认 /etc/ssh/sshd_config 中保留
          <code>Subsystem sftp internal-sftp</code> 后重载 sshd。
        </p>
      </div>
      <template #footer>
        <MyButton variant="primary" size="small" @click="capsUnavailable = null">知道了</MyButton>
      </template>
    </MyDialog>

    <MyDialog
      :model-value="pendingDrop !== null"
      title="远端已存在同名目录"
      size="sm"
      @update:model-value="(v: boolean) => { if (!v) dropUpload.resolveDropConflict('cancel'); }"
    >
      <div v-if="pendingDrop" class="conflict-body">
        <p>以下目录在目标位置已存在：</p>
        <ul class="conflict-list">
          <li v-for="name in pendingDrop.conflictNames" :key="name">{{ name }}</li>
        </ul>
        <p class="conflict-note">
          「合并覆盖」会把新文件写进已有目录，同名文件被覆盖；「跳过这些」只上传其余内容。
        </p>
      </div>
      <template #footer>
        <div class="conflict-actions">
          <MyButton variant="ghost" size="small" @click="dropUpload.resolveDropConflict('cancel')">取消</MyButton>
          <MyButton variant="ghost" size="small" @click="dropUpload.resolveDropConflict('skip')">跳过这些</MyButton>
          <MyButton variant="primary" size="small" @click="dropUpload.resolveDropConflict('merge')">合并覆盖</MyButton>
        </div>
      </template>
    </MyDialog>
  </div>
</template>

<style scoped>
.terminal-panel {
  position: relative;
  width: 100%;
  height: 100%;
  display: flex;
  flex-direction: column;
  min-height: 0;
}

:deep(.xterm-viewport),
:deep(.xterm-screen),
:deep(.xterm) {
  background: transparent !important;
}

:deep(.xterm-viewport::-webkit-scrollbar-track) {
  background: transparent !important;
}

.terminal-wrap {
  flex: 1;
  min-height: 0;
  position: relative;
  padding: 10px;
  background: transparent;
}

.xterm-container {
  width: 100%;
  height: 100%;
  position: relative;
  z-index: 1;
  background: transparent;
}

.bg-layer {
  position: absolute;
  inset: 0;
  background-size: cover;
  background-position: center;
  background-repeat: no-repeat;
  pointer-events: none;
  z-index: 0;
}

.screenshot-banner {
  position: absolute;
  bottom: 12px;
  right: 12px;
  max-width: min(420px, calc(100% - 24px));
  padding: 10px 14px;
  border-radius: var(--radius-lg);
  background: var(--glass-bg-popup);
  border: 1px solid var(--glass-border);
  backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  -webkit-backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  box-shadow: var(--shadow-md);
  font-size: var(--fs-xs);
  color: var(--text-primary);
  z-index: 1000;
  display: flex;
  align-items: center;
  gap: 8px;
}

.conflict-body p {
  margin: 0 0 8px;
  color: var(--text-secondary);
}

.conflict-list {
  margin: 0 0 10px;
  padding-left: 18px;
  max-height: 160px;
  overflow-y: auto;
  color: var(--text-primary);
  font-family: "Cascadia Code", Consolas, monospace;
  font-size: var(--fs-xs);
  line-height: 1.6;
}

.conflict-note {
  color: var(--text-secondary);
  font-size: var(--fs-xs);
}

.conflict-actions {
  display: flex;
  justify-content: flex-end;
  gap: 8px;
}

/* 安装指引对话框：结论 + 可复制的安装命令 + SFTP 替代方案。 */
.caps-body p {
  margin: 0 0 10px;
  color: var(--text-secondary);
}

.caps-msg {
  color: var(--text-primary);
}

.caps-step {
  font-weight: 600;
}

.caps-cmd-row {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-bottom: 12px;
}

.caps-cmd {
  flex: 1;
  min-width: 0;
  padding: 6px 10px;
  border-radius: var(--radius-sm);
  background: var(--bg-surface);
  border: 1px solid var(--border-default);
  color: var(--text-primary);
  font-family: "Cascadia Code", Consolas, monospace;
  font-size: var(--fs-xs);
  overflow-x: auto;
  white-space: nowrap;
}

.caps-alt {
  color: var(--text-tertiary);
  font-size: var(--fs-xs);
  line-height: 1.5;
}

.spinner {
  display: inline-flex;
}

@media (max-width: 720px) {
  .conflict-actions {
    flex-wrap: wrap;
  }
}
</style>
