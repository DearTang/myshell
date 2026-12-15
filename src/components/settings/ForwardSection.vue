<!-- 端口转发 — SSH 隧道规则管理（本地 -L / 远程 -R）。
     规则为明文存储（主机名与端口暴露内网拓扑，敏感级同连接的 host 字段），
     因此本区在保险库未解锁时也能列出规则；凭据从不落在这里，每条规则引用
     一个连接，密码/私钥留在 keyring。

     启动隧道时后端为该规则单独拨一条 SSH 连接（不复用终端标签的会话）：
     隧道必须比配置它的那个标签活得更久，共享会话会让关掉标签静默杀死隧道。 -->
<script setup lang="ts">
import { computed, onMounted, ref, watch } from "vue";
import { MyButton, MyIcon, MyInput, MyNumberField, MySelect, confirmDialog, toast, type SelectOption } from "myui";
import {
  forwardDeleteRule,
  forwardListRules,
  forwardSaveRule,
  forwardSetEnabled,
  forwardStart,
  forwardStop,
  type ForwardDirection,
  type ForwardRule,
} from "@/api";
import { connectionsStore } from "@/store/connections";
import { formatBytes } from "@/utils/format";

defineOptions({ name: "ForwardSection" });

const rules = ref<ForwardRule[]>([]);
const loading = ref(false);
/** rule id currently being started/stopped — drives the per-row spinner. */
const pendingId = ref<string | null>(null);

/** 规则引用的连接是否还存在。后端只返回 id，这里对照连接列表补上名称，
    引用的连接被删掉时明确标出来，而不是显示一个静默失效的规则。 */
const connectionName = (id: string): string =>
  connectionsStore.connections.find((c) => c.id === id)?.name ?? "（连接已删除）";

const connectionMissing = (id: string): boolean =>
  !connectionsStore.connections.some((c) => c.id === id);

const activeCount = computed(() => rules.value.filter((r) => r.tunnel).length);

async function reload(): Promise<void> {
  loading.value = true;
  try {
    rules.value = await forwardListRules();
  } catch (e) {
    toast(`加载端口转发规则失败：${e}`, { type: "error" });
  } finally {
    loading.value = false;
  }
}

onMounted(reload);

// ── 新建 / 编辑表单 ──
const showForm = ref(false);
const editingId = ref<string | null>(null);
const form = ref({
  name: "",
  connectionId: "",
  direction: "local" as ForwardDirection,
  bindHost: "127.0.0.1",
  bindPort: 0,
  targetHost: "127.0.0.1",
  targetPort: 0,
  enabled: false,
});

function openNew(): void {
  editingId.value = null;
  form.value = {
    name: "",
    connectionId: connectionsStore.connections[0]?.id ?? "",
    direction: "local",
    bindHost: "127.0.0.1",
    bindPort: 0,
    targetHost: "127.0.0.1",
    targetPort: 0,
    enabled: false,
  };
  showForm.value = true;
}

function openEdit(rule: ForwardRule): void {
  editingId.value = rule.id;
  form.value = {
    name: rule.name,
    connectionId: rule.connectionId,
    direction: rule.direction,
    bindHost: rule.bindHost,
    bindPort: rule.bindPort,
    targetHost: rule.targetHost,
    targetPort: rule.targetPort,
    enabled: rule.enabled,
  };
  showForm.value = true;
}

const CONNECTION_OPTIONS = computed<SelectOption[]>(() =>
  connectionsStore.connections.map((c) => ({
    label: `${c.name}（${c.host}）`,
    value: c.id,
  })),
);

const DIRECTION_OPTIONS: SelectOption[] = [
  { label: "本地转发（-L）远端服务映射到本机", value: "local" },
  { label: "远程转发（-R）本机服务暴露给远端", value: "remote" },
  { label: "动态转发（-D）仅本机 SOCKS5 代理", value: "dynamic" },
  { label: "HTTP CONNECT 仅本机代理", value: "http" },
];

const isDynamic = computed(
  () => form.value.direction === "dynamic" || form.value.direction === "http",
);

watch(
  () => form.value.direction,
  (direction) => {
    if (direction === "dynamic" || direction === "http") form.value.bindHost = "127.0.0.1";
  },
);

function bindPortError(): string {
  const value = form.value.bindPort;
  return value < 1 || value > 65535 ? "监听端口需在 1–65535 之间" : "";
}

function targetPortError(): string {
  const value = form.value.targetPort;
  return value < 1 || value > 65535 ? "目标端口需在 1–65535 之间" : "";
}

