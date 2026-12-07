<!-- 安全 — 管理员权限 / 自动锁定 / 隐私 / 修改登录密码（旧 security 分区） -->
<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import KnownHostsSection from "./KnownHostsSection.vue";
import { MyButton, MyIcon, MyInput, MySelect, MyToggle, confirmDialog, type SelectOption } from "myui";
import {
  changeMasterPassword,
  getAppSettings,
  setAppSettings,
  isElevated,
  restartAsAdmin,
} from "@/api";

defineOptions({ name: "SecuritySection" });

const MIN_LEN = 6;

// ── 管理员权限 ──
// null = 尚未检测。驱动管理员状态徽标 + 重启按钮。
const elevated = ref<boolean | null>(null);
const restartBusy = ref(false);

onMounted(() => {
  isElevated()
    .then((v) => (elevated.value = v))
    .catch(() => (elevated.value = false));
  getAppSettings()
    .then((s) => {
      disableCommandHistory.value = s.disable_command_history;
      historySettingLoaded.value = true;
    })
    .catch((e) => {
      // Swallowing this left the toggle at its declared default of `false`,
      // which renders as "history IS being recorded" even when the backend
      // actually has it disabled — a misreport in a privacy control the user
      // relies on precisely when running commands with inline secrets.
      console.warn("[settings] 读取命令历史隐私设置失败:", e);
      historySettingError.value = String(e);
    });
});

async function handleRestartAdmin(): Promise<void> {
  const ok = await confirmDialog({
    message: "将以管理员身份重启 MyShell，当前所有终端会话将被关闭。是否继续？",
    title: "以管理员重启",
    type: "warning",
  });
  if (!ok) return;
  restartBusy.value = true;
  try {
    await restartAsAdmin();
    // 成功后本进程退出、提权实例接管 — 故意不复位 restartBusy
    // （这个 UI 即将消失）。
  } catch (e) {
    restartBusy.value = false;
    const msg = String(e);
    // UAC 取消时静默；其余一律上报。
    if (!msg.includes("取消")) alert(`以管理员重启失败: ${msg}`);
  }
}

// ── 自动锁定 ──
const autoLockMinutes = ref(localStorage.getItem("myshell-auto-lock-minutes") ?? "30");

const AUTO_LOCK_OPTIONS: SelectOption[] = [
  { label: "10 分钟", value: "10" },
  { label: "30 分钟（默认）", value: "30" },
  { label: "1 小时", value: "60" },
  { label: "不启用", value: "0" },
];

function onAutoLockChange(v: unknown): void {
  const value = String(v);
  autoLockMinutes.value = value;
  localStorage.setItem("myshell-auto-lock-minutes", value);
  window.dispatchEvent(new Event("myshell-auto-lock-changed"));
}

// ── 隐私：后端强制的命令历史开关（settings.json）──
// `null` = 尚未读到后端真实值。和 `false` 区分开，避免读取失败时把
// 「未知」渲染成「正在记录命令历史」这个相反的结论。
const disableCommandHistory = ref<boolean | null>(null);
const historySettingLoaded = ref(false);
const historySettingError = ref<string | null>(null);

async function onDisableHistoryChange(next: string | number | boolean): Promise<void> {
  const value = Boolean(next);
  disableCommandHistory.value = value;
  try {
    await setAppSettings({
      disable_command_history: value,
    });
  } catch {
    disableCommandHistory.value = !value;
  }
}

// ── 修改登录密码 ──
const oldPass = ref("");
const newPass = ref("");
const confirmPass = ref("");
const passwordBusy = ref(false);
const passwordErr = ref<string | null>(null);
const passwordSuccess = ref(false);

