<!-- 保险库门禁：setup 首次设置主密码 / unlock 解锁。
     从 src-legacy/components/MasterPasswordGate.tsx 原样移植（内联样式改 scoped CSS + 令牌，文案逐字保留）。
     成功后 emit("success")，由壳层 refreshVaultStatus() 推进 vault 状态。
     防误关：全屏门禁无任何关闭路径。密码输入用 MyInput + 原生 type 透传
     （MyInput 把 attrs 合并到内层 input，type/autocomplete 直接生效），
     明文切换由后缀按钮承担；回车提交语义与旧版一致（unlock 主框回车可提交，
     setup 仅在"再次输入"框回车提交）。 -->
<script setup lang="ts">
import { computed, onMounted, ref, watch } from "vue";
import { MyButton, MyIcon, MyInput } from "myui";
import { setupVault, unlockVault, getLockoutInfo } from "@/api";
import type { LockoutInfo } from "@/api";
import { BROWSER_PREVIEW_NOTICE, isTauri } from "@/utils/environment";
import WindowControls from "./WindowControls.vue";

defineOptions({ name: "MasterPasswordGate" });

const props = defineProps<{ mode: "setup" | "unlock" }>();
const emit = defineEmits<{ success: [] }>();

const MIN_LEN = 6;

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

const pass = ref("");
const confirm = ref("");
const busy = ref(false);
const err = ref<string | null>(null);
const lockoutInfo = ref<LockoutInfo | null>(null);
const passInput = ref<{ focus: () => void } | null>(null);
const showPass = ref(false);
const showConfirm = ref(false);

const isSetup = computed(() => props.mode === "setup");
const hint = computed(() => strengthHint(pass.value));
const tooShort = computed(() => pass.value.length > 0 && pass.value.length < MIN_LEN);
const mismatch = computed(() => isSetup.value && confirm.value.length > 0 && confirm.value !== pass.value);
const canSubmit = computed(
  () => pass.value.length >= MIN_LEN && (!isSetup.value || confirm.value === pass.value) && !busy.value,
);

onMounted(() => {
  passInput.value?.focus();
});

watch(
  () => props.mode,
  (mode) => {
    if (mode === "unlock") {
      getLockoutInfo()
        .then((info) => (lockoutInfo.value = info))
        .catch(() => {});
    }
  },
  { immediate: true },
);

async function submit(): Promise<void> {
  if (!canSubmit.value) return;
  // 浏览器直开时没有 Tauri IPC 桥，给出可读提示而不是原始 TypeError
  if (!isTauri()) {
    err.value = BROWSER_PREVIEW_NOTICE;
    return;
  }
  busy.value = true;
  err.value = null;
  try {
    if (isSetup.value) {
      await setupVault(pass.value);
    } else {
      await unlockVault(pass.value);
    }
    pass.value = "";
    confirm.value = "";
    emit("success");
  } catch (e) {
    err.value = String(e);
    busy.value = false;
    pass.value = "";
    if (isSetup.value) confirm.value = "";
    if (!isSetup.value) {
      getLockoutInfo()
        .then((info) => (lockoutInfo.value = info))
        .catch(() => {});
    }
    requestAnimationFrame(() => passInput.value?.focus());
  }
}

/** 旧版语义：主密码框仅在 unlock 模式回车提交；setup 模式回车留给"再次输入"框。 */
function onPassEnter(): void {
  if (!isSetup.value) void submit();
}

