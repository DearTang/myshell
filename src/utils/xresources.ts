// Xresources 终端配色导入：解析 `*.background` / `*.foreground` /
// `*.cursorColor` / `*.color0`..`*.color15`，产出 xterm 主题字段。
import type { TerminalTheme } from "@/themes";

const X11_NAMES: Record<string, string> = {
  black: "#000000",
  white: "#ffffff",
  red: "#ff0000",
  green: "#00ff00",
  blue: "#0000ff",
  yellow: "#ffff00",
  magenta: "#ff00ff",
  cyan: "#00ffff",
};

function normalizeColor(raw: string): string | null {
  const v = raw.trim().toLowerCase();
  if (X11_NAMES[v]) return X11_NAMES[v];
  if (/^#[0-9a-f]{6}$/.test(v)) return v;
  if (/^#[0-9a-f]{3}$/.test(v)) {
    return "#" + v.slice(1).split("").map((c) => c + c).join("");
  }
  const rgb = /^rgb:([0-9a-f]{1,4})\/([0-9a-f]{1,4})\/([0-9a-f]{1,4})$/.exec(v);
  if (rgb) {
    const to2 = (part: string) => {
      const n = parseInt(part, 16);
      const max = (1 << (part.length * 4)) - 1;
      return Math.round((n / max) * 255).toString(16).padStart(2, "0");
    };
    return `#${to2(rgb[1])}${to2(rgb[2])}${to2(rgb[3])}`;
  }
  return null;
}

const KEYS: Record<string, keyof TerminalTheme> = {
  background: "background",
  foreground: "foreground",
  cursorcolor: "cursor",
  cursorcolor2: "cursorAccent",
  color0: "black",
  color1: "red",
  color2: "green",
  color3: "yellow",
  color4: "blue",
  color5: "magenta",
  color6: "cyan",
  color7: "white",
  color8: "brightBlack",
  color9: "brightRed",
  color10: "brightGreen",
  color11: "brightYellow",
  color12: "brightBlue",
  color13: "brightMagenta",
  color14: "brightCyan",
  color15: "brightWhite",
};

/** Parse an Xresources snippet into the subset of TerminalTheme it defines. */
export function parseXresources(text: string): Partial<TerminalTheme> | null {
  const out: Partial<TerminalTheme> = {};
  let hits = 0;
  for (const rawLine of text.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("!") || line.startsWith("#")) continue;
    const m = /^(?:[^:]*[.*])?([a-zA-Z0-9]+)\s*:\s*(.+)$/.exec(line);
    if (!m) continue;
    const target = KEYS[m[1].toLowerCase()];
    if (!target) continue;
    const color = normalizeColor(m[2]);
    if (!color) continue;
    out[target] = color;
    hits++;
  }
  return hits >= 3 ? out : null;
}
