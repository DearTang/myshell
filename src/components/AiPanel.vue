<!-- AI 助手面板（右栏）：多供应商/多模型选择 + 流式对话 + 服务器/本机巡检。
     自 src-legacy/components/AiPanel.tsx 原样移植：
     - 终端读取/粘贴不再经 props.getTerminal，改用 store/sessions 的 getTerminal；
     - markdown 由 react-markdown+remark-gfm 换为 markdown-it（html:false 保持防 XSS 语义）；
     - 宽度拖拽 emit width-change，由壳层（ui.aiPanelWidth）持久化。 -->
<script setup lang="ts">
import { MyButton, MyIcon, MyIconButton, MyPopover, MyTextArea, isImeKeyEvent } from "myui";
import { computed, onUnmounted, reactive, ref, watch } from "vue";
import type { Terminal } from "@xterm/xterm";
import type { UnlistenFn } from "@tauri-apps/api/event";
import AiMarkdown from "./AiMarkdown.vue";
import McpActivityPanel from "./McpActivityPanel.vue";
import { ui } from "@/store/ui";
import {
  aiChat,
  aiInspectHealthLocal,
  aiInspectHealthSsh,
  getActiveAiSelection,
  listAiModels,
  onAiDone,
  onAiError,
  onAiToken,
  setActiveAiModel,
  type AiContext,
  type AiModel,
  type ChatMessage,
  type ConnType,
  type SupplierModel,
} from "@/api";
import { getTerminal } from "@/store/sessions";

defineOptions({ name: "AiPanel" });

interface Props {
  /** Active tab context. connType drives the shell hint; sessionId + getTerminal
   * let the panel read terminal output/selection and paste commands. */
  activeConnType?: ConnType;
  activeConnectionName?: string;
  /** 当前活动连接的稳定 id：对话历史按它分桶，跨连接不混在一起。 */
  activeConnectionId?: string;
  activeSessionId?: string;
  width: number;
}

const props = defineProps<Props>();
const emit = defineEmits<{ close: []; "width-change": [w: number] }>();

/** MCP tab 的运行中计数（只算当前活动连接）。 */
const runningMcpCount = computed(
  () =>
    props.activeConnectionId
      ? ui.mcpActivityLog.filter(
          (entry) => entry.status === "running" && entry.connectionId === props.activeConnectionId,
        ).length
      : 0,
);

interface Msg {
  id: string;
  role: "user" | "assistant";
  content: string;
  /** Context snapshot attached at send time — shown above the user message
   * as a muted snippet so the user sees what was sent to the AI. */
  selection?: string;
  error?: boolean;
  streaming?: boolean;
}

function newId(): string {
  try {
    return crypto.randomUUID();
  } catch {
    return Math.random().toString(36).slice(2) + Date.now().toString(36);
  }
}

function shellHintFor(connType?: ConnType): string {
  return connType === "local" ? "powershell" : "bash";
}

/** Read the last `n` non-empty lines from the normal buffer (skips blank
 * trailing rows). In an alternate buffer (vim/claude TUI) scrollback is empty,
 * so this just returns the current screen — fine for "what's on screen". */
function readRecentLines(term: Terminal, n: number): string {
  const buf = term.buffer.active;
  const total = buf.length;
  const lines: string[] = [];
  for (let i = Math.max(0, total - n); i < total; i++) {
    const line = buf.getLine(i);
    if (line) {
      const s = line.translateToString(true);
      if (s.trim()) lines.push(s);
    }
  }
  return lines.slice(-n).join("\n");
}

/** Cap auto-attached recent terminal output so we never flood the system
 * prompt. Keeps the most recent `max` characters and stamps a truncation note
 * at the top when something was dropped. User selections are NOT capped — the
 * user explicitly chose that text, so we send it verbatim. */
const RECENT_OUTPUT_MAX = 5000;
function capRecentOutput(s: string): string {
  if (s.length <= RECENT_OUTPUT_MAX) return s;
  const dropped = s.length - RECENT_OUTPUT_MAX;
  return (
    `…（已省略较早的 ${dropped} 个字符，仅保留最近输出）\n` +
    s.slice(s.length - RECENT_OUTPUT_MAX)
  );
}

// ── markdown 渲染 ──
// 实例与配置在 utils/markdown（html:false 保持防 XSS 语义，动态 chunk 按需加载）；
// 单条消息由 AiMarkdown 子组件渲染，父面板流式 token 重渲染时不会重跑历史消息。

// ── 多模型状态（选择器只展示已启用的供应商） ──
const aiModels = ref<AiModel[]>([]);
const aiActiveId = ref<number | null>(null);
// The specific model string chosen within the active supplier (null = the
// supplier's primary). Mirrors ai_settings.active_model_string so the label
// and dropdown highlight match what the backend actually uses.
const aiActiveModelString = ref<string | null>(null);
const modelPickerOpen = ref(false);

function refreshAiModels(): void {
  listAiModels()
    .then((v) => {
      aiModels.value = v;
    })
    .catch(() => {});
  getActiveAiSelection()
    .then((sel) => {
      aiActiveId.value = sel.id ?? null;
      aiActiveModelString.value = sel.modelString ?? null;
    })
    .catch(() => {});
}
refreshAiModels();
// Re-fetch every time the picker opens — models added/removed in 设置 must
// be selectable immediately, without restarting the app.
watch(modelPickerOpen, (open) => {
  if (open) refreshAiModels();
});