async function save(): Promise<void> {
  const f = form.value;
  if (!f.name.trim()) {
    toast("请填写规则名称", { type: "error" });
    return;
  }
  if (!f.connectionId) {
    toast("请选择该规则使用的连接", { type: "error" });
    return;
  }
  if (f.bindPort < 1 || f.bindPort > 65535) {
    toast("监听端口需在 1–65535 之间", { type: "error" });
    return;
  }
  if (
    (f.direction === "dynamic" || f.direction === "http") &&
    !["127.0.0.1", "::1"].includes(f.bindHost.trim())
  ) {
    toast("动态转发与 HTTP CONNECT 仅允许监听 127.0.0.1 或 ::1", { type: "error" });
    return;
  }
  if (f.direction === "remote" && f.bindPort === 0) {
    toast("远程转发必须指定服务器端口", { type: "error" });
    return;
  }
  if (
    f.direction !== "dynamic" &&
    f.direction !== "http" &&
    (f.targetPort < 1 || f.targetPort > 65535)
  ) {
    toast("目标端口需在 1–65535 之间", { type: "error" });
    return;
  }
  try {
    await forwardSaveRule({
      id: editingId.value ?? "",
      name: f.name.trim(),
      connectionId: f.connectionId,
      direction: f.direction,
      bindHost: f.bindHost.trim() || "127.0.0.1",
      bindPort: f.bindPort,
      targetHost: f.targetHost.trim(),
      targetPort: f.targetPort,
      enabled: f.enabled,
      createdAt: "",
      tunnel: null,
    });
    showForm.value = false;
    await reload();
    toast(editingId.value ? "规则已更新" : "规则已创建", { type: "success" });
  } catch (e) {
    toast(`保存失败：${e}`, { type: "error" });
  }
}

async function remove(rule: ForwardRule): Promise<void> {
  const ok = await confirmDialog({
    title: "删除端口转发规则",
    message: `将删除「${rule.name}」${
      rule.tunnel ? "，其运行中的隧道会一并停止。" : "。"
    }此操作不可恢复。`,
    type: "warning",
  });
  if (!ok) return;
  try {
    await forwardDeleteRule(rule.id);
    await reload();
    toast("已删除", { type: "success" });
  } catch (e) {
    toast(`删除失败：${e}`, { type: "error" });
  }
}

async function toggleEnabled(rule: ForwardRule, enabled: boolean): Promise<void> {
  try {
    await forwardSetEnabled(rule.id, enabled);
    await reload();
  } catch (e) {
    toast(`更新失败：${e}`, { type: "error" });
  }
}

async function start(rule: ForwardRule): Promise<void> {
  pendingId.value = rule.id;
  try {
    const port = await forwardStart(rule.id);
    toast(`隧道已启动，实际监听端口 ${port}`, { type: "success" });
    await reload();
  } catch (e) {
    toast(`启动失败：${e}`, { type: "error" });
  } finally {
    pendingId.value = null;
  }
}

async function stop(rule: ForwardRule): Promise<void> {
  pendingId.value = rule.id;
  try {
    await forwardStop(rule.id);
    await reload();
  } catch (e) {
    toast(`停止失败：${e}`, { type: "error" });
  } finally {
    pendingId.value = null;
  }
}

/** 运行时显示用的实际端口：规则里写的端口为 0（让系统挑）时，隧道起来后
    才知道落在哪 —— 但 TunnelStatus 只带 ruleId 不带端口，所以这里只能显示
    「随机」占位，由 start() 的 toast 告知真实端口。 */
function directionLabel(direction: ForwardDirection): string {
  return direction === "local"
    ? "本地 -L"
    : direction === "remote"
      ? "远程 -R"
      : direction === "http"
        ? "HTTP CONNECT"
        : "动态 -D";
}

function displayPort(rule: ForwardRule): string {
  if (rule.bindPort === 0 && rule.tunnel) return "随机";
  return String(rule.bindPort);
}
</script>

