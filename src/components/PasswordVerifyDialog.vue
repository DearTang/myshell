<!-- 密码验证对话框 — 从 src-legacy/components/PasswordVerifyDialog.tsx 原样移植
     （文案逐字保留）。编辑连接时查看已存明文密码前的门禁，挂在 ConnectionDialog 内。
     成功后把输入的主密码回传给父组件（success 事件）；父组件负责原子揭示。
     旧版样式沿用：本地遮罩（点遮罩不关闭，与旧版一致），z-index 3000 压过编辑框。 -->
<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref } from "vue";
import type { ComponentPublicInstance } from "vue";
import { MyButton, MyIcon, MyInput } from "myui";
import { verifyPassword } from "@/api";
import { isFocusInOverlayDialog } from "@/utils/dialogLayers";

defineOptions({ name: "PasswordVerifyDialog" });

const emit = defineEmits<{
  /** 内联预检通过后回传明文主密码。
   *  后端在解密时会权威地再验一次（原子揭示）——本对话框的检查只是 UX
   *  （内联错误、防呆），不是安全边界。 */
  success: [masterPassword: string];
  close: [];
}>();

const MIN_LEN = 6;

const pass = ref("");
const busy = ref(false);
const err = ref<string | null>(null);
// MyInput 根节点（.my-field），内层原生 input 挂载后手动聚焦（对齐旧 useEffect）
const inputRef = ref<ComponentPublicInstance | null>(null);
const panelRef = ref<HTMLElement | null>(null);
const previousFocus = ref<HTMLElement | null>(null);
const subtitleId = "password-verify-subtitle";

function focusPassword(): void {
  const el = inputRef.value?.$el as HTMLElement | undefined;
  el?.querySelector("input")?.focus();
}
function onKey(e: KeyboardEvent): void {
  if (e.key === "Escape") {
    if (e.defaultPrevented || isFocusInOverlayDialog()) return;
    e.preventDefault();
    e.stopPropagation();
    emit("close");
    return;
  }
  if (e.key !== "Tab") return;
  const controls = Array.from(
    panelRef.value?.querySelectorAll<HTMLElement>('button:not(:disabled), input:not(:disabled), [tabindex]:not([tabindex="-1"])') ?? [],
  ).filter((el) => el.getClientRects().length > 0);
  const first = controls[0];
  const last = controls[controls.length - 1];
  if (!first) return;
  if (e.shiftKey && document.activeElement === first) {
    e.preventDefault();
    last.focus();
  } else if (!e.shiftKey && document.activeElement === last) {
    e.preventDefault();
    first.focus();
  }
}
function onFocusOut(e: FocusEvent): void {
  if (!e.relatedTarget || (!panelRef.value?.contains(e.relatedTarget as Node) && !isFocusInOverlayDialog(e.relatedTarget))) {
    void nextTick(focusPassword);
  }
}

onMounted(() => {
  previousFocus.value = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  document.addEventListener("keydown", onKey, true);
  focusPassword();
});
onUnmounted(() => {
  document.removeEventListener("keydown", onKey, true);
  previousFocus.value?.focus({ preventScroll: true });
});

const canSubmit = computed(() => pass.value.length >= MIN_LEN && !busy.value);

async function submit(): Promise<void> {
  if (!canSubmit.value) return;
  busy.value = true;
  err.value = null;
  try {
    const valid = await verifyPassword(pass.value);
    if (valid) {
      const typed = pass.value;
      pass.value = "";
      emit("success", typed);
    } else {
      err.value = "密码错误";
      pass.value = "";
    }
  } catch (e) {
    err.value = String(e);
    // Clear the master password on a wrong attempt too. `verify_password`
    // never returns Ok(false) — a wrong password arrives as an Err — so the
    // `else` branch above is dead code and the only clearing paths were the
    // success and dead ones. The plaintext master password was therefore left
    // in the ref (and in the mounted input) after every failure, ready to be
    // resubmitted with Enter.
    pass.value = "";
  } finally {
    busy.value = false;
    await nextTick(focusPassword);
  }
}
</script>

<template>
  <Teleport to="body">
  <div class="overlay">
      <div
        ref="panelRef"
        class="panel"
        role="alertdialog"
        aria-modal="true"
        aria-labelledby="password-verify-title"
        aria-describedby="password-verify-subtitle"
        @click.stop
        @focusout="onFocusOut"
      >
      <div class="title" id="password-verify-title">
        <MyIcon class="title-icon" :size="16" name="Lock" />
        验证密码
      </div>
      <div class="subtitle" :id="subtitleId">请输入登录密码以查看明文密码</div>

      <MyInput
        ref="inputRef"
        v-model="pass"
        label="登录密码"
        :clearable="false"
        type="password"
        autocomplete="current-password"
        placeholder="输入登录密码"
        aria-describedby="password-verify-subtitle"
        @keydown.enter="submit"
      />

      <div v-if="err" class="error-box" role="alert">{{ err }}</div>

      <div class="actions">
        <MyButton variant="secondary" size="small" @click="emit('close')">取消</MyButton>
        <MyButton variant="primary" size="small" :disabled="!canSubmit" @click="submit">
          {{ busy ? "验证中…" : "确认" }}
        </MyButton>
      </div>
    </div>
  </div>
  </Teleport>
</template>

<style scoped>
.overlay {
  position: fixed;
  inset: 0;
  background: var(--scrim);
  display: flex;
  align-items: center;
  justify-content: center;
  z-index: 3000;
}

.panel {
  background: var(--glass-bg-popup);
  border: 1px solid var(--glass-border);
  border-radius: var(--radius-lg);
  box-shadow: var(--glass-highlight), var(--shadow-lg);
  backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  -webkit-backdrop-filter: blur(var(--glass-blur)) saturate(var(--glass-saturation));
  animation: verify-panel-in var(--duration-normal) var(--ease-out-expo);
}

@keyframes verify-panel-in {
  from {
    opacity: 0;
    transform: translateY(8px);
  }
  to {
    opacity: 1;
    transform: translateY(0);
  }
}

.panel {
  padding: 24px;
  width: min(360px, calc(100vw - 32px));
}

.title {
  font-size: var(--fs-lg);
  font-weight: 600;
  margin-bottom: 4px;
  color: var(--text-primary);
  display: flex;
  align-items: center;
  gap: 8px;
}

.title-icon {
  color: var(--text-secondary);
}

.subtitle {
  font-size: var(--fs-sm);
  color: var(--text-secondary);
  line-height: 1.6;
  margin-bottom: 16px;
}

.error-box {
  margin-top: 12px;
  padding: 8px 10px;
  background: var(--error-muted);
  border: 1px solid var(--error);
  border-radius: var(--radius-sm);
  font-size: var(--fs-xs);
  color: var(--error);
}

.actions {
  display: flex;
  gap: 8px;
  margin-top: 16px;
  justify-content: flex-end;
}
</style>
