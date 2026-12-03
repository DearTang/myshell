// 样式入口：应用与调试探针共用同一加载顺序，避免探针观感与真实界面漂移。
// 顺序：EP 基础 → EP 暗色变量 → myui 组件样式 → myui 的 EP 覆盖 →
// 应用侧 EP 主题 → myui 兼容层 → 设置页布局原语 → MyShell 壳层与令牌。
import "element-plus/dist/index.css";
import "element-plus/theme-chalk/dark/css-vars.css";
import "myui/styles";
import "myui/element-theme";
import "./element-theme.scss";
import "./myui-compat.scss";
import "./settings-layout.scss";
import "./app.css";