function formatTime(timestamp: number | null): string {
  if (!timestamp) return "";
  const date = new Date(timestamp * 1000);
  return date.toLocaleString("zh-CN", {
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}
</script>

<template>
  <div class="gate" data-tauri-drag-region>
    <!-- 窗口控制：门禁页是全屏覆盖层，顶栏此时尚未渲染，没有这组按钮
         （无边框窗口下）用户既不能最小化也不能关闭窗口。 -->
    <WindowControls tone="overlay" />

    <main class="card animate-scale-in" aria-labelledby="gate-title">
      <header class="header">
        <div class="brand-tile" aria-hidden="true">
          <svg width="30" height="30" viewBox="0 0 64 64" fill="none" focusable="false">
            <path
              d="M35 19 L16 32 L35 45"
              stroke="currentColor"
              stroke-width="6.5"
              stroke-linecap="round"
              stroke-linejoin="round"
            />
            <rect x="37" y="42" width="13" height="5" rx="2.5" fill="currentColor" />
          </svg>
        </div>
        <h1 id="gate-title" class="title">{{ isSetup ? "设置登录密码" : "解锁 MyShell" }}</h1>
        <p class="subtitle">
          <template v-if="isSetup"> 设置登录密码用于保护您的连接数据 </template>
          <template v-else> 输入登录密码解锁应用 </template>
        </p>
        <p v-if="isSetup" class="setup-warning">遗忘后将无法找回，所有数据彻底丢失</p>
        <p
          v-else-if="lockoutInfo && lockoutInfo.dailyFailures > 0"
          class="lockout-hint"
          role="status"
          aria-live="polite"
        >
          今日已错 {{ lockoutInfo.dailyFailures }} 次<span
            v-if="lockoutInfo.lastFailureTime"
            class="lockout-time"
          >
            · 上次错误：{{ formatTime(lockoutInfo.lastFailureTime) }}</span
          >
        </p>
      </header>

      <div class="field">
        <label id="gate-password-label" class="field-label">登录密码</label>
        <MyInput
          ref="passInput"
          v-model="pass"
          bare
          :class="['pass-input', { 'is-invalid': tooShort }]"
          :type="showPass ? 'text' : 'password'"
          :autocomplete="isSetup ? 'new-password' : 'current-password'"
          placeholder="至少 6 个字符"
          aria-labelledby="gate-password-label"
          :aria-describedby="
            isSetup && pass.length > 0
              ? err
                ? 'gate-password-help gate-strength gate-error'
                : 'gate-password-help gate-strength'
              : err
                ? 'gate-password-help gate-error'
                : 'gate-password-help'
          "
          :aria-invalid="tooShort || mismatch || err ? 'true' : 'false'"
          @keydown.enter="onPassEnter"
        >
          <template #prefix>
            <MyIcon :size="14" name="Lock" />
          </template>
          <template #suffix>
            <button
              type="button"
              class="pw-toggle"
              :aria-label="showPass ? '隐藏密码' : '显示密码'"
              :aria-pressed="showPass"
              @click="showPass = !showPass"
            >
              <MyIcon :size="14" :name="showPass ? 'Hide' : 'View'" />
            </button>
          </template>
        </MyInput>
        <p id="gate-password-help" class="input-help">
          {{ isSetup ? "请设置至少 6 个字符的登录密码" : "输入您的登录密码" }}
        </p>
        <div
          v-if="isSetup && pass.length > 0"
          id="gate-strength"
          class="strength"
          role="progressbar"
          aria-label="密码强度"
          aria-valuemin="0"
          aria-valuemax="100"
          :aria-valuenow="Number.parseInt(hint.width)"
          :aria-valuetext="hint.label"
        >
          <div class="strength-track" aria-hidden="true">
            <div class="strength-fill" :style="{ width: hint.width, background: hint.color }"></div>
          </div>
          <div class="strength-meta" :style="{ color: hint.color }" aria-hidden="true">
            <span>强度：{{ hint.label }}</span>
            <span class="char-count">{{ pass.length }} 字符</span>
          </div>
        </div>
      </div>

      <div v-if="isSetup" class="field">
        <label id="gate-confirm-label" class="field-label">再次输入</label>
        <MyInput
          v-model="confirm"
          bare
          :class="['pass-input', { 'is-invalid': mismatch }]"
          :type="showConfirm ? 'text' : 'password'"
          autocomplete="new-password"
          placeholder="确认登录密码"
          aria-labelledby="gate-confirm-label"
          :aria-describedby="
            err
              ? mismatch
                ? 'gate-password-mismatch gate-error'
                : 'gate-error'
              : mismatch
                ? 'gate-password-mismatch'
                : undefined
          "
          :aria-invalid="mismatch || err ? 'true' : 'false'"
          @keydown.enter="submit()"
        >
          <template #prefix>
            <MyIcon :size="14" name="Lock" />
          </template>
          <template #suffix>
            <button
              type="button"
              class="pw-toggle"
              :aria-label="showConfirm ? '隐藏密码' : '显示密码'"
              :aria-pressed="showConfirm"
              @click="showConfirm = !showConfirm"
            >
              <MyIcon :size="14" :name="showConfirm ? 'Hide' : 'View'" />
            </button>
          </template>
        </MyInput>
        <p v-if="mismatch" id="gate-password-mismatch" class="mismatch">两次输入不一致</p>
      </div>

      <div v-if="err" id="gate-error" class="err-box animate-fade-up" role="alert">
        <span class="err-icon" aria-hidden="true">
          <MyIcon :size="14" name="Warning" />
        </span>
        {{ err }}
      </div>

      <MyButton
        class="submit-btn"
        variant="primary"
        :disabled="!canSubmit"
        :loading="busy"
        :aria-label="busy ? '处理中' : isSetup ? '设置并加密所有数据' : '解锁 MyShell'"
        @click="submit()"
      >
        {{ busy ? "处理中..." : isSetup ? "设置并加密所有数据" : "解锁" }}
      </MyButton>

      <p class="footer-hint">密码错误锁定机制：3 次错误锁定 5 分钟，每日最多 30 次</p>
    </main>
  </div>
</template>

<style scoped>
/* 旧版 global.css 的 animate-scale-in / animate-fade-up 在新版基样式中不存在，本地补齐 */
@keyframes scale-in {
  from {
    opacity: 0;
    transform: scale(0.96);
  }
  to {
    opacity: 1;
    transform: scale(1);
  }
}

.animate-scale-in {
  animation: scale-in var(--duration-normal) var(--ease-out-back);
}

@keyframes fade-up {
  from {
    opacity: 0;
    transform: translateY(8px);
  }
  to {
    opacity: 1;
    transform: translateY(0);
  }
}

.animate-fade-up {
  animation: fade-up var(--duration-slow) var(--ease-out-expo);
}

.gate {
  position: fixed;
  inset: 0;
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 72px 24px 32px;
  overflow-y: auto;
  z-index: 5000;
  /* 壁纸由 body::before 连续绘制，门禁不再铺独立底色。 */
  background: transparent;
}

.card {
  position: relative;
  width: 420px;
  max-width: 100%;
  margin: auto 0;
  padding: 36px;
  background: var(--glass-bg-popup);
  background-image: linear-gradient(150deg, var(--accent-primary-muted), transparent 42%);
  border: 1px solid var(--glass-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-lg);
  backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  -webkit-backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
}

.header {
  text-align: center;
  margin-bottom: 28px;
}

.brand-tile {
  width: 56px;
  height: 56px;
  margin: 0 auto 20px;
  display: flex;
  align-items: center;
  justify-content: center;
  border: 1px solid var(--glass-border-strong);
  border-radius: var(--radius-lg);
  background: var(--accent-primary-muted);
  color: var(--accent-primary);
  box-shadow: var(--shadow-xs);
}

.title {
  margin: 0;
  font-size: var(--fs-2xl);
  line-height: 1.35;
  font-weight: 600;
  color: var(--text-primary);
  letter-spacing: -0.02em;
}

.subtitle {
  margin: 8px 0 0;
  font-size: var(--fs-sm);
  color: var(--text-secondary);
  line-height: 1.6;
}

.setup-warning {
  margin: 18px 0 0;
  padding: 10px 12px;
  background: var(--warning-muted);
  border: 1px solid var(--warning-muted);
  border-radius: var(--radius-md);
  color: var(--warning);
  font-size: var(--fs-xs);
  line-height: 1.6;
}

.lockout-hint {
  margin: 12px 0 0;
  padding: 9px 12px;
  background: var(--warning-muted);
  border: 1px solid var(--warning-muted);
  border-radius: var(--radius-md);
  font-size: var(--fs-xs);
  line-height: 1.6;
  color: var(--warning);
}

.lockout-time {
  color: var(--text-secondary);
}

.field {
  margin-bottom: 20px;
}

.field-label {
  display: block;
  font-size: var(--fs-xs);
  color: var(--text-secondary);
  margin-bottom: 8px;
  font-weight: 600;
  letter-spacing: 0.01em;
}

.input-help {
  margin: 7px 0 0;
  font-size: var(--fs-2xs);
  line-height: 1.5;
  color: var(--text-tertiary);
}

/* MyInput 样式覆盖：门禁页的输入框比常规控件更高（44px），
   底色走半透明面，聚焦/错误环与旧版一致。 */
.pass-input {
  width: 100%;
}

.pass-input :deep(.my-input__wrapper) {
  min-height: 44px;
  padding: 0 12px;
  background: var(--surface-translucent);
  border-radius: var(--radius-md);
  box-shadow: 0 0 0 1px var(--border-default) inset;
  transition:
    background-color var(--duration-fast) var(--ease-in-out),
    box-shadow var(--duration-fast) var(--ease-in-out);
}

.pass-input :deep(.my-input__wrapper:hover) {
  background: var(--surface-translucent-hover);
}

.pass-input :deep(.my-input__wrapper.is-focused) {
  box-shadow:
    0 0 0 1px var(--accent-primary) inset,
    0 0 0 3px var(--accent-primary-muted);
}

.pass-input.is-invalid :deep(.my-input__wrapper),
.pass-input.is-invalid :deep(.my-input__wrapper.is-focused) {
  box-shadow:
    0 0 0 1px var(--error) inset,
    0 0 0 3px var(--error-muted);
}

.pass-input :deep(.my-input__inner) {
  height: 44px;
  font-family: var(--font-mono);
  font-size: var(--fs-md);
  color: var(--text-primary);
}

.pass-input :deep(.my-input__prefix) {
  color: var(--text-tertiary);
}

.pass-input :deep(.my-input__suffix) {
  color: var(--text-tertiary);
}

.pw-toggle {
  display: inline-flex;
  align-items: center;
  padding: 0 2px;
  background: none;
  border: 0;
  color: var(--text-tertiary);
  cursor: pointer;
}

.pw-toggle:hover {
  color: var(--text-primary);
}

.strength {
  margin-top: 10px;
}

.strength-track {
  height: 4px;
  background: var(--bg-surface);
  border-radius: var(--radius-full);
  overflow: hidden;
}

.strength-fill {
  height: 100%;
  border-radius: var(--radius-full);
  transition: width var(--duration-normal) var(--ease-out-expo);
}

.strength-meta {
  display: flex;
  justify-content: space-between;
  align-items: center;
  margin-top: 6px;
  font-size: var(--fs-2xs);
}

.char-count {
  color: var(--text-tertiary);
}

.mismatch {
  margin: 7px 0 0;
  font-size: var(--fs-2xs);
  line-height: 1.5;
  color: var(--error);
}

.err-box {
  margin-bottom: 18px;
  padding: 11px 14px;
  background: var(--error-muted);
  border: 1px solid var(--error);
  border-radius: var(--radius-md);
  font-size: var(--fs-xs);
  line-height: 1.6;
  overflow-wrap: anywhere;
  color: var(--error);
  display: flex;
  align-items: flex-start;
  gap: 8px;
}

.err-icon {
  flex: 0 0 auto;
  margin-top: 2px;
  font-size: var(--fs-md);
}

/* 主按钮：宽度/高度与门禁卡对齐；禁用态必须是中性面 + 次级文字，
   否则强调色底 + 反色字看起来仍像可点。 */
.submit-btn {
  width: 100%;
  height: 44px;
  font-size: var(--fs-md);
  font-weight: 600;
}

.submit-btn:disabled,
.submit-btn.is-disabled {
  color: var(--text-secondary);
  background: var(--bg-surface);
  border-color: var(--border-default);
  box-shadow: none;
}

.submit-btn:focus-visible {
  outline: 2px solid var(--accent-primary);
  outline-offset: 3px;
}

.footer-hint {
  margin: 20px 0 0;
  padding-top: 16px;
  border-top: 1px solid var(--border-subtle);
  text-align: center;
  font-size: var(--fs-2xs);
  line-height: 1.6;
  color: var(--text-tertiary);
}

@media (max-width: 480px), (max-height: 620px) {
  .gate {
    align-items: flex-start;
    padding: 60px 16px 24px;
  }

  .card {
    padding: 28px 24px;
  }
}

@media (prefers-reduced-motion: reduce) {
  .card,
  .err-box,
  .strength-fill,
  .pass-input :deep(.my-input__wrapper) {
    animation: none;
    transition: none;
  }
}
</style>
