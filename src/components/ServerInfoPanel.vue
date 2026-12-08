<!-- 服务器监控条（活动 SSH 终端）：5s 轮询 sshGetServerInfo，展示 主机/IP、系统/CPU/内存/磁盘
     占用与 stale 标记；悬停整条弹出详情浮窗（负载/Swap/运行时长/进程数/磁盘 I/O/网络/延迟）。
     自 src-legacy/components/ServerInfoPanel.tsx 原样移植；占用条由本地 div 换为 myui
     MyProgress（status 档位直接取 MyShell 语义令牌）。 -->
<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from "vue";
import { MyIcon, MyPopover, MyProgress } from "myui";
import { sshGetServerInfo, type ServerInfo } from "@/api";
import { formatBytes, formatPercent, formatRate } from "@/utils/format";

defineOptions({ name: "ServerInfoPanel" });

interface Props {
  sessionId: string;
  active: boolean;
  /** 主机标识：IP 段与详情浮窗标题。 */
  host: string;
  port: number;
  username: string;
}

const props = defineProps<Props>();

const info = ref<ServerInfo | null>(null);
const error = ref<string | null>(null);

// 悬停详情浮窗的开关必须早于下面的轮询 watch 声明：watch 是 immediate，
// 首次执行就会写 detailOpen（切会话时关闭浮窗），晚于声明会踩 TDZ。
const detailOpen = ref(false);
let openTimer: ReturnType<typeof setTimeout> | undefined;
let closeTimer: ReturnType<typeof setTimeout> | undefined;

// 轮询语义与旧版 useEffect 一致：仅 active 时启动；立即刷一次，之后每 5s 一次；
// 依赖变化时取消在途请求的落库并清理定时器。
// 切换会话必须清空 info/error：旧机器（如 16 核/62G 内存）的数据若留着，
// 新会话首个响应回来前会一直显示上一台机器的值，看起来就是「信息在不同
// 会话间跳动」。清空后立即显示「加载中…」，语义正确且不误导。
watch(
  () => [props.sessionId, props.active] as const,
  ([sessionId, active]) => {
    info.value = null;
    error.value = null;
    detailOpen.value = false;
    if (!active) return;
    let cancelled = false;
    let tid: ReturnType<typeof setInterval> | undefined;
    // 连续失败熔断：会话被删除/死亡后，轮询只会每 5s 刷一条错（日志实测
    // 单个死会话一天被重试 7104 次）。连续 2 次失败即停表；sessionId/active
    // 变化时本 watch 重建，自动恢复轮询。
    let fails = 0;
    const refresh = async (): Promise<void> => {
      try {
        const v = await sshGetServerInfo(sessionId);
        // 双重保险：cancelled 覆盖「watch 已重建」，这里再比对 sessionId
        // 覆盖「同一 watch 内 sessionId 又变了」的极端时序（Vue 的 watch
        // 清理是同步的，但 await 之后的值仍可能来自旧请求）。
        if (!cancelled && sessionId === props.sessionId) {
          info.value = v;
          error.value = null;
          fails = 0;
        }
      } catch (e) {
        if (!cancelled && sessionId === props.sessionId) {
          error.value = String(e);
          if (++fails >= 2 && tid !== undefined) {
            clearInterval(tid);
            tid = undefined;
          }
        }
      }
    };
    void refresh();
    tid = setInterval(() => {
      void refresh();
    }, 5000);
    return () => {
      cancelled = true;
      if (tid !== undefined) clearInterval(tid);
    };
  },
  { immediate: true },
);

const stale = computed(() => info.value?.stale ?? false);

// ── 主机标识（IP 段）──
const displayHost = computed(() => {
  const h = props.host || "—";
  return props.port && props.port !== 22 ? `${h}:${props.port}` : h;
});
const hostLine = computed(() => {
  const user = props.username ? `${props.username}@` : "";
  const port = props.port && props.port !== 22 ? `:${props.port}` : "";
  return `${user}${props.host || "—"}${port}`;
});

