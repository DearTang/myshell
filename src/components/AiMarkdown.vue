<!-- AI 消息的 markdown 渲染单元。抽成子组件是性能修复：父面板每个流式
     token 都会重渲染，如果把 v-html="mdHtml(...)" 留在父模板里，所有历史
     消息都会重跑 markdown-it；子组件的 computed 只在本条 content 变化时重算。
     渲染实例由 utils/markdown 的单例提供（html:false，保留防 XSS 语义）。 -->
<script setup lang="ts">
import { computed } from "vue";
import { loadMarkdownRenderer, renderMarkdown } from "@/utils/markdown";

const props = defineProps<{
  content: string;
  canPaste: boolean;
}>();

void loadMarkdownRenderer();

const html = computed(() => renderMarkdown(props.content, props.canPaste));
</script>

<template>
  <div class="ai-markdown" v-html="html" />
</template>
