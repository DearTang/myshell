<!-- 拖拽上传的三层反馈：落点提示 / 准备中 / 进度浮层。
     纯展示组件：传输状态与能力探测留在 TerminalPanel，这里只做格式化与布局。
     版式对齐 ZmodemProgressOverlay 与 SftpPanel 的 transfer-overlay。 -->
<script setup lang="ts">
import { computed } from "vue";
import { MyButton, MyIcon, MyProgress } from "myui";
import { formatBytes, formatDuration, formatPercent, formatRate } from "@/utils/format";

interface DropTransferState {
  phase: "upload";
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

const props = defineProps<{
  fileDropActive: boolean;
  dropPreparing: boolean;
  transfer: DropTransferState | null;
  /** 由父组件每 500ms 推进一次，驱动已用时间 / 速度 / 剩余刷新。 */
  now: number;
}>();

const emit = defineEmits<{ cancel: []; close: [] }>();

const pct = computed(() => {
  const t = props.transfer;
  if (!t || t.bytesTotal <= 0) return 0;
  return Math.min(100, Math.round((t.bytesDone / t.bytesTotal) * 100));
});

const elapsed = computed(() => {
  const t = props.transfer;
  if (!t || t.startTime <= 0) return 0;
  return (props.now - t.startTime) / 1000;
});

const speed = computed(() =>
  elapsed.value > 1 ? (props.transfer?.bytesDone ?? 0) / elapsed.value : 0,
);

const remaining = computed(() => {
  const t = props.transfer;
  const sp = speed.value;
  return sp > 0 && t !== null && t.bytesTotal > 0 ? (t.bytesTotal - t.bytesDone) / sp : Infinity;
});

function fmtSize(bytes: number): string {
  return bytes === 0 ? "—" : formatBytes(bytes);
}

function fmtClock(epochMs: number): string {
  if (!epochMs) return "—";
  const d = new Date(epochMs);
  return [d.getHours(), d.getMinutes(), d.getSeconds()]
    .map((n) => String(n).padStart(2, "0"))
    .join(":");
}
</script>

<template>
  <!-- 拖入时：落点提示（覆盖终端区，不吃点击）。 -->
  <div v-if="fileDropActive" class="drop-hint">
    <MyIcon :size="22" name="Upload" />
    <span>松开上传到当前目录（支持文件夹）</span>
  </div>

  <!-- 松手后：能力探测（SFTP 子系统 + exec 脚本各最多 8s）与 cwd 探针期间
       不能没有任何反馈 —— 此前这段静默十几秒，用户以为拖拽没生效。 -->
  <div v-else-if="dropPreparing" class="drop-hint">
    <span class="spinner">
      <MyIcon :size="16" name="Loading" spin />
    </span>
    <span>正在准备上传（检测服务器传输能力）…</span>
  </div>

  <!-- 传输中 / 完成后的进度浮层：四行 + 错误列表。 -->
  <div v-if="transfer" class="transfer-overlay">
    <div class="tx-row1">
      <div class="tx-left">
        <span class="tx-arrow">↑</span>
        <span class="tx-label">
          {{ transfer.done ? "上传完成" : "上传中" }}
        </span>
        <span v-if="transfer.fileCount > 1" class="tx-count">
          {{ Math.min(transfer.fileIndex + (transfer.done ? 0 : 1), transfer.fileCount) }}/{{ transfer.fileCount }}
        </span>
        <span class="tx-file">{{ transfer.currentFile || "准备中…" }}</span>
      </div>
      <MyButton v-if="transfer.done" variant="primary" size="small" @click="emit('close')">
        关闭
      </MyButton>
      <MyButton v-else variant="danger" size="small" @click="emit('cancel')">取消</MyButton>
    </div>
    <MyProgress class="tx-bar" :percentage="pct" :stroke-width="8" :show-text="false" />
    <div class="tx-row3">
      <span>
        {{ fmtSize(transfer.bytesDone) }} / {{ fmtSize(transfer.bytesTotal) }}
        <template v-if="transfer.bytesTotal > 0">({{ formatPercent(pct) }})</template>
      </span>
      <span class="tx-num">{{ speed >= 1 ? formatRate(speed) : "—" }}</span>
    </div>
    <div class="tx-row4">
      <span>开始 {{ fmtClock(transfer.startTime) }}</span>
      <span>已用 {{ formatDuration(elapsed) }}</span>
      <span>剩余 {{ transfer.done ? "—" : formatDuration(remaining) }}</span>
    </div>
    <div v-if="transfer.done && transfer.errors.length > 0" class="tx-errors">
      <div v-for="(er, i) in transfer.errors.slice(0, 3)" :key="i">• {{ er }}</div>
      <div v-if="transfer.errors.length > 3">…等 {{ transfer.errors.length }} 个错误</div>
    </div>
  </div>
</template>

<style scoped>
/* 落点 / 准备中提示（虚线框居中，不吃点击） */
.drop-hint {
  position: absolute;
  inset: 8px;
  z-index: 20;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 8px;
  border: 2px dashed var(--accent-primary);
  border-radius: var(--radius-md);
  background: var(--accent-primary-muted);
  color: var(--text-primary);
  font-size: var(--fs-sm);
  font-weight: 600;
  pointer-events: none;
}

.spinner {
  display: inline-flex;
}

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
  color: var(--text-primary);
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

@media (prefers-reduced-motion: reduce) {
  .tx-bar :deep(.my-progress__inner) {
    transition: none !important;
  }
}

:global(html.motion-off) .tx-bar :deep(.my-progress__inner) {
  transition: none !important;
}

.tx-errors {
  color: var(--error);
  max-height: 42px;
  overflow-y: auto;
  line-height: 1.4;
}
</style>