const enabledModels = computed(() => aiModels.value.filter((m) => m.isEnabled && !m.isPreset));
const activeModel = computed(
  () => enabledModels.value.find((m) => m.id === aiActiveId.value) ?? enabledModels.value[0],
);
// Label the exact model in use: the chosen string when it belongs to the
// active supplier, otherwise the supplier's primary modelId.
const activeModelIdLabel = computed(() =>
  activeModel.value && activeModel.value.id === aiActiveId.value
    ? aiActiveModelString.value ?? activeModel.value.modelId
    : activeModel.value?.modelId,
);
const pickerLabel = computed(() =>
  activeModel.value
    ? `${activeModel.value.name}${activeModelIdLabel.value ? ` / ${activeModelIdLabel.value}` : ""}`
    : "选择模型",
);

/** 对话历史按连接隔离：同一副屏在 A 机/B 机之间切换时不混在一起，
 *  与 MCP 记录同一原则。键用稳定的 connectionId；无活动连接时用连接名兜底。 */
const messagesByConn = reactive<Record<string, Msg[]>>({});
const connKey = computed(
  () => props.activeConnectionId || props.activeConnectionName || "__none__",
);
const EMPTY_MESSAGES: Msg[] = [];
const messages = computed<Msg[]>(() => messagesByConn[connKey.value] ?? EMPTY_MESSAGES);
// Vue 的 ref 读取是实时的：异步回调里读 messages.value 即最新会话历史
// （对应旧版用 messagesRef 镜像规避 React setState 异步的写法）。
const input = ref("");
const streaming = ref(false);
const attachedSelection = ref<string | null>(null);
const scrollRef = ref<HTMLDivElement | null>(null);
// 当前进行中的流式请求：reqId + 事件退订列表（非响应式，同旧版 useRef）。
let activeReq: { reqId: string; unlistens: UnlistenFn[] } | null = null;

function cancelSubscriptions(): void {
  activeReq?.unlistens.forEach((u) => u());
  activeReq = null;
}

// Cancel any in-flight subscription on unmount.
onUnmounted(() => {
  cancelSubscriptions();
});

// Auto-scroll to bottom as tokens arrive.
watch(messages, () => {
  const el = scrollRef.value;
  if (el) el.scrollTop = el.scrollHeight;
}, { flush: "post" });

const activeTerm = computed(() =>
  props.activeSessionId ? getTerminal(props.activeSessionId) : undefined,
);

// Pull the active terminal's selection (if any) or the last ~40 lines as
// context for the next request. Returned as an AiContext for the backend
// to fold into the system prompt.
function collectContext(): AiContext {
  const ctx: AiContext = { shellHint: shellHintFor(props.activeConnType), connType: props.activeConnType };
  if (attachedSelection.value) {
    ctx.selection = attachedSelection.value;
    return ctx;
  }
  const term = activeTerm.value;
  if (term) {
    const sel = term.getSelection();
    if (sel && sel.trim()) ctx.selection = sel;
    else {
      const out = readRecentLines(term, 40);
      if (out) ctx.terminalOutput = capRecentOutput(out);
    }
  }
  return ctx;
}

/** Snapshot the selection/context that will be sent alongside this message.
 * Used to render a preview inside the user bubble so the user can see
 * exactly what context the AI received. */
function snapshotSelection(): string | undefined {
  if (attachedSelection.value) return attachedSelection.value;
  const term = activeTerm.value;
  if (term) {
    const sel = term.getSelection();
    if (sel && sel.trim()) return sel;
    const out = readRecentLines(term, 40);
    if (out) return capRecentOutput(out);
  }
  return undefined;
}

function pasteToTerminal(text: string): void {
  // term.paste() drives xterm's onData → the same path as the user typing,
  // so the command shows up in the terminal for the user to review and
  // press Enter (we deliberately don't auto-run AI output).
  activeTerm.value?.paste(text);
}

/** 把新消息追加到指定连接的桶（而不是"当前"桶——用户可能在等回复时切走）。 */
function appendMessages(key: string, ...msgs: Msg[]): void {
  messagesByConn[key] = [...(messagesByConn[key] ?? []), ...msgs];
}

function patchConnMessages(key: string, mapper: (m: Msg) => Msg): void {
  messagesByConn[key] = (messagesByConn[key] ?? []).map(mapper);
}

/** 订阅某个 reqId 的 token/done/error 三事件，返回退订列表。 */
async function subscribeStream(
  reqId: string,
  key: string,
  finish: () => void,
): Promise<UnlistenFn[]> {
  return Promise.all([
    onAiToken(reqId, (tok) => {
      // 就地追加：不重建数组，避免每个 token 让整个消息列表换引用。
      const msg = (messagesByConn[key] ?? []).find((m) => m.id === reqId);
      if (msg) msg.content += tok;
    }),
    onAiDone(reqId, finish),
    onAiError(reqId, (err) => {
      const msg = (messagesByConn[key] ?? []).find((m) => m.id === reqId);
      if (msg) {
        msg.content = err;
        msg.error = true;
        msg.streaming = false;
      }
      finish();
    }),
  ]);
}

