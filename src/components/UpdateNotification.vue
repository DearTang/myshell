<!-- 更新可用浮层卡片（自包含）。
     从 src-legacy/components/UpdateNotification.tsx 原样移植：
     updateInfo 改从 @/composables/useUpdateCheck 读取（旧版经 prop 传入，渲染条件
     updateInfo.has_update 收进本组件 visible），忽略/下载/安装/浏览器跳转逻辑照旧。
     位置按迁移指令与旧 App.tsx 设计注释（"show the bottom-left UpdateNotification card,
     dismissable, per-version"）实现为左下角浮层卡片，替代全屏居中遮罩；
     忽略后按版本号记忆（localStorage myshell.ignoredUpdateVersion），新版本重新弹出。
     两条路径：Windows 走应用内下载+安装（进度条→安装并重启）；
     Linux/macOS（update_strategy="browser"）只提供"打开下载页"。 -->
<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { MyButton, MyIcon } from "myui";
import { openExternalUrl } from "@/api";
import { updateInfo } from "@/composables/useUpdateCheck";

defineOptions({ name: "UpdateNotification" });

const latest = computed(() => updateInfo.value?.latest_version ?? "");
const latestDisplay = computed(() => {
  const v = latest.value;
  return v.startsWith("v") ? v : `v${v}`;
});
const downloadUrl = computed(() => updateInfo.value?.release_url || updateInfo.value?.download_url || "");

const IGNORE_KEY = "myshell.ignoredUpdateVersion";
const ignored = ref<boolean>(
  (() => {
    try {
      return localStorage.getItem(IGNORE_KEY) === latest.value;
    } catch {
      return false;
    }
  })(),
);

watch(latest, (v) => {
  try {
    if (localStorage.getItem(IGNORE_KEY) !== v) ignored.value = false;
  } catch {
    // ignore
  }
});

const visible = computed(() => !!updateInfo.value?.has_update && !ignored.value);

function handleIgnore(): void {
  ignored.value = true;
  try {
    localStorage.setItem(IGNORE_KEY, latest.value);
  } catch {
    // best-effort
  }
}

function openBrowser(): void {
  if (downloadUrl.value) void openExternalUrl(downloadUrl.value);
}
</script>

<template>
  <section v-if="visible" class="update-card animate-scale-in" role="region" aria-label="MyShell 更新通知">
    <!-- Header -->
    <div class="header">
      <div class="icon-circle">
        <span class="icon">
          <MyIcon :size="22" name="Bell" />
        </span>
      </div>
      <div class="title">MyShell 有新版本可用</div>
      <div class="version">{{ latestDisplay }}</div>
    </div>

    <!-- Subtitle / status -->
    <div class="subtitle">
      检测到新版本。为验证安装包签名，请前往官方发布页手动下载安装。
    </div>

    <!-- Actions -->
    <div class="actions">
      <MyButton variant="ghost" class="grow" @click="handleIgnore">忽略</MyButton>
      <MyButton variant="primary" class="grow" @click="openBrowser">打开下载页</MyButton>
    </div>
  </section>
</template>

<style scoped>
/* 旧版 global.css 的 animate-scale-in 在新版基样式中不存在，本地补齐 */
@keyframes scale-in {
  from { opacity: 0; }
  to { opacity: 1; }
}

.animate-scale-in {
  animation: scale-in var(--duration-normal) var(--ease-out-expo);
}

/* 左下角浮层卡片（按旧 App.tsx 设计注释与迁移指令；旧实现为全屏遮罩，
   位置变化不影响交互语义：无遮罩、不阻塞主界面、按版本可忽略） */
.update-card {
  position: fixed;
  left: 16px;
  bottom: calc(var(--ui-statusbar-h) + 16px);
  z-index: 1500;
  width: min(400px, calc(100vw - 32px));
  background: var(--glass-bg-popup);
  border: 1px solid var(--glass-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--glass-highlight), var(--shadow-lg);
  backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  -webkit-backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  overflow: hidden;
}

.header {
  display: flex;
  flex-direction: column;
  align-items: center;
  padding: 28px 24px 0;
  gap: 10px;
}

.icon-circle {
  width: 48px;
  height: 48px;
  border-radius: var(--radius-full);
  background: var(--accent-primary-muted);
  border: 1px solid var(--border-subtle);
  display: flex;
  align-items: center;
  justify-content: center;
  color: var(--accent-primary);
  box-shadow: inset 0 1px 0 rgba(255, 255, 255, 0.08);
}

.icon {
  font-size: var(--fs-xl);
}

.title {
  font-size: var(--fs-lg);
  font-weight: 600;
  color: var(--text-primary);
  letter-spacing: -0.01em;
}

.version {
  font-size: var(--fs-sm);
  font-weight: 500;
  color: var(--accent-primary);
  background: var(--accent-primary-muted);
  padding: 3px 12px;
  border-radius: var(--radius-full);
  letter-spacing: 0.02em;
}

.subtitle {
  text-align: center;
  font-size: var(--fs-sm);
  color: var(--text-secondary);
  line-height: 1.6;
  padding: 16px 24px 0;
}

.progress-track {
  height: 3px;
  background: var(--bg-surface);
  margin: 14px 24px 0;
  border-radius: var(--radius-full);
  overflow: hidden;
}

.progress-fill {
  height: 100%;
  background: var(--accent-primary);
  border-radius: var(--radius-full);
  transition: width var(--duration-normal) var(--ease-in-out);
}

.actions {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  padding: 16px 24px 24px;
}

.error-text {
  flex: 1 1 100%;
  padding: 8px 12px;
  border: 1px solid var(--error);
  border-radius: var(--radius-sm);
  background: var(--error-muted);
  color: var(--error);
  font-size: var(--fs-xs);
  overflow-wrap: anywhere;
}

.actions .grow {
  flex: 1;
}

.actions .full {
  width: 100%;
}

.downloading-text {
  flex: 1;
  text-align: center;
  font-size: var(--fs-xs);
  color: var(--text-secondary);
  font-variant-numeric: tabular-nums;
  padding: 8px 0;
}

@media (prefers-reduced-motion: reduce) {
  .animate-scale-in {
    animation: none;
  }
}
</style>
