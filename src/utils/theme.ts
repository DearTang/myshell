/** 主题三态与系统明暗解析；纯函数，供 store 与测试共用。 */
export type ThemeMode = "light" | "dark" | "system";

/** 控件与持久化都是不可信输入：只认三个合法档位，其余回落深色。 */
export function normalizeThemeMode(value: unknown): ThemeMode {
  return value === "light" || value === "system" ? value : "dark";
}

/** 系统是否偏好深色；无 matchMedia 的运行环境按浅色兜底。 */
export function systemPrefersDark(): boolean {
  return typeof window.matchMedia === "function" && window.matchMedia("(prefers-color-scheme: dark)").matches;
}

/** 跟随系统时取实时偏好，显式档位直接由用户选择决定。 */
export function resolveThemeDark(mode: ThemeMode, prefersDark = systemPrefersDark()): boolean {
  return normalizeThemeMode(mode) === "system" ? prefersDark : mode === "dark";
}