function cancelActive(): void {
  cancelSubscriptions();
  streaming.value = false;
  for (const key of Object.keys(messagesByConn)) {
    patchConnMessages(key, (m) => (m.streaming ? { ...m, streaming: false } : m));
  }
}

function send(): void {
  const text = input.value.trim();
  if (!text || streaming.value) return;
  const key = connKey.value;
  const reqId = newId();
  const sel = snapshotSelection();
  const userMsg: Msg = { id: `${reqId}-u`, role: "user", content: text, selection: sel };
  const aiMsg: Msg = { id: reqId, role: "assistant", content: "", streaming: true };
  appendMessages(key, userMsg, aiMsg);
  input.value = "";
  attachedSelection.value = null;
  streaming.value = true;

  cancelSubscriptions();

  const finish = (): void => {
    streaming.value = false;
    cancelSubscriptions();
    patchConnMessages(key, (m) => (m.id === reqId ? { ...m, streaming: false } : m));
  };

  void subscribeStream(reqId, key, finish).then((subs) => {
    activeReq = { reqId, unlistens: subs };

    const context = collectContext();
    // Build the FULL conversation history to send to the backend. Previously
    // this only sent `[payload]` (the latest user turn), so the AI had zero
    // memory of earlier turns — the reported "no context continuity" bug.
    // We read the live messages (not a stale copy) and filter out
    // failed/incomplete turns: an errored assistant reply or a still-streaming
    // bubble carries no usable answer to build on. 与 React 版逐字一致：本轮
    // user 消息已在上方追加进列表，因此历史末尾会再补一条相同输入（重复一次），
    // 这是旧版既有线上行为，移植时不做"修复"。
    const history: ChatMessage[] = (messagesByConn[key] ?? [])
      .filter((m) => !m.error && !m.streaming && m.content.trim().length > 0)
      .map((m) => ({ role: m.role, content: m.content }));
    history.push({ role: "user", content: text });
    aiChat(reqId, history, null, context).catch((e) => {
      patchConnMessages(key, (m) =>
        m.id === reqId ? { ...m, content: `请求失败: ${e}`, error: true, streaming: false } : m,
      );
      finish();
    });
  });
}

// Health inspection: the backend runs a preset read-only script (SSH over
// exec_once, local via the OS shell) and streams an AI health report over
// the same ai_token/ai_done/ai_error events as a normal chat. SSH needs a
// sessionId; local inspects the user's own machine. sftp/ftp tabs have no
// shell, so the button only shows for ssh/local.
function runInspection(): void {
  if (streaming.value) return;
  const key = connKey.value;
  const reqId = newId();
  const isSsh = props.activeConnType === "ssh" && !!props.activeSessionId;
  const userMsg: Msg = {
    id: `${reqId}-u`,
    role: "user",
    content: isSsh ? "正在采集服务器指标并生成健康报告…" : "正在采集本机指标并生成健康报告…",
  };
  const aiMsg: Msg = { id: reqId, role: "assistant", content: "", streaming: true };
  appendMessages(key, userMsg, aiMsg);
  attachedSelection.value = null;
  streaming.value = true;

  cancelSubscriptions();
  const finish = (): void => {
    streaming.value = false;
    cancelSubscriptions();
    patchConnMessages(key, (m) => (m.id === reqId ? { ...m, streaming: false } : m));
  };
  void subscribeStream(reqId, key, finish).then((subs) => {
    activeReq = { reqId, unlistens: subs };

    const kickoff = isSsh
      ? aiInspectHealthSsh(props.activeSessionId!, reqId)
      : aiInspectHealthLocal(reqId);
    kickoff.catch((e) => {
      patchConnMessages(key, (m) =>
        m.id === reqId ? { ...m, content: `巡检失败: ${e}`, error: true, streaming: false } : m,
      );
      finish();
    });
  });
}

// 切换连接时丢弃旧连接的"附带选区"：那是上一台机器的终端文本，带进新的
// 对话会把两台机器的上下文混在一起（与消息分桶同一原则）。
watch(connKey, () => {
  attachedSelection.value = null;
});

function attachSelection(): void {
  const term = activeTerm.value;
  if (!term) return;
  const sel = term.getSelection();
  if (sel && sel.trim()) attachedSelection.value = sel;
}

function onKeyDown(e: KeyboardEvent): void {
  // 中文/日文候选态下按 Enter 是「确认候选词」，不是发送。缺这道判据时
  // 拼音会被当成消息发出去，输入框随即清空——用户刚打的字全丢。
  if (isImeKeyEvent(e)) return;
  if (e.key === "Enter" && !e.shiftKey) {
    e.preventDefault();
    send();
  }
}

function onResizeStart(e: MouseEvent): void {
  e.preventDefault();
  const startX = e.clientX;
  const startW = props.width;
  const onMove = (ev: MouseEvent): void => {
    const w = Math.min(720, Math.max(300, startW - (ev.clientX - startX)));
    emit("width-change", w);
  };
  const onUp = (): void => {
    document.removeEventListener("mousemove", onMove);
    document.removeEventListener("mouseup", onUp);
  };
  document.addEventListener("mousemove", onMove);
  document.addEventListener("mouseup", onUp);
}

