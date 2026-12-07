// 终端输出 base64 解码：后端把 Vec<u8> 编码成标准 base64 字符串，避免
// JSON 数字数组把每个字节展开成 3–4 个字符。这里必须逐字节还原，
// 中文 / ANSI / 任意二进制都不能经过 UTF-8 文本层。
import { describe, expect, it } from "vitest";
import { decodeBase64Bytes } from "../api";

describe("decodeBase64Bytes", () => {
  it("解码 ASCII 与多字节 UTF-8", () => {
    const source = new TextEncoder().encode("hello 世界");
    const decoded = decodeBase64Bytes(btoa(String.fromCharCode(...source)));
    expect(Array.from(decoded)).toEqual(Array.from(source));
  });

  it("保留 ANSI 控制序列与任意二进制字节", () => {
    const source = new Uint8Array([0x1b, 0x5b, 0x33, 0x31, 0x6d, 0x00, 0xff, 0x80, 0x0a]);
    const decoded = decodeBase64Bytes(btoa(String.fromCharCode(...source)));
    expect(Array.from(decoded)).toEqual(Array.from(source));
  });

  it("空 base64 解码为空数组", () => {
    expect(decodeBase64Bytes("")).toEqual(new Uint8Array(0));
  });
});