// ── 悬停详情浮窗 ──
// MyPopover 的 hover trigger 没有 showDelay（mouseenter 立即置开），所以
// 这里把 trigger 设为 focus（anchor 不可聚焦，鼠标不会触发），改用受控
// modelValue + 外层 mouseenter/mouseleave 计时：400ms 门槛避免扫过底栏就
// 弹窗；关闭给 120ms 宽限，防止在相邻 chip 间移动时闪烁。
function clearOpenTimer(): void {
  if (openTimer !== undefined) {
    clearTimeout(openTimer);
    openTimer = undefined;
  }
}

function clearCloseTimer(): void {
  if (closeTimer !== undefined) {
    clearTimeout(closeTimer);
    closeTimer = undefined;
  }
}

function onHoverEnter(): void {
  clearCloseTimer();
  if (!info.value || detailOpen.value) return;
  clearOpenTimer();
  openTimer = setTimeout(() => {
    openTimer = undefined;
    detailOpen.value = true;
  }, 400);
}

function onHoverLeave(): void {
  clearOpenTimer();
  clearCloseTimer();
  closeTimer = setTimeout(() => {
    closeTimer = undefined;
    detailOpen.value = false;
  }, 120);
}

onUnmounted(() => {
  clearOpenTimer();
  clearCloseTimer();
});

// 磁盘文案拼成完整字符串（与旧版模板字符串逐字一致，避免模板空白折叠差异）。
const diskContent = computed(() => {
  const d = info.value;
  if (!d) return "";
  const base = `总 ${formatBytes(d.diskTotalBytes)} (${formatPercent(d.diskTotalPct)})`;
  if (d.diskMaxMount) {
    return `${base} · 最高 ${d.diskMaxMount} ${d.diskMaxUsed}/${d.diskMaxSize} (${formatPercent(d.diskMaxPct)})`;
  }
  return base;
});

// ── 详情浮窗文本 ──
const memAvailableBytes = computed(() => {
  const d = info.value;
  if (!d) return 0;
  return Math.max(0, d.memTotalBytes - d.memUsedBytes);
});

const loadText = computed(() => {
  const d = info.value;
  if (!d) return "—";
  return `${d.loadavg1.toFixed(2)} / ${d.loadavg5.toFixed(2)} / ${d.loadavg15.toFixed(2)}`;
});

const swapText = computed(() => {
  const d = info.value;
  if (!d) return "—";
  if (!d.swapTotalBytes) return "未启用";
  return `${formatBytes(d.swapUsedBytes)} / ${formatBytes(d.swapTotalBytes)}`;
});

const diskMaxText = computed(() => {
  const d = info.value;
  if (!d) return "—";
  if (!d.diskMaxMount) return "—";
  return `${d.diskMaxMount}（${d.diskMaxUsed}/${d.diskMaxSize}，${formatPercent(d.diskMaxPct)}）`;
});

/** 运行时长按「天/小时/分」显示；formatDuration 面向传输剩余时间，
 *  不换算天，长时间开机的机器会显示成几百小时。 */
function formatUptime(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds <= 0) return "—";
  const days = Math.floor(seconds / 86400);
  const hours = Math.floor((seconds % 86400) / 3600);
  const minutes = Math.floor((seconds % 3600) / 60);
  if (days > 0) return `${days}天 ${hours}小时`;
  if (hours > 0) return `${hours}小时 ${minutes}分`;
  return `${minutes}分`;
}

// 占用条阈值配色（>85% 红 / >60% 黄 / 其余绿），经 myui→EP 主题桥取 MyShell 令牌。
function barStatus(pct: number): "success" | "warning" | "exception" {
  if (pct > 85) return "exception";
  if (pct > 60) return "warning";
  return "success";
}

function barColor(pct: number): string {
  if (pct > 85) return "var(--error)";
  if (pct > 60) return "var(--warning)";
  return "var(--success)";
}

// EP 的 percentage 需夹在 0-100（旧版 UsageBar 渲染前同样夹取）。
function clampPct(pct: number): number {
  return Math.max(0, Math.min(100, pct));
}
</script>

