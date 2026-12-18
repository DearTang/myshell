<!-- 密码验证对话框 — 编辑连接时查看已存明文密码前的门禁，挂在 ConnectionDialog 内。
     成功后把输入的主密码回传给父组件（success 事件）；父组件负责原子揭示。
     必须走 myui 的 MyDialog（reka 模态）：编辑框本身也是模态，会写
     body{pointer-events:none} 并锁焦点，自绘 overlay 会被一起冻住（点不到、关不掉）。 -->
<script setup lang="ts">
import { computed, nextTick, onMounted, ref } from "vue";
import type { ComponentPublicInstance } from "vue";
import { MyDialog, MyInput } from "myui";
import { verifyPassword } from "@/api";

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
const err = ref("");
// MyInput 根节点（.my-field），内层原生 input 挂载后手动聚焦
const inputRef = ref<ComponentPublicInstance | null>(null);

function focusPassword(): void {
  const el = inputRef.value?.$el as HTMLElement | undefined;
  el?.querySelector("input")?.focus();
}

onMounted(async () => {
  // MyDialog 的 onOpenAutoFocus 会 preventDefault 并把焦点放到弹窗容器上，
  // 那一步在 nextTick 之后才跑，所以这里要等两拍再抢（与库内 confirmAutofocus 同法）。
  await nextTick();
  await nextTick();
  setTimeout(focusPassword, 0);
});

const canSubmit = computed(() => pass.value.length >= MIN_LEN && !busy.value);

async function submit(): Promise<void> {
  if (!canSubmit.value) return;
  busy.value = true;
  err.value = "";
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
    // `verify_password` 从不返回 Ok(false)——口令错误是 Err——所以上面 else 是死分支，
    // 失败只走这里。不清空则明文主密码留在 ref 与输入框里，回车即可重提。
    pass.value = "";
  } finally {
    busy.value = false;
    await nextTick();
    focusPassword();
  }
}
</script>

<template>
  <MyDialog
    :model-value="true"
    title="验证密码"
    :width="380"
    :error="err"
    manual-close
    :show-close="false"
    :close-on-click-modal="false"
    :close-on-press-escape="true"
    :confirm-disabled="!canSubmit"
    :confirm-loading="busy"
    :confirm-text="busy ? '验证中…' : '确认'"
    class="password-verify-dialog"
    @confirm="submit"
    @cancel="emit('close')"
  >
    <div class="subtitle">请输入登录密码以查看明文密码</div>
    <MyInput
      ref="inputRef"
      v-model="pass"
      label="登录密码"
      :clearable="false"
      type="password"
      autocomplete="current-password"
      placeholder="输入登录密码"
      @keydown.enter="submit"
    />
  </MyDialog>
</template>

<style scoped>
.subtitle {
  font-size: var(--fs-sm);
  color: var(--text-secondary);
  line-height: 1.6;
  margin-bottom: 16px;
}
</style>
