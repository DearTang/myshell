<!-- MCP 支持 — AI 工具集成（旧 mcp 分区）：服务开关 / 附件目录 / 命令确认规则 / 工具配置。
     active 属性语义沿用旧版：每次切到本类目都重新拉取工具/目录/规则（规则编辑器
     拆分为 CommandRulesEditor，自行响应 active）。 -->
<script setup lang="ts">
import { computed, onMounted, ref, watch } from "vue";
import { open } from "@tauri-apps/plugin-dialog";
import { MyButton, MyIcon, MyToggle, toast } from "myui";
import {
  getAppVersion,
  mcpDetectTools,
  mcpWriteConfig,
  mcpRemoveConfig,
  getAttachmentDir,
  setAttachmentDir,
  showInFolder,
  type AiToolInfo,
} from "@/api";
import CommandRulesEditor from "./CommandRulesEditor.vue";
import { persistUi, ui } from "@/store/ui";

defineOptions({ name: "McpSection" });

const props = defineProps<{ active: boolean }>();

// ── MCP 服务状态 ──
const mcpEnabled = ref(false);
const mcpTools = ref<AiToolInfo[]>([]);
const mcpConfiguring = ref(false);
// ── 附件目录（截图自动保存的位置）──
const attachmentDir = ref<string | null>(null);
const attachmentDirPicking = ref(false);
const attachmentDirAcknowledged = ref(false);

// ── 运行时版本对照：GUI 自身版本 vs 本次运行连上来的 MCP 服务版本 ──
// 两者必须来自同一构建：GUI 侧 exec 协议随版本变化，旧 MCP 会把已跑完的
// 命令判成超时并锁住连接（实测 2.26.0 MCP + 2.26.1 GUI）。
const guiVersion = ref("");
const mcpVersions = computed(() => ui.mcpClientVersions);
const versionsMismatch = computed(
  () => !!guiVersion.value && mcpVersions.value.some((v) => v !== guiVersion.value),
);

function loadAll(): void {
  // 检测已安装的工具
  mcpDetectTools()
    .then((tools) => {
      mcpTools.value = tools;
      // 任一工具已配置则开关反映之
      mcpEnabled.value = tools.some((t) => t.configured);
    })
    .catch(() => {});
  // 读取附件目录
  getAttachmentDir()
    .then((dir) => {
      attachmentDir.value = dir;
    })
    .catch(() => {});
  // 读取"用户已知晓附件目录提示"旗标
  try {
    const ack = localStorage.getItem("myshell-attachment-dir-acknowledged");
    if (ack === "1") attachmentDirAcknowledged.value = true;
  } catch {
    /* best-effort */
  }
}

onMounted(() => {
  loadAll();
  void getAppVersion()
    .then((v) => {
      guiVersion.value = v;
    })
    .catch(() => {});
});

watch(
  () => props.active,
  (active) => {
    if (active) loadAll();
  },
);

/** 通过系统目录选择器选目录并持久化。 */
async function pickAttachmentDir(): Promise<void> {
  attachmentDirPicking.value = true;
  try {
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected === "string") {
      const canonical = await setAttachmentDir(selected);
      attachmentDir.value = canonical;
      try {
        localStorage.setItem("myshell-attachment-dir-acknowledged", "1");
      } catch {
        /* best-effort */
      }
      attachmentDirAcknowledged.value = true;
    }
  } catch (e) {
    console.error("pickAttachmentDir failed:", e);
  } finally {
    attachmentDirPicking.value = false;
  }
}

async function onMcpEnabledChange(next: string | number | boolean): Promise<void> {
  mcpEnabled.value = Boolean(next);
  if (!mcpEnabled.value) {
    // 禁用：移除所有工具的配置
    const tools = await mcpDetectTools();
    for (const t of tools) {
      if (t.configured) {
        await mcpRemoveConfig(t.id).catch(() => {});
      }
    }
    mcpTools.value = await mcpDetectTools();
    toast("已禁用 MCP 支持", { type: "success", duration: 4000 });
  } else {
    toast("已启用 MCP 支持，请配置下方密码", { type: "success", duration: 4000 });
  }
}

// ── AI 工具配置 ──
async function configureAll(): Promise<void> {
  mcpConfiguring.value = true;
  try {
    const tools = await mcpDetectTools();
    let configured = 0;
    let skipped = 0;
    for (const tool of tools) {
      if (!tool.installed) continue;
      if (tool.configured) {
        skipped++;
        continue;
      }
      const written = await mcpWriteConfig(tool.id);
      if (written) configured++;
    }
    mcpTools.value = await mcpDetectTools();
    toast(`配置完成：新增 ${configured} 个，跳过 ${skipped} 个已配置`, { type: "success", duration: 4000 });
  } catch (e) {
    toast(`配置失败: ${e}`, { type: "error", duration: 4000 });
  } finally {
    mcpConfiguring.value = false;
  }
}

