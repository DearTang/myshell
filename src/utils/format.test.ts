import { describe, expect, it } from "vitest";
import { formatBytes, formatDuration, formatPercent, formatRate } from "./format";

describe("数字展示", () => {
  it.each([
    [null, "—"], [undefined, "—"], [-1, "—"], [Number.NaN, "—"], [Number.POSITIVE_INFINITY, "—"], [0, "0 B"],
    [1023, "1,023 B"], [1024, "1 KB"], [1536, "1.5 KB"], [1024 ** 5, "1 PB"],
  ])("字节 %s 显示为 %s", (input, expected) => {
    expect(formatBytes(input)).toBe(expected);
  });

  it("速率复用字节单位并追加 /s", () => {
    expect(formatRate(0)).toBe("0 B/s");
    expect(formatRate(1024)).toBe("1 KB/s");
    expect(formatRate(Number.NaN)).toBe("—");
  });

  it("百分比保留合法负值并限制精度", () => {
    expect(formatPercent(12.34, 1)).toBe("12.3%");
    expect(formatPercent(-2)).toBe("-2%");
    expect(formatPercent(1.23456, 9)).toBe("1.2346%");
    expect(formatPercent(1.2, Number.NaN)).toBe("1%");
    expect(formatPercent(Number.POSITIVE_INFINITY)).toBe("—");
  });

  it.each([
    [null, "—"], [0, "—"], [-1, "—"], [Number.NaN, "—"], [0.1, "1秒"],
    [59.1, "60秒"], [60, "1分"], [3599.1, "1小时0分"], [3600, "1小时0分"],
  ])("时长 %s 秒显示为 %s", (input, expected) => {
    expect(formatDuration(input)).toBe(expected);
  });
});