function copy(text: string): void {
  navigator.clipboard?.writeText(text).catch(() => {});
}

const ctxLabel = computed(
  () => props.activeConnectionName ?? (props.activeConnType ? `${props.activeConnType} 终端` : "未连接"),
);

// markdown 代码块操作按钮走事件委托（v-html 内容无法直接绑 Vue 事件）：
// 复制/插入的文本 = 代码内容去掉末尾一个换行（与旧版一致）。
function onMdActionClick(e: MouseEvent): void {
  const target = e.target as HTMLElement | null;
  const btn = target?.closest("button.ai-code-btn");
  if (!(btn instanceof HTMLElement)) return;
  const wrap = btn.closest(".ai-code-block");
  const codeEl = wrap?.querySelector("code");
  if (!wrap || !codeEl) return;
  const text = (codeEl.textContent ?? "").replace(/\n$/, "");
  if (btn.dataset.action === "paste") pasteToTerminal(text);
  else copy(text);
}

// 用户气泡附带的上下文快照：双击展开/收起（按 msg.id 记录，初始收起，同旧版局部 state）。
const expandedSels = ref(new Set<string>());
function toggleSelExpand(id: string): void {
  const next = new Set(expandedSels.value);
  if (next.has(id)) next.delete(id);
  else next.add(id);
  expandedSels.value = next;
}

// ── 模型选择器（两步：供应商 → 模型） ──
const selectedSupplierIdx = ref(0);
// Clamp index when the list changes.
const safeIdx = computed(() => Math.min(selectedSupplierIdx.value, Math.max(0, enabledModels.value.length - 1)));
const pickerSupplier = computed(() => enabledModels.value[safeIdx.value]);
const pickerModelList = computed(() =>
  pickerSupplier.value?.models?.length ? pickerSupplier.value.models : null,
);
// Highlight the exact chosen model; without a chosen string the
// supplier's primary is the active one.
function modelRowActive(sm: SupplierModel): boolean {
  const supplier = pickerSupplier.value;
  if (!supplier) return false;
  return supplier.id === aiActiveId.value && sm.modelId === (aiActiveModelString.value || supplier.modelId);
}

function onSelectModel(supplierId: number, modelString: string): void {
  setActiveAiModel(supplierId, modelString)
    .then(() => {
      aiActiveId.value = supplierId;
      aiActiveModelString.value = modelString;
    })
    .catch(() => {});
  modelPickerOpen.value = false;
}
</script>

<template>
  <div class="ai-panel" :style="{ width: `${width}px` }">
    <div class="resize-handle" @mousedown="onResizeStart" />

    <!-- 副屏 tab：AI 助手 / MCP 调用记录共用同一栏位；× 关闭整栏。
         这一栏是 grid 的独立列（挤压工作区），不是覆盖浮层，不会遮挡终端输入。 -->
    <div class="panel-tabs" role="tablist" aria-label="右侧副屏">
      <button
        type="button"
        role="tab"
        class="panel-tab"
        :class="{ 'is-active': ui.rightPanelTab === 'ai' }"
        :aria-selected="ui.rightPanelTab === 'ai'"
        @click="ui.rightPanelTab = 'ai'"
      >AI 助手</button>
      <button
        type="button"
        role="tab"
        class="panel-tab"
        :class="{ 'is-active': ui.rightPanelTab === 'mcp' }"
        :aria-selected="ui.rightPanelTab === 'mcp'"
        @click="ui.rightPanelTab = 'mcp'"
      >MCP 记录<span v-if="runningMcpCount" class="tab-count">{{ runningMcpCount }}</span></button>
      <MyIconButton
        title="关闭右侧副屏" class="panel-close" label="关闭右侧副屏" size="14" name="Close" @click="emit('close')" />
    </div>

    <!-- Header -->
    <header v-if="ui.rightPanelTab === 'ai'" class="panel-header">
      <div class="header-titles">
        <span class="panel-title">
          <MyIcon class="title-icon" :size="14" name="MagicStick" />
          AI 助手
        </span>
        <span class="ctx-label" :title="ctxLabel">上下文：{{ ctxLabel }}</span>
      </div>
      <MyButton
        v-if="activeConnType === 'ssh' || activeConnType === 'local'"
        class="inspect-btn"
        variant="secondary"
        size="small"
        :disabled="streaming"
        title="采集服务器/本机指标，让 AI 出健康报告"
        @click="runInspection"
      >
        <MyIcon :size="12" name="Search" />
        巡检
      </MyButton>
    </header>

    <!-- Messages -->
    <template v-if="ui.rightPanelTab === 'ai'">
    <div ref="scrollRef" class="messages" @click="onMdActionClick">
      <div v-if="messages.length === 0" class="empty-hint">
        向 AI 描述你想做的事，比如：<br />· “生成一个查找最大文件的命令”<br />· “解释 awk -F: {print $1} /etc/passwd”<br />· 选中终端里的报错，点下方“附带选区”让 AI 排查
      </div>
      <div
        v-for="m in messages"
        :key="m.id"
        class="bubble-row"
        :class="{ 'from-user': m.role === 'user' }"
      >
        <div class="bubble" :class="{ 'is-user': m.role === 'user', 'is-error': m.error === true }">
          <div
            v-if="m.role === 'user' && m.selection"
            class="sel-snap"
            :class="{ expanded: expandedSels.has(m.id) }"
            :title="expandedSels.has(m.id) ? '双击收起为单行' : '双击展开完整内容'"
            @dblclick="toggleSelExpand(m.id)"
          >{{ expandedSels.has(m.id) ? m.selection : m.selection.replace(/\s+/g, " ").trim() }}</div>
          <div v-if="m.role === 'user'" class="bubble-text">{{ m.content }}</div>
          <span v-else-if="m.content === '' && m.streaming" class="thinking">思考中…</span>
          <!-- markdown-it html:false：模型输出的原始 HTML 一律转义，防 XSS（保留旧版安全语义） -->
          <!-- eslint-disable-next-line vue/no-v-html -->
          <AiMarkdown v-else :content="m.content" :can-paste="!!activeTerm" />
        </div>
      </div>
    </div>

    <!-- Input -->
    <div class="input-bar">
      <div v-if="attachedSelection" class="attach-chip">
        <span class="attach-text">
          <MyIcon class="attach-icon" :size="12" name="Link" />
          已附带选区：{{ attachedSelection.slice(0, 40) }}{{ attachedSelection.length > 40 ? "…" : "" }}
        </span>
        <MyIconButton
          title="取消附带终端输出" class="attach-remove" label="取消附带终端输出" size="12" name="Close" @click="attachedSelection = null" />
      </div>
      <div class="input-wrap">
        <MyTextArea
          v-model="input"
          bare
          class="input-textarea"
          :rows="4"
          title="Enter 发送
