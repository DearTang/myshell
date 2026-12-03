import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { normalizeThemeMode, resolveThemeDark, systemPrefersDark } from "@/utils/theme";
import { applyAppearanceValues, readAppearanceValues, type AppearanceValues } from "@/utils/appearanceThemes";

const listeners = new Set<(event: MediaQueryListEvent) => void>();
let prefersDark = false;

function installMatchMedia(): void {
  listeners.clear();
  Object.defineProperty(window, "matchMedia", {
    configurable: true,
    value: vi.fn((query: string) => ({
      matches: query === "(prefers-color-scheme: dark)" && prefersDark,
      media: query,
      onchange: null,
      addEventListener: (_type: string, listener: (event: MediaQueryListEvent) => void) => listeners.add(listener),
      removeEventListener: (_type: string, listener: (event: MediaQueryListEvent) => void) => listeners.delete(listener),
      addListener: () => {},
      removeListener: () => {},
      dispatchEvent: () => false,
    })),
  });
}

function changeSystemTheme(dark: boolean): void {
  prefersDark = dark;
  for (const listener of listeners) listener({ matches: dark } as MediaQueryListEvent);
}

afterEach(() => {
  listeners.clear();
});

beforeEach(() => {
  localStorage.clear();
  document.documentElement.className = "";
  document.documentElement.removeAttribute("data-theme");
  prefersDark = false;
  installMatchMedia();
  vi.resetModules();
});

describe("主题三态", () => {
  it("只接受浅色、暗色、跟随系统，非法值回落暗色", () => {
    expect(normalizeThemeMode("light")).toBe("light");
    expect(normalizeThemeMode("dark")).toBe("dark");
    expect(normalizeThemeMode("system")).toBe("system");
    expect(normalizeThemeMode("auto")).toBe("dark");
    expect(normalizeThemeMode(null)).toBe("dark");
  });

  it("跟随系统读取实时偏好，显式档位不受系统覆盖", () => {
    expect(systemPrefersDark()).toBe(false);
    expect(resolveThemeDark("system")).toBe(false);
    expect(resolveThemeDark("system", true)).toBe(true);
    expect(resolveThemeDark("light", true)).toBe(false);
    expect(resolveThemeDark("dark", false)).toBe(true);
  });

  it("旧版两态偏好可恢复，system 持久化后可重新解析", async () => {
    localStorage.setItem("myshell.ui.prefs", JSON.stringify({ themeChoice: "light" }));
    localStorage.setItem("myshell-theme-choice", "light");
    // 测试需要重置模块单例，静态导入无法重建 store 与系统监听。
    const legacy = await import("./ui");
    legacy.applyTheme();
    expect(legacy.ui.themeChoice).toBe("light");
    expect(legacy.ui.isDark).toBe(false);

    vi.resetModules();
    localStorage.setItem("myshell-theme-choice", "system");
    // 同上：重置后重新验证 system 持久化的启动解析。
    const system = await import("./ui");
    system.applyTheme();
    expect(system.ui.themeChoice).toBe("system");
    expect(system.ui.isDark).toBe(false);
  });

  it("跟随模式下系统变化实时更新 DOM，手动选择后停止跟随", async () => {
    // 同上：每个用例从干净的主题 store 与监听器开始。
    const { ui, applyTheme, setThemeChoice } = await import("./ui");
    setThemeChoice("system");
    expect(ui.isDark).toBe(false);
    expect(document.documentElement.dataset.theme).toBe("light");

    changeSystemTheme(true);
    expect(ui.themeChoice).toBe("system");
    expect(ui.isDark).toBe(true);
    expect(document.documentElement.classList.contains("dark")).toBe(true);
    expect(document.documentElement.dataset.theme).toBe("dark");

    setThemeChoice("light");
    changeSystemTheme(true);
    expect(ui.themeChoice).toBe("light");
    expect(ui.isDark).toBe(false);
    expect(localStorage.getItem("myshell-theme-choice")).toBe("light");
    expect(JSON.parse(localStorage.getItem("myshell.ui.prefs") ?? "{}").themeChoice).toBe("light");
    applyTheme();
  });

  it("外观快照记录实际明暗，应用后退出跟随系统", async () => {
    // 同上：隔离快照用例的主题状态。
    const { ui, setThemeChoice } = await import("./ui");
    setThemeChoice("system");
    changeSystemTheme(true);
    const appearance = {
      paletteId: "carbon",
      accentHue: 180,
      uiSolidity: 0,
      popupSolidity: 0.5,
      bgImage: { mode: "glow" as const, image: "", opacity: 0.22 },
    };
    const values: AppearanceValues = readAppearanceValues({
      appearance,
      ui: { isDark: ui.isDark, uiFontPx: 14, motionEnabled: true },
    });
    expect(values.isDark).toBe(true);

    changeSystemTheme(false);
    let appliedMode = "";
    applyAppearanceValues({
      setThemeChoice: (choice) => { appliedMode = choice; setThemeChoice(choice); },
      setPaletteId: vi.fn(),
      setAccentHue: vi.fn(),
      setSolidity: vi.fn(),
      setUiFontPx: vi.fn(),
      setMotionEnabled: vi.fn(),
      setBgImage: vi.fn(),
    }, values);
    expect(appliedMode).toBe("dark");
    expect(ui.themeChoice).toBe("dark");
    expect(ui.isDark).toBe(true);
  });
});
