// OSC 7（`file://host/path`）解析：取 shell 上报的当前工作目录。
export function parseOsc7Path(data: string): string | null {
  const m = /^file:\/\/[^/]*(\/.*)$/.exec(data.trim());
  if (!m) return null;
  try {
    return decodeURIComponent(m[1]);
  } catch {
    return m[1];
  }
}