function strengthHint(p: string): { label: string; color: string; width: string } {
  let classes = 0;
  if (/[a-z]/.test(p)) classes++;
  if (/[A-Z]/.test(p)) classes++;
  if (/[0-9]/.test(p)) classes++;
  if (/[^A-Za-z0-9]/.test(p)) classes++;
  if (p.length < MIN_LEN) return { label: "至少 6 个字符", color: "var(--error)", width: "0%" };
  if (p.length < 8) return { label: "简单", color: "var(--warning)", width: "25%" };
  if (classes <= 2) return { label: "弱", color: "var(--error)", width: "50%" };
  if (classes === 3) return { label: "中等", color: "var(--warning)", width: "75%" };
  return { label: "强", color: "var(--success)", width: "100%" };
}

const hint = computed(() => strengthHint(newPass.value));
const mismatch = computed(() => confirmPass.value.length > 0 && confirmPass.value !== newPass.value);
const canChangePassword = computed(
  () =>
    oldPass.value.length >= MIN_LEN &&
    newPass.value.length >= MIN_LEN &&
    confirmPass.value === newPass.value &&
    !passwordBusy.value,
);

async function handleChangePassword(): Promise<void> {
  if (!canChangePassword.value) return;
  passwordBusy.value = true;
  passwordErr.value = null;
  passwordSuccess.value = false;
  try {
    await changeMasterPassword(oldPass.value, newPass.value);
    passwordSuccess.value = true;
    oldPass.value = "";
    newPass.value = "";
    confirmPass.value = "";
  } catch (e) {
    passwordErr.value = String(e);
  } finally {
    passwordBusy.value = false;
  }
}
</script>

<template>
  <!-- 管理员权限 -->
  <section class="settings-block">
    <h2 class="block-title">管理员权限</h2>
    <div class="field-row">
      <span class="field-label">当前权限</span>
      <div class="field-control">
        <span class="elevated-chip" :class="{ yes: elevated }">
          {{ elevated === null ? "检测中…" : elevated ? "✓ 已是管理员" : "当前：普通用户" }}
        </span>
        <MyButton
          v-if="elevated === false"
          variant="primary"
          size="small"
          :disabled="restartBusy"
          @click="handleRestartAdmin"
        >
          {{ restartBusy ? "启动中…" : "以管理员重启" }}
        </MyButton>
      </div>
    </div>
    <p class="block-hint">
      本地终端以 MyShell 自身的权限运行 shell。需要管理员权限执行命令（如安装软件、修改系统配置）时，以管理员身份重启
      MyShell，之后所有本地连接即获得管理员权限。
    </p>
    <p v-if="elevated === false" class="block-hint">
      重启将关闭当前所有终端会话；Windows 会弹出 UAC 确认，点击「是」后以管理员启动新实例。
    </p>
  </section>

  <!-- OpenSSH 主机密钥互通 -->
  <KnownHostsSection />

  <!-- 自动锁定 -->
  <section class="settings-block">
    <h2 class="block-title">自动锁定</h2>
    <div class="field-row">
      <span class="field-label">空闲锁定时长</span>
      <div class="field-control">
        <MySelect
          :model-value="autoLockMinutes"
          :options="AUTO_LOCK_OPTIONS"
          class="select-narrow"
          @update:model-value="onAutoLockChange"
        />
      </div>
    </div>
    <p class="block-hint">
      无操作超过指定时间后自动锁定应用，需重新输入密码解锁。「不启用」则首次解锁后不再自动锁定（重启后恢复）。
    </p>
  </section>

  <!-- 隐私 — 后端强制的命令历史开关 -->
  <section class="settings-block">
    <h2 class="block-title">隐私</h2>
    <div class="field-row">
      <span class="field-label">不记录命令历史</span>
      <div class="field-control privacy-control">
        <MyToggle
          :model-value="disableCommandHistory ?? false"
          bare
          label="不记录命令历史"
          aria-label="不记录命令历史"
          :disabled="!historySettingLoaded"
          @update:model-value="onDisableHistoryChange"
        />
        <span class="field-hint">适合执行含临时令牌、内联密码等敏感命令的场景。立即生效。</span>
      </div>
    </div>
    <p v-if="historySettingError" class="block-hint error-hint" role="alert">
      ⚠ 无法读取后端设置（{{ historySettingError }}），开关状态未知，已暂时禁用以免误导。
    </p>
    <p class="block-hint">
      命令历史已始终加密存储（随保险库解锁）。开启开关后，后端将不再记录任何命令历史（已保存的历史保留，可按连接清空）。
    </p>
  </section>

  <!-- 修改登录密码 -->
  <section class="settings-block">
    <h2 class="block-title">修改登录密码</h2>
    <div class="field-row">
      <span class="field-label">原密码</span>
      <div class="field-control">
        <MyInput v-model="oldPass" type="password" placeholder="输入原密码" />
      </div>
    </div>
    <div class="field-row">
      <span class="field-label">新密码</span>
      <div class="field-control">
        <MyInput v-model="newPass" type="password" placeholder="至少 6 个字符" />
      </div>
    </div>
    <div v-if="newPass.length > 0" class="field-row">
      <span class="field-label" />
      <div class="field-control">
        <div class="strength">
          <div class="strength-track">
            <div class="strength-fill" :style="{ width: hint.width, background: hint.color }" />
          </div>
          <div class="strength-label" :style="{ color: hint.color }">强度：{{ hint.label }}</div>
        </div>
      </div>
    </div>
    <div class="field-row">
      <span class="field-label">确认新密码</span>
      <div class="field-control">
        <MyInput
          v-model="confirmPass"
          type="password"
          placeholder="再次输入新密码"
          :error="mismatch ? '两次输入不一致' : ''"
        />
      </div>
    </div>

    <div v-if="passwordErr" class="msg-box error" role="alert">
      <MyIcon :size="14" name="CircleClose" />
      {{ passwordErr }}
    </div>
    <div v-if="passwordSuccess" class="msg-box success" role="status">
      <MyIcon :size="14" name="CircleCheck" />
      密码修改成功
    </div>

    <div class="field-row">
      <span class="field-label" />
      <div class="field-control">
        <MyButton variant="primary" :loading="passwordBusy" :disabled="!canChangePassword" @click="handleChangePassword">
          {{ passwordBusy ? "处理中..." : "修改密码" }}
        </MyButton>
      </div>
    </div>
    <p class="block-hint">修改密码后需要使用新密码解锁应用。</p>
  </section>