<template>
  <MyPopover
    v-model="detailOpen"
    placement="top-start"
    trigger="focus"
    :popper-style="{ width: 'min(560px, calc(100vw - 32px))' }"
  >
    <div class="server-info" @mouseenter="onHoverEnter" @mouseleave="onHoverLeave">
      <!-- 主机标识：底栏只跟一台服务器，IP 就是「这是哪台」的区分条件。 -->
      <div class="group is-divided">
        <div class="chip" :class="{ stale }">
          <span class="chip-icon"><MyIcon :size="12" name="Connection" /></span>
          <span class="chip-label">主机</span>
          <span class="chip-content">{{ displayHost }}</span>
        </div>
      </div>
      <div v-if="!info && !error" class="hint-loading">加载中…</div>
      <div v-if="error" class="hint-error">{{ error }}</div>
      <template v-if="info">
        <div class="group is-divided">
          <!-- Single-row metric chip: icon + label + content + optional bar, all
               inline. Designed for a compact bottom status bar. -->
          <div class="chip" :class="{ stale }">
            <span class="chip-icon"><MyIcon :size="12" name="Files" /></span>
            <span class="chip-label">系统</span>
            <span class="chip-content">{{ info.osPretty || "unknown" }}</span>
          </div>
        </div>
        <div class="group is-divided">
          <div class="chip" :class="{ stale }">
            <span class="chip-icon"><MyIcon :size="12" name="Cpu" /></span>
            <span class="chip-label">CPU</span>
            <span class="chip-content">{{ info.cpuCores }} 核 <span class="chip-num" :style="{ color: barColor(info.cpuUsagePct) }">{{ formatPercent(info.cpuUsagePct, 1) }}</span></span>
            <div class="usage-bar" :class="{ stale }">
              <MyProgress
                :percentage="clampPct(info.cpuUsagePct)"
                :status="barStatus(info.cpuUsagePct)"
                :stroke-width="4"
                :show-text="false"
              />
            </div>
          </div>
        </div>
        <div class="group is-divided">
          <div class="chip" :class="{ stale }">
            <span class="chip-icon"><MyIcon :size="12" name="TrendCharts" /></span>
            <span class="chip-label">内存</span>
            <span class="chip-content">
              <span class="chip-num">{{ formatBytes(info.memUsedBytes) }}/{{ formatBytes(info.memTotalBytes) }}</span> <span class="chip-num" :style="{ color: barColor(info.memUsagePct) }">{{ formatPercent(info.memUsagePct) }}</span>
            </span>
            <div class="usage-bar" :class="{ stale }">
              <MyProgress
                :percentage="clampPct(info.memUsagePct)"
                :status="barStatus(info.memUsagePct)"
                :stroke-width="4"
                :show-text="false"
              />
            </div>
          </div>
        </div>
        <div class="group">
          <div class="chip" :class="{ stale }">
            <span class="chip-icon"><MyIcon :size="12" name="DataLine" /></span>
            <span class="chip-label">磁盘</span>
            <span class="chip-content"><span class="chip-num" :style="{ color: barColor(info.diskMaxPct) }">{{ diskContent }}</span></span>
            <div class="usage-bar" :class="{ stale }">
              <MyProgress
                :percentage="clampPct(info.diskMaxPct)"
                :status="barStatus(info.diskMaxPct)"
                :stroke-width="4"
                :show-text="false"
              />
            </div>
          </div>
        </div>
        <span v-if="stale" class="stale-flag" role="status" title="刷新超时，显示的是上次数据">
          <MyIcon :size="10" name="Warning" aria-hidden="true" />
          数据过期
        </span>
      </template>
    </div>

    <template #content>
      <div
        v-if="info"
        class="sip-detail"
        :class="{ stale }"
        @mouseenter="clearCloseTimer"
        @mouseleave="onHoverLeave"
      >
        <div class="sip-head">
          <span class="sip-host">{{ hostLine }}</span>
          <span v-if="info.hostname" class="sip-hostname">{{ info.hostname }}</span>
          <span v-if="stale" class="sip-stale">数据过期</span>
        </div>
        <div class="sip-grid">
          <section class="sip-section">
            <h4 class="sip-title">系统</h4>
            <dl class="sip-rows">
              <div class="sip-row"><dt>发行版</dt><dd>{{ info.osPretty || "—" }}</dd></div>
              <div class="sip-row"><dt>内核</dt><dd>{{ info.kernel || "—" }}</dd></div>
              <div class="sip-row"><dt>运行时长</dt><dd>{{ formatUptime(info.uptimeSecs) }}</dd></div>
              <div class="sip-row"><dt>进程数</dt><dd>{{ info.processes || "—" }}</dd></div>
            </dl>
          </section>
          <section class="sip-section">
            <h4 class="sip-title">CPU</h4>
            <dl class="sip-rows">
              <div class="sip-row"><dt>型号</dt><dd :title="info.cpuModel">{{ info.cpuModel || "—" }}</dd></div>
              <div class="sip-row"><dt>核心数</dt><dd>{{ info.cpuCores || "—" }}</dd></div>
              <div class="sip-row"><dt>使用率</dt><dd :style="{ color: barColor(info.cpuUsagePct) }">{{ formatPercent(info.cpuUsagePct, 1) }}</dd></div>
              <div class="sip-row"><dt>负载</dt><dd>{{ loadText }}</dd></div>
            </dl>
          </section>
          <section class="sip-section">
            <h4 class="sip-title">内存</h4>
            <dl class="sip-rows">
              <div class="sip-row"><dt>已用 / 总量</dt><dd>{{ formatBytes(info.memUsedBytes) }} / {{ formatBytes(info.memTotalBytes) }}</dd></div>
              <div class="sip-row"><dt>可用</dt><dd>{{ formatBytes(memAvailableBytes) }}</dd></div>
              <div class="sip-row"><dt>使用率</dt><dd :style="{ color: barColor(info.memUsagePct) }">{{ formatPercent(info.memUsagePct) }}</dd></div>
              <div class="sip-row"><dt>Swap</dt><dd>{{ swapText }}</dd></div>
            </dl>
          </section>
          <section class="sip-section">
            <h4 class="sip-title">磁盘</h4>
            <dl class="sip-rows">
              <div class="sip-row"><dt>总占用</dt><dd>{{ formatBytes(info.diskUsedBytes) }} / {{ formatBytes(info.diskTotalBytes) }} ({{ formatPercent(info.diskTotalPct) }})</dd></div>
              <div class="sip-row"><dt>最高分区</dt><dd :title="info.diskMaxDev">{{ diskMaxText }}</dd></div>
              <div class="sip-row"><dt>读写速率</dt><dd>读 {{ formatRate(info.diskReadBps) }} · 写 {{ formatRate(info.diskWriteBps) }}</dd></div>
            </dl>
          </section>
          <section class="sip-section">
            <h4 class="sip-title">网络</h4>
            <dl class="sip-rows">
              <div class="sip-row"><dt>下行</dt><dd>{{ formatRate(info.netRxBps) }}</dd></div>
              <div class="sip-row"><dt>上行</dt><dd>{{ formatRate(info.netTxBps) }}</dd></div>
              <div class="sip-row"><dt>延迟</dt><dd>{{ info.latencyMs ? `${info.latencyMs} ms` : "—" }}</dd></div>
            </dl>
          </section>
        </div>
      </div>
    </template>
  </MyPopover>
