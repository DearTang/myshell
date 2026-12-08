// markdown-it 按需加载单例：AI 面板与更新日志共用同一个动态 chunk。
// 首屏不为 ~100 KB 的解析器付出下载 / 解析成本；两个消费方都在打开时才需要它。
import { ref } from "vue";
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

// 渲染实例 + 就绪标志提到模块级：AI 面板的每条消息各有一个
// `AiMarkdown` 子组件，如果实例留在父组件里，token 流式更新会让父组件
// 对所有历史消息重跑 markdown-it。共享实例后，子组件的 computed 只在
// 自己的 content / canPaste 变化时才重算。
const markdownReady = ref(false);
let renderer: MarkdownIt | null = null;
let rendererPromise: Promise<MarkdownIt | null> | null = null;

/** 懒加载并配置唯一的 markdown-it 实例（幂等）。失败返回 null，调用方走纯文本。 */
export function loadMarkdownRenderer(): Promise<MarkdownIt | null> {
  if (rendererPromise) return rendererPromise;
  rendererPromise = loadMarkdownIt()
    .then((MarkdownItCtor) => {
      const inst = new MarkdownItCtor({
        html: false,
        linkify: true,
        breaks: false,
        typographer: false,
      });

      // 旧版 quirk（保留）：react-markdown 里只有带 language-xxx 的围栏代码块才走
      // "块级代码"分支；无语言标注的围栏/缩进代码块会退化为内联 code 样式。
      function renderInlineCode(content: string): string {
        return `<code class="ai-code-inline">${inst.utils.escapeHtml(content)}</code>`;
      }

      inst.renderer.rules.code_block = (tokens, idx) => renderInlineCode(tokens[idx].content);

      inst.renderer.rules.fence = (tokens, idx, _options, env) => {
        const token = tokens[idx];
        const info = token.info.trim();
        if (!info) return renderInlineCode(token.content);
        // 旧版仅给带语言标注的块渲染"插入终端 / 复制"操作按钮
        const pasteBtn = env.canPaste
          ? `<button type="button" class="ai-code-btn" data-action="paste" title="把命令插入当前终端（需自行按回车执行）">插入终端</button>`
          : "";
        return (
          `<div class="ai-code-block"><div class="ai-code-actions">${pasteBtn}` +
          `<button type="button" class="ai-code-btn" data-action="copy">复制</button></div>` +
          `<pre class="ai-code-pre"><code>${inst.utils.escapeHtml(token.content)}</code></pre></div>`
        );
      };

      renderer = inst;
      markdownReady.value = true;
      return inst;
    })
    .catch((e) => {
      console.error("[markdown] markdown-it load failed:", e);
      return null;
    });
  return rendererPromise;
}

/** 渲染一条消息。读取 `markdownReady` 让调用方的 computed 在 chunk 到位后重算。 */
export function renderMarkdown(content: string, canPaste: boolean): string {
  void markdownReady.value;
  if (!renderer) return `<p>${escapeHtmlText(content)}</p>`;
  return renderer.render(content, { canPaste });
}