</template>

<style scoped>
.elevated-chip {
  padding: 5px 12px;
  border: 1px solid var(--border-base);
  border-radius: var(--radius-full);
  background: var(--bg-elevated);
  font-size: var(--fs-xs);
  font-weight: 600;
  color: var(--text-tertiary);
}

.elevated-chip.yes {
  background: var(--bg-elevated);
  color: var(--success);
  border-color: var(--success);
}

.select-narrow {
  max-width: 240px;
}

.privacy-control {
  gap: 12px;
}

.error-hint {
  color: var(--error);
}

.strength {
  width: 260px;
  max-width: 100%;
}

.strength-track {
  height: 4px;
  overflow: hidden;
  border-radius: var(--radius-full);
  background: var(--bg-elevated);
}

.strength-fill {
  height: 100%;
  border-radius: var(--radius-full);
  transition: width var(--duration-normal) var(--ease-out-expo);
}

.strength-label {
  margin-top: 4px;
  font-size: var(--fs-xs);
}

.msg-box {
  display: flex;
  align-items: center;
  overflow-wrap: anywhere;
  gap: 8px;
  margin: 0 0 12px 136px;
  padding: 10px 14px;
  border-radius: var(--radius-md);
  font-size: var(--fs-xs);
}

.msg-box.error {
  background: var(--error-muted);
  border: 1px solid var(--error);
  color: var(--error);
}

.msg-box.success {
  background: var(--success-muted);
  border: 1px solid var(--success);
  color: var(--success);
}
</style>