Shift+Enter 换行"
          placeholder="描述你想做的事…
Enter 发送 ● Shift+Enter 换行"
          @keydown="onKeyDown"
        />
        <MyButton
          v-if="streaming"
          class="stop-btn"
          variant="danger"
          title="停止生成"
          @click="cancelActive"
        >■</MyButton>
      </div>
      <div class="input-toolbar">
        <MyButton
          class="attach-btn"
          variant="ghost"
          size="small"
          :disabled="!activeTerm"
          :title="activeTerm ? '把终端里选中的文本作为上下文' : '当前无活动终端'"
          @click="attachSelection"
        >
          <MyIcon :size="12" name="Link" />
          附带选区
        </MyButton>
        <span class="toolbar-hint">{{ activeTerm ? "将自动附带最近输出" : "AI 命令请确认后再执行" }}</span>

        <!-- Two-step model picker — supplier → model.
             2026-10-10：从输入区**下方**整条移进本工具条内。此前面板底部是三条
             横排（输入框 / 附带选区行 / 模型选择器行），比壳层底部操作栏
             （输入命令·快捷·截图·历史那一行）还低一整行，右栏下沿与左栏对不齐。
             移进工具条后，面板底边正好落在那一行上。
             浮层改用 MyPopover：迁移前是手搓 absolute 面板 + v-if，
             既无 click-outside 也无 Esc，只能靠「选完模型才关」。
             两列级联本身是刻意设计（换 MyCascadeMenu 会变成 hover flyout、
             改变交互模型），故内容保持不变，只把定位与关闭逻辑交给 popper。
             placement 由 top-start 改 top-end：触发钮现在贴工具条右缘，
             浮层右对齐才不会越出面板。 -->
        <MyPopover
          v-model="modelPickerOpen"
          placement="top-end"
          trigger="click"
          popper-class="ai-picker-popper"
        >
          <!-- variant 用 ghost 而非 secondary：secondary 映射到 EP type="default"，
               是**填充底色**的一颗按钮，在工具条里比旁边同为控件的「附带选区」
               （ghost）重出一截，浮层展开时尤其像一枚发亮的药丸。ghost 两态
               都是透明底，与同栏控件同一套观感。 -->
          <MyButton
            class="picker-toggle"
            variant="ghost"
            size="small"
            title="点击切换 AI 模型（先选供应商，再选模型）"
          >
            <!-- picker-row 承担这一层的 flex 排版。MyButton 的默认插槽内容由
         本组件编译、自带 scope id，普通 scoped 选择器即可命中；自包一层是
         为了让 .picker-label 的 flex:1 有明确的父容器。 -->
            <span class="picker-row">
              <span class="picker-label">{{ pickerLabel }}</span>
              <MyIcon
                class="picker-arrow"
                :size="10"
                :name="modelPickerOpen ? 'ArrowUp' : 'ArrowDown'"
              />
            </span>
          </MyButton>

          <template #content>
            <div class="picker-dropdown">
              <!-- Left: supplier column -->
              <div class="supplier-col">
                <button
                  v-for="(m, idx) in enabledModels"
                  :key="m.id"
                  type="button"
                  class="supplier-row"
                  :class="{ chosen: idx === safeIdx, active: m.id === aiActiveId }"
                  :aria-pressed="idx === safeIdx"
                  @click="selectedSupplierIdx = idx"
                >
                  <span class="supplier-name">{{ m.name }}</span>
                  <span v-if="!m.hasKey" class="need-key">需</span>
                </button>
              </div>
              <!-- Right: model column -->
              <div class="model-col">
                <div v-if="!pickerSupplier" class="model-empty">请先选择供应商</div>
                <div v-else-if="!pickerModelList || pickerModelList.length === 0" class="model-empty">该供应商暂无额外模型</div>
                <template v-else>
                  <button
                    v-for="sm in pickerModelList"
                    :key="sm.id || sm.modelId"
                    type="button"
                    class="model-row"
                    :class="{ active: modelRowActive(sm) }"
                    :aria-pressed="modelRowActive(sm)"
                    :title="sm.modelId"
                    @click="onSelectModel(pickerSupplier.id, sm.modelId)"
                  >
                    <span class="model-name">{{ sm.label ?? sm.modelId }}</span>
                    <span v-if="sm.label" class="model-id">{{ sm.modelId }}</span>
                    <MyIcon v-if="modelRowActive(sm)" class="model-check" :size="12" name="Check" />
                  </button>
                </template>
              </div>
            </div>
          </template>
        </MyPopover>
      </div>
    </div>
    </template>

    <!-- MCP 调用记录（同一副屏的另一个 tab）：embedded 模式去掉它自带的
         header，标题与关闭统一由上方 tab 条承担。 -->
    <McpActivityPanel
      v-else
      embedded
      :connection-id="activeConnectionId"
      :connection-name="activeConnectionName"
      @hide="emit('close')"
    />
  </div>