<template>
  <section class="settings-block">
    <div class="block-head">
      <h2 class="block-title">转发规则</h2>
      <MyButton size="small" variant="primary" @click="openNew">
        <MyIcon :size="13" name="Plus" />
        新建规则
      </MyButton>
    </div>

    <p class="block-hint">
      通过 SSH 隧道把远端服务映射到本机（本地转发），把本机服务暴露给远端（远程转发），或提供仅本机可用的 SOCKS5 代理（动态转发）。规则保存在本地数据库中，凭据仍由对应连接保管。
      隧道启动时后端会为该规则单独建立一条 SSH 连接，因此关闭配置它的终端标签不会影响隧道。应用重启后规则保持停止状态——需要时手动启动，避免每次开机都静默开放端口。
    </p>

    <!-- 规则表 -->
    <div v-if="loading" class="fwd-empty" role="status" aria-live="polite">正在加载转发规则…</div>
    <div v-else-if="rules.length === 0" class="fwd-empty">暂无端口转发规则</div>
    <table v-else class="fwd-table">
      <thead>
        <tr>
          <th>名称</th>
          <th>方向</th>
          <th>监听</th>
          <th>目标</th>
          <th>状态</th>
          <th>操作</th>
        </tr>
      </thead>
      <tbody>
        <tr v-for="r in rules" :key="r.id">
          <td>
            <div class="cell-name">{{ r.name }}</div>
            <div class="cell-sub" :class="{ missing: connectionMissing(r.connectionId) }">
              {{ connectionName(r.connectionId) }}
            </div>
          </td>
          <td>
            <span class="dir-tag" :class="r.direction">{{ directionLabel(r.direction) }}</span>
          </td>
          <td class="mono">{{ r.bindHost }}:{{ displayPort(r) }}</td>
          <td class="mono">{{ r.direction === "dynamic" ? "由 SOCKS5 客户端指定" : r.direction === "http" ? "由 HTTP CONNECT 客户端指定" : `${r.targetHost}:${r.targetPort}` }}</td>
          <td>
            <span v-if="r.tunnel" class="state-tag" :class="r.tunnel.state" :role="r.tunnel.state === 'error' ? 'alert' : undefined">
              {{ r.tunnel.state === "error" ? "错误" : "运行中" }}
            </span>
            <span v-else class="state-tag idle">已停止</span>
            <div v-if="r.tunnel && r.tunnel.state !== 'error'" class="cell-sub">
              ↑{{ formatBytes(r.tunnel.bytesOut) }} ↓{{ formatBytes(r.tunnel.bytesIn) }}
              <span v-if="r.tunnel.connections">· {{ r.tunnel.connections }} 连接</span>
            </div>
            <div v-else-if="r.tunnel && r.tunnel.error" class="cell-sub err" role="alert">{{ r.tunnel.error }}</div>
          </td>
          <td class="ops">
            <MyButton
              v-if="!r.tunnel"
              size="small"
              variant="primary"
              :loading="pendingId === r.id"
              :disabled="connectionMissing(r.connectionId)"
              @click="start(r)"
            >
              启动
            </MyButton>
            <MyButton
              v-else
              size="small"
              :loading="pendingId === r.id"
              @click="stop(r)"
            >
              停止
            </MyButton>
            <MyButton size="small" @click="openEdit(r)">编辑</MyButton>
            <MyButton size="small" variant="danger" @click="remove(r)">删除</MyButton>
          </td>
        </tr>
      </tbody>
    </table>

    <!-- 新建 / 编辑表单 -->
    <div v-if="showForm" class="fwd-form">
      <div class="form-title">{{ editingId ? "编辑规则" : "新建规则" }}</div>
      <div class="form-grid">
        <label class="field">
          <span class="field-label">名称</span>
          <MyInput v-model="form.name" placeholder="例如：数据库隧道" />
        </label>
        <label class="field">
          <span class="field-label">使用连接</span>
          <MySelect
            v-model="form.connectionId"
            :options="CONNECTION_OPTIONS"
            placeholder="选择连接"
          />
        </label>
        <label class="field">
          <span class="field-label">方向</span>
          <MySelect
            v-model="form.direction"
            :options="DIRECTION_OPTIONS"
            :clearable="false"
          />
        </label>
        <label class="field">
          <span class="field-label">监听地址</span>
          <MyInput
            v-model="form.bindHost"
            :disabled="isDynamic"
            placeholder="127.0.0.1"
          />
        </label>
        <label class="field">
          <span class="field-label">监听端口</span>
          <MyNumberField
            :model-value="form.bindPort"
            :min="1"
            :max="65535"
            :precision="0"
            :error="bindPortError()"
            placeholder="1–65535"
            @update:model-value="form.bindPort = $event ?? 0"
          />
        </label>
        <label v-if="!isDynamic" class="field">
          <span class="field-label">目标主机</span>
          <MyInput v-model="form.targetHost" placeholder="127.0.0.1" />
        </label>
        <label v-if="!isDynamic" class="field">
          <span class="field-label">目标端口</span>
          <MyNumberField
            :model-value="form.targetPort"
            :min="1"
            :max="65535"
            :precision="0"
            :error="targetPortError()"
            placeholder="1–65535"
            @update:model-value="form.targetPort = $event ?? 0"
          />
        </label>
      </div>
      <div class="form-hint">
        动态转发：仅在 <b>{{ form.bindHost }}:{{ form.bindPort }}</b> 提供无认证 SOCKS5 代理，目标由客户端指定，仅供本机使用。
      本地转发：连上 <b>{{ form.bindHost }}:{{ form.bindPort }}</b> 即等于访问远端的
        <b>{{ form.targetHost }}:{{ form.targetPort }}</b>（目标地址相对 SSH 服务器解析）。
        远程转发：SSH 服务器监听 <b>{{ form.bindHost }}:{{ form.bindPort }}</b>，把连接转回本机的
        <b>{{ form.targetHost }}:{{ form.targetPort }}</b>（需服务器开启 AllowTcpForwarding）。
      </div>
      <div class="form-ops">
        <MyButton size="small" variant="primary" @click="save">保存</MyButton>
        <MyButton size="small" @click="showForm = false">取消</MyButton>
      </div>
    </div>
  </section>