async function configureTool(tool: AiToolInfo): Promise<void> {
  try {
    const written = await mcpWriteConfig(tool.id);
    mcpTools.value = await mcpDetectTools();
    toast(written ? `已为 ${tool.name} 配置 MCP` : "已存在，跳过", { type: "success", duration: 4000 });
  } catch (e) {
    toast(`配置失败: ${e}`, { type: "error", duration: 4000 });
  }
}

async function removeToolConfig(tool: AiToolInfo): Promise<void> {
  try {
    await mcpRemoveConfig(tool.id);
    mcpTools.value = await mcpDetectTools();
    toast(`已从 ${tool.name} 移除 MCP 配置`, { type: "success", duration: 4000 });
  } catch (e) {
    toast(`移除失败: ${e}`, { type: "error", duration: 4000 });
  }
}

/** MCP 调用记录栏的自动展开开关（关闭栏在记录栏头部的 ×）。 */
function onShowMcpActivityChange(next: string | number | boolean): void {
  ui.showMcpActivity = Boolean(next);
  persistUi();
}

/** 工具图标 → myui 图标注册表名（MyIcon 的 name 入参接受注册表名）。 */
function toolIcon(id: string): string {
  return id === "claude" ? "ChatDotRound" : id === "opencode" ? "Lightning" : "Tools";
}
</script>

<template>
  <section class="settings-block">
    <h2 class="block-title">MCP 服务</h2>
    <div class="field-row">
      <span class="field-label">启用 MCP 支持</span>
      <div class="field-control">
        <MyToggle :model-value="mcpEnabled" bare label="启用 MCP 支持" aria-label="启用 MCP 支持" @update:model-value="onMcpEnabledChange" />
        <span class="field-hint">允许 AI 工具（Claude / Opencode / Zcode）通过 MyShell 操作远程服务器</span>
      </div>
    </div>
  </section>

  <section class="settings-block">
    <h2 class="block-title">界面</h2>
    <div class="field-row">
      <span class="field-label">调用时展开记录栏</span>
      <div class="field-control">
        <MyToggle
          :model-value="ui.showMcpActivity"
          bare
          label="调用时展开记录栏"
          aria-label="调用时展开记录栏"
          @update:model-value="onShowMcpActivityChange"
        />
        <span class="field-hint">MCP 调用发生时自动展开该 MCP 会话自己的右侧「MCP 调用记录」栏，不打扰其他会话；手动关闭该会话记录栏后不再自动弹出</span>
      </div>
    </div>
  </section>

  <section class="settings-block">
    <h2 class="block-title">运行时版本</h2>
    <div class="field-row">
      <span class="field-label">MyShell</span>
      <div class="field-control">
        <span class="field-hint">{{ guiVersion || "读取中…" }}</span>
      </div>
    </div>
    <div class="field-row">
      <span class="field-label">MCP 服务</span>
      <div class="field-control">
        <span v-if="mcpVersions.length === 0" class="field-hint">
          本次运行尚未检测到 MCP 服务进程（AI 工具调用后这里会显示版本）
        </span>
        <span v-else class="field-hint">
          {{ mcpVersions.join(" / ") }}
          <span v-if="versionsMismatch" class="version-warn">
            版本不匹配：请重装到同一版本（GUI 与 myshell-mcp.exe 一起更新）后重启 AI 客户端
          </span>
          <span v-else class="version-ok">已匹配</span>
        </span>
      </div>
    </div>
  </section>

  <!-- v-show 保持挂载：开关来回切换不丢编辑态（与旧版根组件状态一致） -->
  <div v-show="mcpEnabled">
    <!-- 附件目录 — 截图自动保存的位置。首次打开 MCP 设置且未配置时，
         显示警告横幅指向选择器。一旦知晓，之后即使取消设置也不再打扰。 -->
    <section class="settings-block">
      <h2 class="block-title">附件目录</h2>
      <div v-if="!attachmentDir && !attachmentDirAcknowledged" class="warning-banner">
        尚未配置附件目录。终端截图功能（CommandBar 的
        <MyIcon class="inline-icon" :size="12" name="Camera" />
        按钮）会保存到这里，请先选择一个目录。
      </div>
      <div class="field-row">
        <span class="field-label">保存位置</span>
        <div class="field-control dir-control">
          <div v-if="attachmentDir" class="dir-path">{{ attachmentDir }}</div>
          <div v-else class="dir-missing">未配置 — 截图按钮点击后会提示先来此配置</div>
          <MyButton v-if="attachmentDir" variant="secondary" size="small" @click="showInFolder(attachmentDir)">
            打开目录
          </MyButton>
          <MyButton variant="primary" size="small" :loading="attachmentDirPicking" :disabled="attachmentDirPicking" @click="pickAttachmentDir">
            {{ attachmentDirPicking ? "选择中..." : attachmentDir ? "更改目录" : "选择目录" }}
          </MyButton>
        </div>
      </div>
      <p class="block-hint">
        终端截图文件名为「截图_&lt;连接名&gt;_&lt;时间戳&gt;.png」，自动保存到此目录。
      </p>
    </section>

    <!-- 命令确认规则 — 控制哪些 ssh_exec 命令跳过系统对话框的白名单/黑名单正则。 -->
    <CommandRulesEditor :active="active" />

    <!-- AI 工具配置 -->
    <section class="settings-block">
      <h2 class="block-title">已安装的 AI 工具</h2>
      <div class="field-row">
        <span class="field-label">工具</span>
        <div class="field-control tools-control">
          <div v-if="mcpTools.length === 0" class="tools-empty">暂无已安装的 AI 工具</div>
          <div v-else class="tools-list">
            <div v-for="tool in mcpTools" :key="tool.id" class="tool-row">
              <div class="tool-info">
                <span class="tool-icon">
                  <MyIcon :size="14" :icon="toolIcon(tool.id)" />
                </span>
                <div>
                  <div class="tool-name">{{ tool.name }}</div>
                  <div class="tool-status">
                    <template v-if="tool.installed">
                      <span v-if="tool.configured" class="ok">✓ 已配置 MCP</span>
                      <span v-else>已安装，未配置</span>
                    </template>
                    <span v-else>未检测到</span>
                  </div>
                </div>
              </div>
              <div class="tool-actions">
                <MyButton
                  v-if="tool.installed && !tool.configured"
                  variant="primary"
                  size="small"
                  @click="configureTool(tool)"
                >
                  配置
                </MyButton>
                <MyButton
                  v-if="tool.configured"
                  variant="danger"
                  size="small"
                  @click="removeToolConfig(tool)"
                >
                  移除
                </MyButton>
              </div>
            </div>
          </div>
          <MyButton variant="secondary" size="small" :disabled="mcpConfiguring" @click="configureAll">
            {{ mcpConfiguring ? "配置中…" : "一键配置全部" }}
          </MyButton>
        </div>
      </div>
      <p class="block-hint">
        <strong>其他 AI 工具？</strong>只需在 MCP 配置文件中添加如下 server：<br />
        <code>{{'{"command": "…/myshell-mcp.exe"}'}}</code><br />
        Claude Desktop → .claude/mcp.json | Cursor → .cursor/mcp.json | 其他工具可参考其 MCP 配置文档。
      </p>
    </section>
  </div>
