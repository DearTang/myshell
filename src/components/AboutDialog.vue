<!-- 关于 / 新版本说明 双面对话框。
     从 src-legacy/components/AboutDialog.tsx 原样移植（文案与行为语义零变化）：
     - whatsnew：升级后首次启动自动弹出（App 对比 myshell.knownVersion），标题 + 可滚动
     changelog + 单个"知道了"按钮；关闭即确认版本（壳层 closeAbout 负责）。
     - about：侧栏版本号入口打开，品牌标识 + 版本 + 检查更新 + 更新横幅（含应用内
     下载/安装流程，与 UpdateNotification 同构）+ changelog + 关闭按钮。
     markdown 由 react-markdown+remark-gfm 换为 markdown-it（html:false 保持防 XSS 语义，
     与 AiPanel.vue 同款配置）；changelog 为构建期内联的 CHANGELOG.md（离线安全）。
     BrandLogo 尚无 Vue 版，品牌 SVG 内联于此（渐变 id 固定，组件单实例安全）。
     壳：MyDialog（旧版点遮罩关闭 → dismissable；@cancel → emit('close')）。 -->
<script setup lang="ts">
import { computed, ref } from "vue";
import { escapeHtmlText, loadMarkdownIt } from "@/utils/markdown";
import { MyButton, MyDialog, MyIcon } from "myui";
import type { UpdateInfo } from "@/api";
// `?raw` bundles the file as a string at build time (see vite-env.d.ts).
// Offline-safe and pinned to the installed version — no network needed to
// show what changed. CHANGELOG.md lives at the repo root, two levels up
// from src/components/.
import changelog from "../../CHANGELOG.md?raw";

defineOptions({ name: "AboutDialog" });

const props = defineProps<{
  mode: "whatsnew" | "about";
  version: string;
  updateInfo: UpdateInfo | null;
  /** True while a forced check is in flight (disables the check button). */
  checking: boolean;
}>();

const emit = defineEmits<{
  close: [];
  /** Force a fresh update check (bypasses the 24h throttle). */
  "check-updates": [];
  /** Open a download/release URL in the default browser. */
  download: [url: string];
}>();

// CHANGELOG.md carries a top-of-file guidance HTML comment (plus keepachangelog
// notes) that must NOT appear in the in-app rendered view. Strip every
// `<!-- … -->` (multiline-safe) and collapse the resulting blank runs before
// handing the string to markdown-it.
const cleanChangelog = changelog
  .replace(/<!--[\s\S]*?-->/g, "")
  .replace(/\n{3,}/g, "\n\n")
  .trim();

// ── markdown 渲染（markdown-it，语义对齐旧版 react-markdown + remark-gfm） ──
// 安全语义（保留旧版）：html:false —— 原始 HTML 一律转义，不进入 DOM；
// markdown-it 内置 validateLink 亦会拦截 javascript:/vbscript: 等危险协议链接。
// 因此 v-html 是安全的。表格/删除线内置支持，linkify 对齐 GFM 自动链接。
// markdown-it 按需加载：动态 chunk 到达前显示纯文本，首屏不解析 ~100 KB 的库。
const renderedChangelog = ref("");
void loadMarkdownIt()
  .then((MarkdownItCtor) => {
    const md = new MarkdownItCtor({ html: false, linkify: true, breaks: false, typographer: false });

    // 旧版 a 组件渲染 target=_blank rel=noreferrer —— 用 renderer 规则复现。
    const prevLinkOpen =
      md.renderer.rules.link_open ??
      ((tokens, idx, options, _env, self) => self.renderToken(tokens, idx, options));
    md.renderer.rules.link_open = (tokens, idx, options, env, self) => {
      tokens[idx].attrSet("target", "_blank");
      tokens[idx].attrSet("rel", "noreferrer");
      return prevLinkOpen(tokens, idx, options, env, self);
    };

    renderedChangelog.value = md.render(cleanChangelog);
  })
  .catch((e) => {
    console.error("[AboutDialog] markdown-it load failed:", e);
    renderedChangelog.value = `<pre>${escapeHtmlText(cleanChangelog)}</pre>`;
  });

const isWhatsNew = computed(() => props.mode === "whatsnew");
const hasUpdate = computed(() => !!props.updateInfo?.has_update);

const latestDisplay = computed(() => {
  const latest = props.updateInfo?.latest_version ?? "";
  return latest.startsWith("v") ? latest : `v${latest}`;
});

function onDownloadClick(): void {
  const url = props.updateInfo?.release_url || props.updateInfo?.download_url;
  if (url) emit("download", url);
}
</script>

