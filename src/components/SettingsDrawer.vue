<!-- 设置中心根组件 — 全屏覆盖面板：左分组导航 + 右内容卡（ompDesktop 的
     settings-page 布局）。首次访问某类目时才挂载对应分区（visited 懒加载），
     挂载后保持存活（v-show），使各分区的编辑状态跨类目切换保留。
     例外：McpSection 每次切入都重新拉取（旧版 useEffect 依赖 activeCategory 语义）。 -->
<script setup lang="ts">
import { computed, reactive, ref } from "vue";
import { MyButton, MyIcon } from "myui";
import AppearanceSection from "@/components/settings/AppearanceSection.vue";
import AiSection from "@/components/settings/AiSection.vue";
import McpSection from "@/components/settings/McpSection.vue";
import MultiWindowSection from "@/components/settings/MultiWindowSection.vue";
import TransferSection from "@/components/settings/TransferSection.vue";
import ForwardSection from "@/components/settings/ForwardSection.vue";
import SecuritySection from "@/components/settings/SecuritySection.vue";
import DataSection from "@/components/settings/DataSection.vue";
import QuickCommandsSection from "@/components/settings/QuickCommandsSection.vue";
import AuditSection from "@/components/settings/AuditSection.vue";

defineOptions({ name: "SettingsDrawer" });

interface Props {
  connectionCount: number;
}

defineProps<Props>();

const emit = defineEmits<{
  close: [];
  refresh: [];
  "open-quick-commands": [];
}>();

const categories = [
  { id: "appearance", label: "外观", icon: "Brush" },
  { id: "multiWindow", label: "多窗口", icon: "Grid" },
  { id: "quickCommands", label: "快捷命令", icon: "Lightning" },
  { id: "ai", label: "AI 助手", icon: "Robot" },
  { id: "mcp", label: "MCP 支持", icon: "Connection" },
  { id: "transfer", label: "文件传输", icon: "Upload" },
  { id: "forward", label: "端口转发", icon: "Shuffle" },
  { id: "security", label: "安全", icon: "Lock" },
  { id: "audit", label: "操作审计", icon: "FileClock" },
  { id: "data", label: "数据管理", icon: "Files" },
] as const;

type CategoryId = (typeof categories)[number]["id"];

/** 分组与 ompDesktop 一致：组标题 + 32px 条目，条目视觉权重低于组标题。 */
const categoryGroups = [
  { title: "通用", ids: ["appearance", "multiWindow", "quickCommands"] },
  { title: "集成", ids: ["ai", "mcp", "transfer", "forward"] },
  { title: "安全与数据", ids: ["security", "audit", "data"] },
] as const;

const activeCategory = ref<CategoryId>("appearance");
const visited = reactive(new Set<CategoryId>());
visited.add(activeCategory.value);

function setActive(id: CategoryId): void {
  activeCategory.value = id;
  visited.add(id);
}

const activeLabel = computed(
  () => categories.find((category) => category.id === activeCategory.value)?.label ?? "设置",
);
</script>

<template>
  <div class="settings-overlay">
    <div class="settings-panel">
      <!-- 顶排：返回按钮 + 竖分隔线 + 页标题（ompDesktop settings-topbar 同款） -->
      <div class="settings-topbar" data-tauri-drag-region="deep">
        <MyButton variant="secondary" outline size="small" @click="emit('close')">
          <MyIcon name="ArrowLeft" :size="12" />
          返回
        </MyButton>
        <span class="topbar-title">设置</span>
      </div>

      <div class="settings-body">
        <!-- 左侧分组菜单：组标题 + 条目（自绘，选中态 accent-subtle） -->
        <nav class="settings-nav" aria-label="设置分类">
          <template v-for="group in categoryGroups" :key="group.title">
            <p class="settings-nav-group">{{ group.title }}</p>
            <button
              v-for="id in group.ids"
              :key="id"
              type="button"
              class="settings-nav-item"
              :class="{ active: id === activeCategory }"
              :data-section="id"
              :aria-current="id === activeCategory ? 'page' : undefined"
              @click="setActive(id)"
            >
              <MyIcon
                :name="categories.find((category) => category.id === id)?.icon ?? 'Setting'"
                class="settings-nav-icon"
                :size="15"
              />
              <span class="settings-nav-label">
                {{ categories.find((category) => category.id === id)?.label }}
              </span>
            </button>
          </template>
        </nav>

        <!-- 右侧内容卡：标题在卡片头，正文限宽居中 -->
        <div class="settings-content">
          <header class="settings-content-head">
            <h1 class="settings-content-title">{{ activeLabel }}</h1>
          </header>
          <div class="settings-content-body">
            <div v-show="activeCategory === 'appearance'" class="category-pane">
              <AppearanceSection v-if="visited.has('appearance')" />
            </div>
            <div v-show="activeCategory === 'ai'" class="category-pane">
              <AiSection v-if="visited.has('ai')" />
            </div>
            <div v-show="activeCategory === 'mcp'" class="category-pane">
              <McpSection v-if="visited.has('mcp')" :active="activeCategory === 'mcp'" />
            </div>
            <div v-show="activeCategory === 'multiWindow'" class="category-pane">
              <MultiWindowSection v-if="visited.has('multiWindow')" />
            </div>
            <div v-show="activeCategory === 'transfer'" class="category-pane">
              <TransferSection v-if="visited.has('transfer')" />
            </div>
            <div v-show="activeCategory === 'forward'" class="category-pane">
              <ForwardSection v-if="visited.has('forward')" />
            </div>
            <div v-show="activeCategory === 'security'" class="category-pane">
              <SecuritySection v-if="visited.has('security')" />
            </div>
            <div v-show="activeCategory === 'audit'" class="category-pane">
              <AuditSection v-if="visited.has('audit')" />
            </div>
            <div v-show="activeCategory === 'data'" class="category-pane">
              <DataSection
                v-if="visited.has('data')"
                :connection-count="connectionCount"
                @refresh="emit('refresh')"
              />
            </div>
            <div v-show="activeCategory === 'quickCommands'" class="category-pane">
              <QuickCommandsSection
                v-if="visited.has('quickCommands')"
                @open-manage="emit('open-quick-commands')"
              />
            </div>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.settings-overlay {
  position: fixed;
  inset: 0;
  /* 设置是整页而非浮层：不叠遮罩与模糊，壁纸从各层玻璃后直接透出。 */
  z-index: 1000;
  animation: settings-fade-in var(--duration-normal) var(--ease-out-expo);
}