</template>

<style scoped>
/* 旧版对应组件为全内联样式，此处逐条转为 scoped CSS；色值一律走令牌。 */

/* MyPopover 的触发器是 inline span，直接包住整条底栏时必须撑满：
   .shell-bottom 是 flex column，span 作为 flex item 会被 stretch，但
   flex 之外（探针/未来布局变化）会收缩到内容宽度，整条底栏背景只铺一半。 */
:global(.shell-bottom > .my-popover__trigger) {
  display: flex;
  width: 100%;
}

.server-info {
  width: 100%;
  height: 36px;
  min-height: 36px;
  /* 底栏与命令栏并排同属一行，实心度插值必须一致（--glass-bg），
     否则有壁纸时两段交界处会露出色差带。 */
  background: var(--glass-bg);
  backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation, 180%));
  -webkit-backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation, 180%));
  border-top: 1px solid var(--border-subtle);
  display: flex;
  align-items: stretch;
  overflow-x: auto;
  overflow-y: hidden;
}

.hint-loading {
  padding: 0 16px;
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
  align-self: center;
}

.hint-error {
  padding: 0 14px;
  font-size: var(--fs-2xs);
  color: var(--error);
  align-self: center;
}

.group.is-divided {
  border-right: 1px solid var(--border-subtle);
}