</template>

<style scoped>
.block-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  margin-bottom: 8px;
}

.fwd-empty {
  padding: 24px 0;
  font-size: var(--fs-xs);
  color: var(--text-tertiary);
  text-align: center;
}

.fwd-table {
  display: block;
  width: 100%;
  max-width: 100%;
  overflow-x: auto;
  border-collapse: collapse;
  font-size: var(--fs-sm);
}

.fwd-table th {
  padding: 6px 8px;
  border-bottom: 1px solid var(--border-subtle);
  font-weight: 500;
  color: var(--text-secondary);
  text-align: left;
  white-space: nowrap;
}

.fwd-table td {
  padding: 8px;
  border-bottom: 1px solid var(--border-subtle);
  vertical-align: top;
}

.cell-name {
  color: var(--text-primary);
  font-weight: 500;
}

.cell-sub {
  margin-top: 4px;
  font-size: var(--fs-xs);
  color: var(--text-secondary);
  font-variant-numeric: tabular-nums;
}

.cell-sub.missing {
  color: var(--warning);
}

.cell-sub.err {
  color: var(--danger);
}

.mono {
  font-family: var(--font-mono);
  color: var(--text-secondary);
  white-space: nowrap;
}

.dir-tag {
  display: inline-block;
  padding: 1px 6px;
  border-radius: var(--radius-sm);
  font-size: var(--fs-xs);
  white-space: nowrap;
}

.dir-tag.local {
  background: var(--accent-subtle);
  color: var(--accent);
}

.dir-tag.remote {
  background: var(--success-muted);
  color: var(--success);
}

.dir-tag.http {
  background: var(--accent-subtle);
  color: var(--accent);
}

.dir-tag.dynamic {
  background: var(--warning-muted);
  color: var(--warning);
}

.state-tag {
  display: inline-block;
  padding: 1px 6px;
  border-radius: var(--radius-sm);
  font-size: var(--fs-xs);
}

.state-tag.listening,
.state-tag.forwarding {
  background: var(--success-muted);
  color: var(--success);
}

.state-tag.error {
  background: var(--error-muted);
  color: var(--danger);
}

.state-tag.idle {
  background: var(--bg-elevated);
  color: var(--text-secondary);
}

.ops {
  display: flex;
  gap: 4px;
  flex-wrap: wrap;
}

.fwd-form {
  min-width: 0;
  margin-top: 16px;
  padding: 16px;
  border: 1px solid var(--glass-border);
  border-radius: var(--radius-lg);
  background: var(--glass-bg);
  box-shadow: var(--glass-highlight), var(--shadow-sm);
}

.form-title {
  margin-bottom: 12px;
  font-size: var(--fs-sm);
  font-weight: 600;
  color: var(--text-primary);
}

.form-grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 10px 14px;
}

.field {
  display: flex;
  flex-direction: column;
  gap: 4px;
  min-width: 0;
}

.field-label {
  font-size: var(--fs-xs);
  color: var(--text-secondary);
}

.form-hint {
  margin-top: 10px;
  font-size: var(--fs-xs);
  color: var(--text-secondary);
  line-height: 1.6;
}

.form-ops {
  display: flex;
  gap: 8px;
  margin-top: 12px;
}
</style>