</template>

<style scoped>
/* 旧版对应组件为全内联样式，此处逐条转为 scoped CSS；色值一律走令牌。 */

.ai-panel {
  flex-shrink: 0;
  height: 100%;
  display: flex;
  flex-direction: column;
  /* 旧版这里写的是 `var(--bg-sidebar)` —— 该令牌在两版主题里**从未定义**，
     实际解析成 transparent，AI 栏底色一直靠壳层 `.shell-ai` 的玻璃兜底。
     那层玻璃属于壳层而非面板，一旦壳层样式被调整（比如实心度插值），
     AI 栏会跟着一起变、行为不可控。改为显式的 --surface-translucent，
     与顶栏/侧栏同一套实心度插值，AI 栏也就能被外观设置统一控制。 */
  background: var(--surface-translucent);
  position: relative;
}

/* 面板内按钮基础态：对应旧版 global.css 的 button 重置（无边框/手型） */
.ai-panel button {
  border: none;
  cursor: pointer;
  font-family: inherit;
  font-size: inherit;
}

.resize-handle {
  position: absolute;
  left: -3px;
  top: 0;
  bottom: 0;
  width: 6px;
  cursor: col-resize;
  z-index: 5;
}

/* ── 副屏 tab 条 ── */
.panel-tabs {
  display: flex;
  align-items: center;
  gap: 2px;
  padding: 6px 8px 0;
  border-bottom: 1px solid var(--border-default);
  flex-shrink: 0;
}

.panel-tab {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 5px 10px;
  border-radius: var(--radius-sm) var(--radius-sm) 0 0;
  background: transparent;
  color: var(--text-secondary);
  font-size: var(--fs-xs);
  font-weight: 500;
  border-bottom: 2px solid transparent;
}

.panel-tab:hover {
  color: var(--text-primary);
  background: var(--surface-translucent-hover);
}

.panel-tab.is-active {
  color: var(--text-primary);
  border-bottom-color: var(--accent-primary);
}

.tab-count {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  min-width: 15px;
  height: 15px;
  padding: 0 4px;
  border-radius: var(--radius-full);
  background: var(--accent-primary);
  color: var(--text-inverse);
  font-size: var(--fs-2xs);
  line-height: 1;
}

.panel-close {
  margin-left: auto;
  width: 28px;
  height: 28px;
  padding: 0;
  border-radius: var(--radius-sm);
}

/* ── Header ── */
.panel-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 10px 14px;
  border-bottom: 1px solid var(--border-default);
  flex-shrink: 0;
}

.header-titles {
  display: flex;
  flex-direction: column;
  min-width: 0;
}

.panel-title {
  font-weight: 600;
  color: var(--text-primary);
  font-size: var(--fs-sm);
  display: inline-flex;
  align-items: center;
  gap: 5px;
}

.panel-title .title-icon {
  color: var(--accent-primary);
}