<template>
  <!-- Clicking the backdrop dismisses (matches the lightweight "what's new" /
       toast nature; the only editable state here is transient).
       MyDialog 壳：dismissable（遮罩 / Esc / 右上角 X）→ cancel → close。 -->
  <MyDialog
    :model-value="true"
    title="MyShell"
    :width="480"
    align-center
    dismissable
    class="about-dialog"
    body-class="about-dialog-body"
    footer-class="about-dialog-footer"
    @cancel="emit('close')"
  >
    <template #header>
      <!-- Header -->
      <div v-if="isWhatsNew" class="whatsnew-head">
        <span class="whatsnew-icon">
          <MyIcon :size="28" name="MagicStick" />
        </span>
        <div>
          <div class="whatsnew-title">MyShell 已更新到 v{{ version }}</div>
          <div class="whatsnew-sub">以下是本次更新内容</div>
        </div>
      </div>
      <div v-else class="about-head">
        <!-- BrandLogo 内联 SVG（品牌 ">_" 标志，accent 变量自适应明暗主题） -->
        <svg
          class="brand-logo"
          width="44"
          height="44"
          viewBox="0 0 64 64"
          fill="none"
          role="img"
          aria-label="MyShell"
        >
          <defs>
            <linearGradient id="aboutBrandGrad" x1="0" y1="0" x2="1" y2="1">
              <stop offset="0" style="stop-color: var(--accent-primary-hover)" />
              <stop offset="0.5" style="stop-color: var(--accent-primary)" />
              <stop offset="1" style="stop-color: var(--accent-secondary)" />
            </linearGradient>
          </defs>
          <!-- chevron `>` — vertex on the left, opens right -->
          <path
            d="M35 19 L16 32 L35 45"
            stroke="url(#aboutBrandGrad)"
            stroke-width="6.5"
            stroke-linecap="round"
            stroke-linejoin="round"
          />
          <!-- cursor `_` -->
          <rect x="37" y="42" width="13" height="5" rx="2.5" style="fill: var(--accent-secondary)" />
        </svg>
        <div class="about-info">
          <div class="about-title">MyShell</div>
          <div class="about-sub">版本 v{{ version }}</div>
        </div>
      </div>
    </template>

    <!-- Update banner (about mode only) -->
    <div v-if="!isWhatsNew" class="banner-wrap">
        <div v-if="hasUpdate" class="update-banner">
          <div class="banner-row">
            <span class="banner-icon">
              <MyIcon :size="16" name="Bell" />
            </span>
            <div class="banner-info">
              <div class="banner-title">发现新版本 {{ latestDisplay }}</div>
              <div class="banner-sub">
                为验证安装包签名，请前往官方发布页手动下载安装。
              </div>
            </div>
          </div>
          <!-- Action buttons -->
          <div class="banner-actions">
            <MyButton class="grow" variant="primary" @click="onDownloadClick">打开下载页</MyButton>
          </div>
        </div>
        <div v-else class="check-row">
          <MyButton variant="ghost" :disabled="checking" @click="emit('check-updates')">
            {{ checking ? "检查中…" : "检查更新" }}
          </MyButton>
          <span class="check-hint">
            {{
              updateInfo?.error
                ? "上次检查失败，可重试"
                : updateInfo && !hasUpdate
                  ? "当前已是最新版本"
                  : ""
            }}
          </span>
        </div>
      </div>

      <!-- Changelog (scrollable) -->
      <div class="changelog">
        <!-- markdown-it html:false：CHANGELOG 内的原始 HTML 一律转义，防 XSS（保留旧版安全语义） -->
        <!-- eslint-disable-next-line vue/no-v-html -->
        <div class="markdown-body" v-html="renderedChangelog"></div>
      </div>

      <!-- Footer -->
      <template #footer>
        <div class="dlg-footer">
          <MyButton variant="primary" @click="emit('close')">
            {{ isWhatsNew ? "知道了" : "关闭" }}
          </MyButton>
        </div>
      </template>
  </MyDialog>
</template>

<style scoped>
/* MyDialog 自绘壳：弹窗限高，body 为不滚动的 flex 列，changelog 自身滚动。 */
:global(html .about-dialog.my-dialog) {
  max-height: min(86dvh, 880px);
}

