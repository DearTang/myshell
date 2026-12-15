// 单会话 AI 运行时状态：按 tab.id 彻底隔离对话历史、输入草稿、附带选区、
// 流式生成任务与模型覆盖。
//
// 为什么独立成 store 而不是放进 AiPanel 组件局部 state：
// 1. 切换标签页或收起右侧 AI 面板时，正在生成的流式回复必须在后台继续完成；
// 2. 多会话需要真正并发发起 AI 对话与巡检，彼此不锁输入框、不互相取消；
// 3. 关闭标签页时由 sessions.closeTab 调用 disposeSessionAi(tabId) 一次回收。
import { reactive } from "vue";
import type { UnlistenFn } from "@tauri-apps/api/event";
import {
  aiChat,
  aiInspectHealthLocal,
  aiInspectHealthSsh,
  onAiDone,
  onAiError,
  onAiRedacted,
  onAiToken,
  type AiContext,
  type ChatMessage,
  type ConnType,
} from "../api";

export interface SessionAiMsg {
  id: string;
  role: "user" | "assistant";
  content: string;
  selection?: string;
  error?: boolean;
  streaming?: boolean;
  /** 本次请求后端出站脱敏的命中数（0/未设置不显示）。 */
  redactedCount?: number;
}

export interface SessionAiState {
  messages: SessionAiMsg[];
  input: string;
  attachedSelection: string | null;
  streaming: boolean;
  /** 用户气泡附带的上下文快照展开集合（按 msg.id）。 */
  expandedSels: Record<string, true>;
  /** 会话级供应商/模型覆盖；null 表示继承全局默认模型。 */
  supplierId: number | null;
  modelString: string | null;
}

interface ActiveReq {
  reqId: string;
  unlistens: UnlistenFn[];
  cancelled: boolean;
}

const states = reactive<Record<string, SessionAiState>>({});
const activeReqs = new Map<string, ActiveReq>();

function createEmptyState(): SessionAiState {
  return {
    messages: [],
    input: "",
    attachedSelection: null,
    streaming: false,
    expandedSels: {},
    supplierId: null,
    modelString: null,
  };
}

function newId(): string {
  try {
    return crypto.randomUUID();
  } catch {
    return Math.random().toString(36).slice(2) + Date.now().toString(36);
  }
}

/** 获取指定标签页的 AI 状态（首次访问时惰性创建）。 */
export function getSessionAi(tabId: string): SessionAiState {
  let s = states[tabId];
  if (!s) {
    s = createEmptyState();
    states[tabId] = s;
  }
  return s;
}

/** 仅读取已有状态，不触发创建（供清理/测试判断用）。 */
export function peekSessionAi(tabId: string): SessionAiState | undefined {
  return states[tabId];
}

export function setSessionAiModel(
  tabId: string,
  supplierId: number,
  modelString: string,
): void {
  const s = getSessionAi(tabId);
  s.supplierId = supplierId;
  s.modelString = modelString;
}

/** 清除失效的单会话模型覆盖，使当前会话重新继承全局默认模型。 */
export function clearSessionAiModel(tabId: string): void {
  const s = states[tabId];
  if (!s) return;
  s.supplierId = null;
  s.modelString = null;
}

export function toggleSessionSelExpand(tabId: string, msgId: string): void {
  const s = getSessionAi(tabId);
  if (s.expandedSels[msgId]) delete s.expandedSels[msgId];
  else s.expandedSels[msgId] = true;
}

function cleanupReq(tabId: string, target?: ActiveReq): void {
  const cur = activeReqs.get(tabId);
  if (!cur) return;
  if (target && cur !== target) return;
  cur.cancelled = true;
  cur.unlistens.forEach((u) => u());
  cur.unlistens = [];
  activeReqs.delete(tabId);
}

/** 仅中止指定会话当前进行中的流式请求，不影响其他会话。 */
export function cancelSessionAi(tabId: string): void {
  cleanupReq(tabId);
  const s = states[tabId];
  if (!s) return;
  s.streaming = false;
  for (const m of s.messages) {
    if (m.streaming) m.streaming = false;
  }
}

/** 关闭标签页时释放该会话的全部 AI 运行态与流式订阅。 */
export function disposeSessionAi(tabId: string): void {
  cleanupReq(tabId);
  delete states[tabId];
}

/** 测试辅助：清空全部会话的 AI 运行态与监听。 */
export function resetAllSessionAi(): void {
  for (const tabId of Array.from(activeReqs.keys())) {
    cleanupReq(tabId);
  }
  for (const key of Object.keys(states)) {
    delete states[key];
  }
}