/* ompDesktop 透出档的玻璃基线：暗色 0.30、亮色 0.50，顶栏/导航/内容卡同档。
   只覆盖设置页，避免改变主页与终端区已校准的可读性下限。 */
html[data-translucent="1"] .settings-overlay {
  --glass-tint: 0.16 0.012 var(--accent-hue);
  --glass-bg: oklch(var(--glass-tint) / calc(0.3 + 0.7 * var(--ui-solidity, 0)));
  --surface-translucent: oklch(var(--glass-tint) / calc(0.3 + 0.7 * var(--ui-solidity, 0)));
}

html[data-translucent="1"][data-theme="light"] .settings-overlay {
  --glass-tint: 0.985 0.012 var(--accent-hue);
  --glass-bg: oklch(var(--glass-tint) / calc(0.5 + 0.5 * var(--ui-solidity, 0)));
  --surface-translucent: oklch(var(--glass-tint) / calc(0.5 + 0.5 * var(--ui-solidity, 0)));
}

@keyframes settings-fade-in {
  from {
    opacity: 0;
  }
  to {
    opacity: 1;
  }
}

.settings-panel {
  position: absolute;
  inset: 0;
  /* 与 ompDesktop 的 .settings-page 同构：页面透明，表面由顶栏/导航/内容卡承担。 */
  overflow: hidden;
  display: flex;
  flex-direction: column;
  animation: settings-scale-in var(--duration-normal) var(--ease-out-expo);
}

@keyframes settings-scale-in {
  from {
    opacity: 0;
    transform: scale(0.98);
  }
  to {
    opacity: 1;
    transform: scale(1);
  }
}

/* 顶排高度与外壳顶栏一致（--chrome-top-height） */
.settings-topbar {
  flex-shrink: 0;
  display: flex;
  align-items: center;
  gap: 12px;
  min-height: var(--chrome-top-height);
  padding: 8px 16px;
  border-bottom: 1px solid var(--border-subtle);
  background: var(--glass-bg);
}

/* 标题左侧竖分隔线与返回按钮拉开层次（ompDesktop topbar-title 同款） */
.topbar-title {
  padding-left: 12px;
  border-left: 1px solid var(--border-base);
  font-size: var(--fs-md);
  font-weight: 600;
  color: var(--text-primary);
}

/* 主体：左分组菜单 + 右内容卡 */
.settings-body {
  flex: 1;
  min-height: 0;
  display: flex;
  overflow: hidden;
}

.settings-nav {
  flex-shrink: 0;
  width: 200px;
  overflow-y: auto;
  padding: 12px 8px;
  border-right: 1px solid var(--border-subtle);
  background: var(--glass-bg);
  display: flex;
  flex-direction: column;
  gap: 2px;
}

.settings-nav-group {
  margin: 8px 0 4px;
  padding: 0 12px;
  font-size: var(--fs-2xs);
  color: var(--text-secondary);
  user-select: none;
}

.settings-nav-item {
  display: flex;
  align-items: center;
  gap: 8px;
  width: 100%;
  height: 32px;
  padding: 0 12px;
  border: none;
  border-radius: var(--radius-md);
  background: transparent;
  color: var(--text-secondary);
  font-size: var(--fs-sm);
  font-family: inherit;
  text-align: left;
  cursor: pointer;
}

