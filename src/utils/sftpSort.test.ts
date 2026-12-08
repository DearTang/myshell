import { describe, expect, it } from "vitest";
import { sortEntries } from "./sftpSort";
import type { FileEntry } from "@/api";

function entry(over: Partial<FileEntry> & Pick<FileEntry, "name">): FileEntry {
  return {
    path: `/x/${over.name}`,
    is_dir: false,
    size: 0,
    permissions: "-rw-r--r--",
    modified: "0",
    ...over,
  };
}

const FILES: FileEntry[] = [
  entry({ name: "b.txt", size: 20, modified: "2000" }),
  entry({ name: "中文.ZIP", size: 10, modified: "3000" }),
  entry({ name: "a.log", size: 30, modified: "1000" }),
  entry({ name: "folder", is_dir: true, size: 0, modified: "5000" }),
  entry({ name: "zdir", is_dir: true, size: 0, modified: "4000" }),
];

describe("sortEntries", () => {
  it("目录始终在前，名称按中文排序", () => {
    const out = sortEntries(FILES, "name", "asc").map((e) => e.name);
    expect(out.slice(0, 2)).toEqual(["folder", "zdir"]);
    // zh-CN collator 把汉字排在拉丁字母之前（与 Windows 资源管理器一致）。
    expect(out.slice(2)).toEqual(["中文.ZIP", "a.log", "b.txt"]);
  });

  it("大小降序只影响文件，目录仍在最前", () => {
    const out = sortEntries(FILES, "size", "desc").map((e) => e.name);
    expect(out.slice(0, 2)).toEqual(["folder", "zdir"]);
    expect(out.slice(2)).toEqual(["a.log", "b.txt", "中文.ZIP"]);
  });

  it("修改时间按数值排序，空值视为 0", () => {
    const withEmpty = [...FILES, entry({ name: "nodate" })];
    const out = sortEntries(withEmpty, "modified", "asc").map((e) => e.name);
    // 目录内部按时间：zdir(4000) 在 folder(5000) 前；文件里空值排最前。
    expect(out[0]).toBe("zdir");
    expect(out[1]).toBe("folder");
    expect(out[2]).toBe("nodate");
    expect(out[3]).toBe("a.log");
    expect(out[out.length - 1]).toBe("中文.ZIP");
  });

  it("类型按扩展名排序，同扩展名回退名称", () => {
    const out = sortEntries(FILES, "type", "asc").map((e) => e.name);
    expect(out.slice(0, 2)).toEqual(["folder", "zdir"]);
    expect(out.slice(2)).toEqual(["a.log", "b.txt", "中文.ZIP"]);
  });

  it("不修改入参数组", () => {
    const before = FILES.map((e) => e.name);
    sortEntries(FILES, "size", "desc");
    expect(FILES.map((e) => e.name)).toEqual(before);
  });
});