.ctx-label {
  font-size: var(--fs-2xs);
  color: var(--text-tertiary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

/* 巡检钮改用 MyButton 后只留外距与图标文字间距，配色交给 secondary 变体。 */
.inspect-btn {
  margin-right: 4px;
  gap: 4px;
}

.close-btn {
  width: 28px;
  height: 28px;
  padding: 0;
  border-radius: var(--radius-sm);
}

/* ── Messages ── */
.messages {
  flex: 1;
  overflow-y: auto;
  padding: 14px;
  display: flex;
  flex-direction: column;
  gap: 12px;
}

.empty-hint {
  padding: 16px;
  border: 1px dashed var(--border-default);
  border-radius: var(--radius-lg);
  background: var(--glass-bg);
  color: var(--text-secondary);
  font-size: var(--fs-sm);
  line-height: 1.7;
}

.bubble-row {
  display: flex;
  justify-content: flex-start;
}

.bubble-row.from-user {
  justify-content: flex-end;
}

.bubble {
  max-width: 92%;
  padding: 12px 14px;
  border-radius: var(--radius-lg);
  background: var(--glass-bg);
  border: 1px solid var(--glass-border);
  box-shadow: var(--glass-highlight), var(--shadow-xs);
  color: var(--text-primary);
  font-size: var(--fs-sm);
  line-height: 1.6;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.bubble.is-user {
  padding: 10px 14px;
  background: var(--accent-primary-muted);
  border-color: var(--border-accent);
}

.bubble.is-error {
  background: var(--error-muted);
  border: 1px solid color-mix(in srgb, var(--error) 40%, transparent);
  color: var(--error);
}

.sel-snap {
  font-size: var(--fs-2xs);
  line-height: 1.5;
  color: var(--text-tertiary);
  background: var(--bg-base);
  border: 1px solid var(--border-subtle);
  border-radius: 6px;
  padding: 6px 8px;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
  font-family: "Cascadia Code", Consolas, monospace;
  cursor: default;
  user-select: none;
}

.sel-snap.expanded {
  white-space: pre-wrap;
  overflow: auto;
  word-break: break-word;
  max-height: 240px;
}

.bubble-text {
  white-space: pre-wrap;
  word-break: break-word;
}

.thinking {
  color: var(--text-secondary);
}

/* markdown 正文：旧版依赖 global.css 的 `* { margin:0; padding:0 }` 全局重置，
   新壳层没有该重置，这里在正文作用域内补齐等价规则（保持排版零变化）。 */
.ai-markdown :deep(*) {
  margin: 0;
  padding: 0;
}

.ai-markdown :deep(code.ai-code-inline) {
  background: var(--bg-surface-active);
  padding: 1px 5px;
  border-radius: 4px;
  font-family: "Cascadia Code", Consolas, monospace;
  font-size: var(--fs-xs);
}

.ai-markdown :deep(.ai-code-block) {
  position: relative;
  margin: 8px 0;
  border-radius: var(--radius-md);
  overflow: hidden;
  border: 1px solid var(--border-default);
}

.ai-markdown :deep(.ai-code-actions) {
  position: absolute;
  top: 6px;
  right: 6px;
  z-index: 2;
  display: flex;
  gap: 4px;
}

.ai-markdown :deep(.ai-code-btn) {
  background: var(--bg-surface-active);
  color: var(--text-secondary);
  border: none;
  border-radius: 5px;
  padding: 3px 8px;
  font-size: var(--fs-2xs);
  cursor: pointer;
  font-family: inherit;
}

.ai-markdown :deep(.ai-code-pre) {
  margin: 0;
  padding: 10px 12px;
  overflow-x: auto;
  background: var(--bg-base);
}

.ai-markdown :deep(.ai-code-pre code) {
  font-family: "Cascadia Code", Consolas, monospace;
  font-size: var(--fs-xs);
}

/* ── Input ── */
.input-bar {
  padding: 12px;
  border-top: 1px solid var(--border-default);
  background: var(--glass-bg);
  flex-shrink: 0;
}

.attach-chip {
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
  background: var(--accent-primary-muted);
  border: 1px solid var(--border-accent);
  border-radius: 6px;
  padding: 4px 8px;
  margin-bottom: 6px;
  display: flex;
  align-items: center;
  gap: 6px;
}

.attach-text {
  flex: 1;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  display: inline-flex;
  align-items: center;
  gap: 4px;
}

.attach-text .attach-icon {
  flex-shrink: 0;
}

.attach-remove {
  background: transparent;
  border: none;
  color: var(--text-secondary);
  cursor: pointer;
  font-size: var(--fs-sm);
}

.input-wrap {
  position: relative;
}

/* AI 输入框：外观（边框/圆角/聚焦环）由 MyTextArea 的 bare 态承担，
   这里只留布局与可拖拽高度。 */
.input-textarea {
  width: 100%;
  resize: vertical;
  min-height: 48px;
  max-height: 300px;
  box-sizing: border-box;
  display: block;
}

/* 停止钮：角标定位与 28×28 方形盒子保留；配色（红底白字）改由 danger
   变体承担，比迁移前的浅红底+红字实心度更高。 */
.stop-btn {
  position: absolute;
  right: 8px;
  bottom: 8px;
  width: 28px;
  height: 28px;
  padding: 0;
}

/* 输入框下方唯一的一条工具条。2026-10-10 起「附带选区」与「模型选择器」
   并到这一行，面板底边因此与壳层底部操作栏（输入命令·快捷·截图·历史那一行）
   齐平 —— 此前模型选择器独占第三行，右栏比左栏低一整行。 */
.input-toolbar {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-top: 6px;
}

/* 「附带选区」文字链：ghost 变体承担配色与 disabled 态，这里只留
   零内边距（贴左对齐工具条）与图标文字间距。 */
.attach-btn {
  padding: 0;
  gap: 4px;
  flex-shrink: 0;
}

/* 提示文字吃掉中间余量，长文案省略而不是把模型选择器挤出面板。 */
.toolbar-hint {
  flex: 1;
  min-width: 0;
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

/* ── 模型选择器 ── */
/* 从「输入区底边」改成「工具条右侧的一枚控件」：
   原来它带 border-left/right/bottom + 圆角 + border-top，刻意做成输入框的
   外框底边（那是为了和输入框拼成一个整框）；现在输入框由 ElInput 自身的
   边框独立成框（MyTextArea 的 bare 只去掉了外层字段标签，不影响控件边框），
   这层"底边"职责连同那些装饰一起去掉。
   定位（absolute / 上下左右锚定）交给 popper，这里只留盒子与排版。 */
.picker-toggle {
  display: flex;
  align-items: center;
  gap: 6px;
  margin-left: auto;
  flex: 0 0 auto;
  /* 宽度必须钉死。此前按钮宽度完全由文字驱动（插槽外那层 span 是 inline，
     .picker-label{flex:1} 在里面没有可分配余量，等于按内容定宽），于是每换一个
     模型、名字长一点短一点，按钮与整条工具条一起重排 —— 观感上就是"框在晃"。
     固定宽度后长名称走 ellipsis，工具条其余部分不再位移。max-width 兜住窄面板。 */
  width: 190px;
  max-width: 58%;
  padding: 2px 8px;
  text-align: left;
}

.picker-label {
  flex: 1;
  min-width: 0;
  font-size: var(--fs-xs);
  font-weight: 500;
  color: var(--text-primary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.picker-arrow {
  flex: none;
  color: var(--text-tertiary);
}

/* 排版落在插槽内自包的 .picker-row 上（原因见模板注释）。
   width:100% + justify-content:flex-start 配套 .picker-toggle 的固定宽度：
   row 占满按钮后，标签吃下多余空间、箭头落到右端，两者相对位置才稳定。 */
.picker-row {
  display: flex;
  align-items: center;
  justify-content: flex-start;
  gap: 6px;
  min-width: 0;
  width: 100%;
}

/* 定位（absolute / 上下左右锚定）交给 popper；这里只留面板自身的盒子。
   宽度必须写死：display:flex + .model-col{flex:1} 在 auto 宽容器里由内容决定，
   长模型名（如「MiniMax M3 / MiniMax-M3 OpenAI兼容」）会把右列撑得极宽、
   整块浮层视觉上像「模型列掉到下一行」。两列级联要的是稳定的左右两栏。 */
.picker-dropdown {
  width: min(340px, calc(100vw - 32px));
  max-height: 280px;
  background: var(--glass-bg-popup);
  border: 1px solid var(--glass-border);
  border-radius: var(--radius-lg);
  box-shadow: var(--glass-highlight), var(--shadow-lg);
  backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  -webkit-backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  display: flex;
  overflow: hidden;
}

.supplier-col {
  width: 140px;
  flex-shrink: 0;
  overflow-y: auto;
  border-right: 1px solid var(--border-subtle);
  background: transparent;
}

.supplier-row {
  display: flex;
  align-items: center;
  gap: 4px;
  min-height: 32px;
  padding: 6px 10px;
  cursor: pointer;
  background: transparent;
  border: none;
  border-bottom: 1px solid var(--border-subtle);
  color: var(--text-primary);
  text-align: left;
  transition:
    background var(--duration-fast) var(--ease-in-out),
    color var(--duration-fast) var(--ease-in-out);
}

.supplier-row:hover,
.supplier-row:focus-visible {
  background: var(--accent-primary-muted);
  color: var(--accent-primary);
}

.supplier-row:focus-visible,
.model-row:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: -2px;
}

.supplier-row.active {
  background: var(--bg-surface-hover);
}

.supplier-row.chosen {
  background: var(--accent-primary-muted);
}

.supplier-name {
  flex: 1;
  font-size: var(--fs-2xs);
  color: var(--text-primary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.supplier-row.chosen .supplier-name {
  color: var(--accent-primary);
  font-weight: 600;
}

.need-key {
  font-size: var(--fs-2xs);
  color: var(--warning, #fab005);
}

.model-col {
  flex: 1;
  min-width: 0;
  overflow-y: auto;
}

.model-empty {
  padding: 12px;
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
}

.model-row {
  display: flex;
  align-items: center;
  gap: 6px;
  width: 100%;
  min-height: 32px;
  padding: 6px 10px;
  cursor: pointer;
  background: transparent;
  border: none;
  border-bottom: 1px solid var(--border-subtle);
  color: var(--text-primary);
  text-align: left;
  transition:
    background var(--duration-fast) var(--ease-in-out),
    color var(--duration-fast) var(--ease-in-out);
}

.model-row:hover,
.model-row:focus-visible {
  background: var(--accent-primary-muted);
  color: var(--accent-primary);
}

.model-row.active {
  background: var(--accent-primary-muted);
}

.model-name {
  flex: 1;
  font-size: var(--fs-2xs);
  color: var(--text-primary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.model-row.active .model-name {
  color: var(--accent-primary);
  font-weight: 600;
}

.model-id {
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
  max-width: 80px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.model-check {
  flex: none;
  color: var(--accent-primary);
}

/* myui 浮层内容体：类名由 popper-class 提供（固定挂 .my-popover）。
   面板自己有盒子，去掉默认 12px 内边距，避免双层留白；
   玻璃底/描边由壳层统一提供。 */
:global(.ai-picker-popper.my-popover) {
  padding: 0;
  overflow: visible;
}
</style>
