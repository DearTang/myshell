// markdown-it 按需加载单例：AI 面板与更新日志共用同一个动态 chunk。
// 首屏不为 ~100 KB 的解析器付出下载 / 解析成本；两个消费方都在打开时才需要它。
import type MarkdownIt from "markdown-it";

type MarkdownItCtor = new (options?: {
  html?: boolean;
  linkify?: boolean;
  breaks?: boolean;
  typographer?: boolean;
}) => MarkdownIt;

let ctorPromise: Promise<MarkdownItCtor> | null = null;

export function loadMarkdownIt(): Promise<MarkdownItCtor> {
  if (!ctorPromise) ctorPromise = import("markdown-it").then((m) => m.default);
  return ctorPromise;
}

/** 纯文本降级用：markdown-it 未就绪或加载失败时不把原始 HTML 放进 DOM。 */
export function escapeHtmlText(s: string): string {
  return s
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}