async function startStream(
  tabId: string,
  reqId: string,
  kickoff: (supplierId: number | null, modelString: string | null) => Promise<void>,
  failPrefix: string,
): Promise<void> {
  const s = getSessionAi(tabId);
  cleanupReq(tabId);

  const req: ActiveReq = { reqId, unlistens: [], cancelled: false };
  activeReqs.set(tabId, req);
  s.streaming = true;

  const finish = (): void => {
    const cur = states[tabId];
    if (cur) {
      const msg = cur.messages.find((m) => m.id === reqId);
      if (msg) msg.streaming = false;
      if (activeReqs.get(tabId) === req) cur.streaming = false;
    }
    cleanupReq(tabId, req);
  };

  const fail = (err: unknown): void => {
    if (req.cancelled) return;
    const cur = states[tabId];
    const msg = cur?.messages.find((m) => m.id === reqId);
    if (msg) {
      msg.content = `${failPrefix}: ${err}`;
      msg.error = true;
      msg.streaming = false;
    }
    finish();
  };

  const supplierId = s.supplierId;
  const modelString = s.modelString;

  // 用 allSettled 收集全部订阅结果：部分订阅失败时也能退订已成功注册的监听，防止泄漏。
  const settled = await Promise.allSettled([
    onAiToken(reqId, (tok) => {
      if (req.cancelled) return;
      const cur = states[tabId];
      const msg = cur?.messages.find((m) => m.id === reqId);
      if (msg) msg.content += tok;
    }),
    onAiDone(reqId, () => {
      if (req.cancelled) return;
      finish();
    }),
    onAiError(reqId, (err) => {
      if (req.cancelled) return;
      const cur = states[tabId];
      const msg = cur?.messages.find((m) => m.id === reqId);
      if (msg) {
        msg.content = err;
        msg.error = true;
        msg.streaming = false;
      }
      finish();
    }),
    onAiRedacted(reqId, (count) => {
      if (req.cancelled || count <= 0) return;
      const cur = states[tabId];
      const msg = cur?.messages.find((m) => m.id === reqId);
      if (msg) msg.redactedCount = count;
    }),
  ]);

  const subs: UnlistenFn[] = [];
  let subErr: unknown = null;
  for (const r of settled) {
    if (r.status === "fulfilled") subs.push(r.value);
    else if (subErr === null) subErr = r.reason;
  }

  if (subErr !== null) {
    subs.forEach((u) => u());
    fail(subErr);
    return;
  }

  // 订阅异步建立期间用户可能已取消或关闭了该标签：立刻退订，不再发起请求。
  if (req.cancelled || activeReqs.get(tabId) !== req || !states[tabId]) {
    subs.forEach((u) => u());
    return;
  }
  req.unlistens = subs;

  try {
    await kickoff(supplierId, modelString);
  } catch (e) {
    fail(e);
  }
}

/** 在指定普通会话中发送一条 AI 对话消息。 */
export function sendSessionAiChat(
  tabId: string,
  opts: {
    context: AiContext;
    selectionSnapshot?: string;
  },
): boolean {
  const s = getSessionAi(tabId);
  const text = s.input.trim();
  if (!text || s.streaming) return false;

  const history: ChatMessage[] = s.messages
    .filter((m) => !m.error && !m.streaming && m.content.trim().length > 0)
    .map((m) => ({ role: m.role, content: m.content }));
  history.push({ role: "user", content: text });

  const reqId = newId();
  s.messages.push(
    { id: `${reqId}-u`, role: "user", content: text, selection: opts.selectionSnapshot },
    { id: reqId, role: "assistant", content: "", streaming: true },
  );
  s.input = "";
  s.attachedSelection = null;

  void startStream(
    tabId,
    reqId,
    (supplierId, modelString) =>
      aiChat(reqId, history, null, opts.context, supplierId, modelString),
    "请求失败",
  );
  return true;
}

/** 在指定普通会话中触发服务器或本机健康巡检。 */
export function runSessionAiInspection(
  tabId: string,
  opts: {
    connType?: ConnType;
    sessionId?: string;
  },
): boolean {
  const s = getSessionAi(tabId);
  if (s.streaming) return false;

  const reqId = newId();
  const isSsh = opts.connType === "ssh" && !!opts.sessionId;
  s.messages.push(
    {
      id: `${reqId}-u`,
      role: "user",
      content: isSsh ? "正在采集服务器指标并生成健康报告…" : "正在采集本机指标并生成健康报告…",
    },
    { id: reqId, role: "assistant", content: "", streaming: true },
  );
  s.attachedSelection = null;

  void startStream(
    tabId,
    reqId,
    (supplierId, modelString) =>
      isSsh
        ? aiInspectHealthSsh(opts.sessionId!, reqId, supplierId, modelString)
        : aiInspectHealthLocal(reqId, supplierId, modelString),
    "巡检失败",
  );
  return true;
}