</template>

<style scoped>
.warning-banner {
  margin-bottom: 8px;
  padding: 8px 10px;
  border: 1px solid var(--warning);
  border-radius: var(--radius-sm);
  background: var(--warning-muted);
  font-size: var(--fs-xs);
  color: var(--text-secondary);
}

.dir-control {
  gap: 8px;
}

.dir-path {
  flex: 1;
  min-width: 0;
  padding: 6px 10px;
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-sm);
  background: var(--bg-elevated);
  font-family: var(--font-mono);
  font-size: var(--fs-xs);
  color: var(--text-secondary);
  word-break: break-all;
}

.dir-missing {
  flex: 1;
  font-size: var(--fs-xs);
  color: var(--text-tertiary);
}

.tools-control {
  flex-direction: column;
  align-items: flex-start;
  gap: 8px;
}

.tools-empty {
  width: 100%;
  padding: 12px;
  border: 1px dashed var(--border-subtle);
  border-radius: var(--radius-md);
  font-size: var(--fs-xs);
  color: var(--text-tertiary);
  text-align: center;
}

.tools-list {
  display: flex;
  flex-direction: column;
  gap: 6px;
  width: 100%;
}

.tool-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  flex-wrap: wrap;
  gap: 12px;
  padding: 8px 12px;
  border: 1px solid var(--border-subtle);
  border-radius: var(--radius-md);
  background: var(--bg-elevated);
}

.tool-info {
  display: flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
  overflow-wrap: anywhere;
}

.tool-icon {
  display: inline-flex;
  align-items: center;
  font-size: var(--fs-md);
}

/* 正文内嵌的小图标（警告横幅里的截图按钮指代），随文字颜色走 currentColor。 */
.inline-icon {
  vertical-align: -2px;
}

.tool-name {
  font-size: var(--fs-sm);
  font-weight: 500;
  color: var(--text-primary);
}

.tool-status {
  font-size: var(--fs-xs);
  color: var(--text-tertiary);
}

.tool-status .ok {
  color: var(--success);
}

/* 运行时版本对照：不匹配是要用户动手修的状态，用危险色而不是提示色。 */
.version-warn {
  display: block;
  margin-top: 2px;
  color: var(--danger);
}

.version-ok {
  margin-left: 4px;
  color: var(--success);
}

.tool-actions {
  display: flex;
  flex-shrink: 0;
  gap: 6px;
}

.block-hint code {
  padding: 2px 4px;
  border-radius: 3px;
  background: var(--bg-elevated);
  font-family: var(--font-mono);
  font-size: var(--fs-xs);
}
</style>