.settings-nav-item:hover {
  background: var(--accent-primary-muted);
  color: var(--accent-primary);
}

.settings-nav-item.active {
  background: var(--accent-subtle);
  color: var(--accent);
}

.settings-nav-item:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: 1px;
}

.settings-nav-icon {
  display: inline-flex;
  font-size: var(--fs-sm);
}

/* 内容卡：圆角玻璃卡 + 极淡描边 + 高光内阴影（ompDesktop 的
   .settings-content 三件套）。卡片内正文限宽 940px 居中，长行不至于拉满
   整个窗口宽度。 */
.settings-content {
  flex: 1;
  min-width: 0;
  min-height: 0;
  display: flex;
  flex-direction: column;
  margin: 12px;
  overflow: hidden;
  border: 1px solid var(--glass-border);
  border-radius: var(--radius-lg);
  background: var(--surface-translucent);
  box-shadow: var(--glass-highlight), var(--shadow-sm);
}

.settings-content-head {
  flex-shrink: 0;
  padding: 16px 20px;
  border-bottom: 1px solid var(--border-subtle);
  background: var(--glass-bg);
}

.settings-content-title {
  margin: 0;
  font-size: var(--fs-xl);
  font-weight: 700;
  color: var(--text-primary);
  letter-spacing: -0.02em;
}

.settings-content-body {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  padding: 16px 20px;
  width: 100%;
  max-width: 940px;
  margin: 0 auto;
}

.category-pane {
  min-height: 100%;
}

.settings-content-body :deep(.settings-block) {
  min-width: 0;
  margin-bottom: var(--space-6);
}

.settings-content-body :deep(.block-title) {
  overflow-wrap: anywhere;
}

.settings-content-body :deep(.block-hint),
.settings-content-body :deep(.field-hint) {
  overflow-wrap: anywhere;
}

/* 窄窗口：左菜单 + 右内容两栏会把内容压成一条缝，改为上下单栏（与
   ompDesktop 的 820px 断点一致）。 */
@media (max-width: 820px) {
  .settings-body {
    flex-direction: column;
  }

  .settings-nav {
    flex-direction: row;
    align-items: center;
    gap: 4px;
    width: auto;
    max-width: 100%;
    overflow-x: auto;
    overflow-y: hidden;
    padding: 8px;
    border-right: none;
    border-bottom: 1px solid var(--border-subtle);
    scrollbar-width: none;
  }

  .settings-nav::-webkit-scrollbar {
    display: none;
  }

  .settings-nav-group {
    flex-shrink: 0;
    margin: 0;
    padding: 0 8px;
    white-space: nowrap;
  }

  .settings-nav-item {
    flex-shrink: 0;
    width: auto;
    white-space: nowrap;
  }

  .settings-content {
    margin: 8px;
  }

  .settings-content-body {
    padding: 12px;
  }

  .settings-content-head {
    padding: 10px 12px;
  }

  .settings-content-body :deep(.field-row) {
    flex-direction: column;
    gap: 6px;
  }

  .settings-content-body :deep(.field-row > .field-label) {
    width: auto;
    padding-top: 0;
  }

  .settings-content-body :deep(.field-control) {
    width: 100%;
    min-width: 0;
  }

  .settings-content-body :deep(.slider-slot),
  .settings-content-body :deep(.select-narrow) {
    width: 100%;
    max-width: 100%;
  }

  .settings-content-body :deep(.grid-2) {
    grid-template-columns: minmax(0, 1fr);
  }

  .settings-content-body :deep(.form-grid) {
    grid-template-columns: minmax(0, 1fr);
  }

  .settings-content-body :deep(.ai-layout) {
    flex-direction: column;
    min-height: 0;
  }

  .settings-content-body :deep(.supplier-col) {
    width: 100%;
    padding-right: 0;
    padding-bottom: 8px;
    border-right: none;
    border-bottom: 1px solid var(--border-subtle);
  }

  .settings-content-body :deep(.supplier-list) {
    max-height: 180px;
  }

  .settings-content-body :deep(.manual-add) {
    flex-wrap: wrap;
  }

  .settings-content-body :deep(.manual-field) {
    flex-basis: 100%;
  }

  .settings-content-body :deep(.manual-add-btn) {
    margin-bottom: 0;
  }

  .settings-content-body :deep(.msg-box) {
    margin-left: 0;
  }
}

@media (max-width: 520px) {
  .settings-nav-group {
    display: none;
  }

  .settings-nav {
    gap: 2px;
  }

  .settings-nav-item {
    gap: 6px;
    height: var(--control-height-sm);
    padding: 0 8px;
  }

  .settings-content {
    margin: 4px;
  }

  .settings-content-body {
    padding: 10px;
  }

  .settings-content-body :deep(.block-head) {
    align-items: flex-start;
    flex-wrap: wrap;
  }
}

</style>
