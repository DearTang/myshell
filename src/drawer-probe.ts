// 探针：挂载真实的 settings/SettingsDrawer，检查导航 / 内容卡 / 字段布局的
// 实际几何，供纯浏览器截图验收（配套 /drawer-probe.html，IPC 已 stub）。
// 与 main.ts 同款装配：myui 组件内部调 useI18n，缺 setup/install 会在 setup
// 阶段抛 "Need to install with `app.use` function"，整页白屏。
import "./styles/index";

import { createApp, defineComponent, h, nextTick, onMounted, ref } from "vue";
import { setupMyUII18n } from "myui";
import { i18n } from "./i18n";
import { applyTheme, ui } from "./store/ui";
import SettingsDrawer from "./components/SettingsDrawer.vue";

setupMyUII18n(i18n);
// ?theme=light：探针默认暗色，便于逐主题截图
if (new URLSearchParams(location.search).get("theme") === "light") {
  ui.themeChoice = "light";
}
applyTheme();

// TS 5.6 + lib ES2021：Promise.withResolvers 不在 lib 里，用 executor 形式。
async function sleep(ms: number): Promise<void> {
  await new Promise<void>((resolve) => {
    setTimeout(resolve, ms);
  });
}

const Probe = defineComponent({
  setup() {
    const rows = ref<string[]>([]);

    function log(s: string) {
      rows.value.push(s);
      const el = document.getElementById("out");
      if (el) el.textContent = rows.value.join("\n");
    }

    onMounted(async () => {
      await nextTick();
      await sleep(600);

      // ?section=<id>：切到指定类目，便于逐页截图
      const section = new URLSearchParams(location.search).get("section");
      if (section) {
        const navItem = document.querySelector<HTMLElement>(`.settings-nav-item[data-section="${section}"]`);
        navItem?.click();
        await nextTick();
        await sleep(300);
      }

      const topbar = document.querySelector<HTMLElement>(".settings-topbar");
      const nav = document.querySelector<HTMLElement>(".settings-nav");
      const content = document.querySelector<HTMLElement>(".settings-content");
      const title = document.querySelector<HTMLElement>(".settings-content-title");
      const block = document.querySelector<HTMLElement>(".settings-block");
      const fieldRow = document.querySelector<HTMLElement>(".field-row");

      const rect = (el: HTMLElement | null) =>
        el ? `${el.getBoundingClientRect().width.toFixed(1)} x ${el.getBoundingClientRect().height.toFixed(1)}` : "缺失";

      log(`nav items      = ${document.querySelectorAll(".settings-nav-item").length}`);
      log(`nav groups     = ${document.querySelectorAll(".settings-nav-group").length}`);
      log(`active item    = ${document.querySelector(".settings-nav-item.active")?.textContent?.trim()}`);
      log(`topbar         = ${rect(topbar)}`);
      log(`nav            = ${rect(nav)}`);
      log(`content card   = ${rect(content)}`);
      log(`content title  = ${title?.textContent?.trim()} (${rect(title)})`);
      log(`first block    = ${rect(block)}`);
      log(`field rows     = ${document.querySelectorAll(".field-row").length}`);
      log(`first row      = ${rect(fieldRow)}`);
      log(`label width    = ${document.querySelector<HTMLElement>(".field-row > .field-label")?.getBoundingClientRect().width.toFixed(1)}`);
      log(document.querySelector(".settings-nav-item") ? "\n✅ 设置面板已渲染" : "\n❌ 设置面板未渲染");
    });

    return () => h("div", null, [h(SettingsDrawer as never, { connectionCount: 3 })]);
  },
});

createApp(Probe).use(i18n).mount("#app");
