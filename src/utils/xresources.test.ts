import { describe, expect, it } from "vitest";
import { parseXresources } from "./xresources";

describe("parseXresources", () => {
  it("解析 background / foreground / 16 色与 rgb: 写法", () => {
    const text = [
      "! comment",
      "*.background: #112233",
      "*.foreground: #eeeeee",
      "*.color0: #000000",
      "*.color1: rgb:ff/00/80",
      "URxvt.color2: #0f0",
      "URxvt*color3: #123456",
    ].join("\n");
    const parsed = parseXresources(text);
    expect(parsed).not.toBeNull();
    expect(parsed!.background).toBe("#112233");
    expect(parsed!.foreground).toBe("#eeeeee");
    expect(parsed!.black).toBe("#000000");
    expect(parsed!.red).toBe("#ff0080");
    expect(parsed!.green).toBe("#00ff00");
    expect(parsed!.yellow).toBe("#123456");
  });

  it("命中不足或无关文本返回 null", () => {
    expect(parseXresources("foo.bar: baz")).toBeNull();
    expect(parseXresources("*.background: #111111\n*.foreground: #ffffff")).toBeNull();
  });
});
