<!-- 文件传输 — SFTP 下载并发（旧 transfer 分区）。
     并发数为 localStorage 读取的传输开始值；Rust 侧无论存什么都会钳到 1..=16。 -->
<script setup lang="ts">
import { ref } from "vue";
import { MyCheckbox, MySegmented } from "myui";
import {
  getSftpDownloadConcurrency,
  setSftpDownloadConcurrency,
  getSftpFollowCwd,
  setSftpFollowCwd,
  DEFAULT_SFTP_CONCURRENCY,
} from "@/utils/transfer-settings";

defineOptions({ name: "TransferSection" });

const CONCURRENCY_CHOICES = [1, 2, 3, 4, 6, 8, 12, 16];

/* 并发数是一组单选项，迁移前是 8 枚各自独立的裸 <button class="chip">，
   选中态靠自绘 .chip.active（淡强调底 + 强调色字）。这类"单选按钮组"
   在 myui 里正是 MySegmented 的场景——选中/未选、键盘方向键导航、
   radio 语义与无障碍全部由库承担，这里不再维护第二套选中态配色。 */
const CONCURRENCY_OPTIONS = CONCURRENCY_CHOICES.map((n) => ({
  label: n === DEFAULT_SFTP_CONCURRENCY ? `${n}（默认）` : String(n),
  value: n,
}));

const sftpConcurrency = ref(getSftpDownloadConcurrency());
const followCwd = ref(getSftpFollowCwd());
function onFollowCwdToggle(value: unknown): void {
  followCwd.value = Boolean(value);
  setSftpFollowCwd(followCwd.value);
}

function setConcurrency(v: string | number | boolean): void {
  const n = typeof v === "number" ? v : Number(v);
  if (!Number.isFinite(n) || !CONCURRENCY_CHOICES.includes(n)) return;
  sftpConcurrency.value = n;
  setSftpDownloadConcurrency(n);
}
</script>

<template>
  <section class="settings-block">
    <h2 class="block-title">SFTP 下载</h2>
    <div class="field-row">
      <span class="field-label">并发下载线程数</span>
      <div class="field-control">
        <MySegmented
          :model-value="sftpConcurrency"
          :options="CONCURRENCY_OPTIONS"
          size="small"
          @update:model-value="setConcurrency"
        />
      </div>
    </div>
    <p class="block-hint">
      勾选的文件夹会递归下载整个子树（含空目录）；多文件同时传输时以下发线程数并行拉取，对大量小文件提速明显。
      线程数决定同时下载的文件数（单一文件不受影响）。所有线程复用同一条 SSH 连接，过高线程数对高延迟链路收益有限、部分服务器可能限制并发句柄。修改对下一次下载立即生效。ZMODEM（终端
      rz/sz）为协议单流串行传输，不适用此设置；终端里用 `sz -r 目录` 可递归下载文件夹。
    </p>
    <div class="field-row">
      <span class="field-label">终端目录跟随</span>
      <div class="field-control">
        <MyCheckbox
          :model-value="followCwd"
          label="SFTP 自动跟随终端目录（OSC 7，默认关闭）"
          @update:model-value="onFollowCwdToggle"
        />
        <span class="field-hint">仅解析终端 shell 发出的 OSC 7 目录序列；不会向终端发送命令。关闭时可用工具栏的手动「跳转到终端当前目录」。</span>
      </div>
    </div>
  </section>
</template>

<style scoped>
.field-control :deep(.my-segmented) {
  max-width: 100%;
}
</style>
