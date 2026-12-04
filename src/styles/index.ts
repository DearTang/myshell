// 样式入口：应用与调试探针共用同一加载顺序，避免探针观感与真实界面漂移。
// 顺序：myui 组件样式 → myui 兼容/壳层覆盖 → 设置页布局原语 → MyShell 壳层与令牌。
// Element Plus 已完全移除（v2.23 起）：不再有 EP 基础样式与 EP 主题映射层。
import "myui/styles";
import "./myui-compat.scss";
import "./settings-layout.scss";
import "./app.css";