:global(html .about-dialog-body.my-dialog__body) {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

.whatsnew-head {
  display: flex;
  align-items: center;
  gap: 12px;
  padding-bottom: 12px;
  border-bottom: 1px solid var(--border-subtle);
}

.whatsnew-icon {
  width: 40px;
  height: 40px;
  flex-shrink: 0;
  border-radius: var(--radius-md);
  background: var(--accent-primary-muted);
  color: var(--accent-primary);
  display: inline-flex;
  align-items: center;
  justify-content: center;
}

.whatsnew-title {
  font-size: var(--fs-lg);
  font-weight: 600;
  color: var(--text-primary);
}

.whatsnew-sub {
  font-size: var(--fs-xs);
  color: var(--text-tertiary);
  margin-top: 2px;
}

.about-head {
  display: flex;
  align-items: center;
  gap: 12px;
  padding-bottom: 12px;
  border-bottom: 1px solid var(--border-subtle);
}

.brand-logo {
  display: block;
  filter: drop-shadow(0 0 10px var(--accent-primary-muted));
  flex-shrink: 0;
}

.about-info {
  flex: 1;
}

.about-title {
  font-size: var(--fs-lg);
  font-weight: 600;
  color: var(--text-primary);
}

.about-sub {
  font-size: var(--fs-xs);
  color: var(--text-tertiary);
  margin-top: 2px;
}

.banner-wrap {
  padding: 16px 0;
}

.update-banner {
  display: flex;
  flex-direction: column;
  gap: 12px;
  padding: 12px;
  background: var(--accent-primary-muted);
  border: 1px solid var(--border-accent);
  border-radius: var(--radius-md);
}

.banner-row {
  display: flex;
  align-items: center;
  gap: 12px;
}

.banner-icon {
  font-size: var(--fs-lg);
}

.banner-info {
  flex: 1;
  min-width: 0;
}

.banner-title {
  font-size: var(--fs-sm);
  font-weight: 600;
  color: var(--text-primary);
}

.banner-sub {
  font-size: var(--fs-xs);
  color: var(--text-secondary);
  margin-top: 2px;
}

.banner-progress {
  height: 3px;
  background: var(--bg-surface);
  border-radius: var(--radius-full);
  overflow: hidden;
}

.banner-progress-fill {
  height: 100%;
  background: var(--accent-primary);
  border-radius: var(--radius-full);
  transition: width var(--duration-normal) var(--ease-in-out);
}

.banner-actions {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
}

.banner-error {
  flex: 1 1 100%;
  color: var(--error);
  font-size: var(--fs-xs);
  overflow-wrap: anywhere;
}

.banner-actions .grow {
  flex: 1;
}

.banner-waiting {
  flex: 1;
  text-align: center;
  font-size: var(--fs-xs);
  color: var(--text-muted);
  padding: 6px 0;
}

.check-row {
  display: flex;
  align-items: center;
  gap: 8px;
}

.check-hint {
  font-size: var(--fs-2xs);
  color: var(--text-muted);
}

.changelog {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
  border-top: 1px solid var(--border-subtle);
  padding: 16px 0 0;
  font-size: var(--fs-sm);
  color: var(--text-secondary);
  line-height: 1.6;
}

/* 旧版 ReactMarkdown 内联组件映射 → 深度选择器复现同款观感 */
.markdown-body :deep(h1) {
  margin: 14px 0 8px;
  font-size: var(--fs-lg);
  color: var(--text-primary);
}

.markdown-body :deep(h2) {
  margin: 14px 0 8px;
  font-size: var(--fs-md);
  color: var(--text-primary);
}

.markdown-body :deep(h3) {
  margin: 10px 0 6px;
  font-size: var(--fs-sm);
  color: var(--text-primary);
}

.markdown-body :deep(h4),
.markdown-body :deep(h5),
.markdown-body :deep(h6) {
  margin: 10px 0 6px;
  font-size: var(--fs-sm);
  color: var(--text-primary);
}

.markdown-body :deep(p) {
  margin: 6px 0;
}

.markdown-body :deep(ul),
.markdown-body :deep(ol) {
  margin: 8px 0;
  padding-left: 20px;
}

.markdown-body :deep(li) {
  margin: 4px 0;
}

.markdown-body :deep(a) {
  color: var(--accent-primary);
  text-decoration: none;
}

.markdown-body :deep(a):focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: 2px;
  border-radius: var(--radius-sm);
}

.markdown-body :deep(hr) {
  border: none;
  border-top: 1px solid var(--border-subtle);
  margin: 14px 0;
}

.markdown-body :deep(code) {
  font-family: monospace;
  font-size: var(--fs-xs);
  background: var(--bg-surface);
  padding: 1px 5px;
  border-radius: 4px;
}

.markdown-body :deep(blockquote) {
  margin: 8px 0;
  padding: 8px 12px;
  border-left: 3px solid var(--border-emphasis);
  background: var(--bg-surface);
  border-radius: var(--radius-sm);
  color: var(--text-tertiary);
  font-size: var(--fs-xs);
}

.markdown-body :deep(table) {
  border-collapse: collapse;
  margin: 8px 0;
  font-size: var(--fs-xs);
}

.markdown-body :deep(th),
.markdown-body :deep(td) {
  border: 1px solid var(--border-default);
  padding: 4px 8px;
  text-align: left;
}

/* 让 #footer 分隔线紧贴 body 结束处（去掉 EP footer 自带的 padding-top） */
:global(.about-dialog-footer) {
  padding-top: 0;
}

.dlg-footer {
  border-top: 1px solid var(--border-subtle);
  padding: 12px 0 0;
  display: flex;
  justify-content: flex-end;
}
</style>