.chip {
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 0 12px;
  height: 100%;
  opacity: 1;
  min-width: 0;
}

.chip.stale {
  opacity: 0.55;
}

.chip-icon {
  font-size: var(--fs-xs);
  flex-shrink: 0;
}

.chip-label {
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
  font-weight: 600;
  letter-spacing: 0.3px;
  text-transform: uppercase;
  white-space: nowrap;
  flex-shrink: 0;
}

.chip-num {
  font-variant-numeric: tabular-nums;
}

.chip-content {
  display: block;
  text-align: right;
  font-size: var(--fs-xs);
  color: var(--text-primary);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
  min-width: 0;
}

/* 占用条：40×4px 迷你条。myui MyProgress（自绘）+ 少量 :deep 微调，
   使其与旧版本地 UsageBar 像素级一致（轨道色 --bg-input、圆角 2px、
   width .4s/background .3s 过渡）；填充色由 status 档位取语义色。 */
.usage-bar {
  width: 40px;
  height: 4px;
  border-radius: 2px;
  overflow: hidden;
  opacity: 1;
  flex-shrink: 0;
}

.usage-bar.stale {
  opacity: 0.4;
}

.usage-bar :deep(.my-progress) {
  width: 100%;
}

.usage-bar :deep(.my-progress__bar) {
  background-color: var(--bg-input);
  border-radius: 2px;
}

.usage-bar :deep(.my-progress__inner) {
  border-radius: 2px;
  transition: width var(--duration-normal) var(--ease-in-out), background-color var(--duration-fast);
}

.stale-flag {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  margin-left: auto;
  align-self: center;
  padding: 0 12px;
  font-size: var(--fs-2xs);
  color: var(--warning);
  white-space: nowrap;
}

/* ── 悬停详情浮窗（内容体由 MyPopover teleport 到 body，样式经 scoped
      属性仍能命中，因为模板节点带 data-v）。── */
.sip-detail {
  padding: 12px 14px 14px;
  color: var(--text-primary);
  font-size: var(--fs-xs);
}

.sip-detail.stale {
  opacity: 0.6;
}

.sip-head {
  display: flex;
  align-items: baseline;
  gap: 8px;
  margin-bottom: 10px;
  padding-bottom: 8px;
  border-bottom: 1px solid var(--border-subtle);
}

.sip-host {
  font-weight: 600;
  font-variant-numeric: tabular-nums;
}

.sip-hostname {
  color: var(--text-secondary);
}

.sip-stale {
  margin-left: auto;
  color: var(--warning);
  font-size: var(--fs-2xs);
  white-space: nowrap;
}

.sip-grid {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 12px 20px;
}

.sip-title {
  margin: 0 0 4px;
  font-size: var(--fs-2xs);
  font-weight: 600;
  color: var(--text-secondary);
  letter-spacing: 0.3px;
}

.sip-rows {
  margin: 0;
}

.sip-row {
  display: flex;
  gap: 10px;
  line-height: 1.6;
}

.sip-row dt {
  flex: 0 0 68px;
  color: var(--text-secondary);
  font-size: var(--fs-2xs);
}

.sip-row dd {
  margin: 0;
  min-width: 0;
  font-variant-numeric: tabular-nums;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
</style>
