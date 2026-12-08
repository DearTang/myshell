// SFTP 文件列表排序：目录永远在前，其余按列排序。纯函数便于单测。
import type { FileEntry } from "@/api";

export type SftpSortKey = "name" | "size" | "type" | "modified";
export type SortDirection = "asc" | "desc";

const NAME_COLLATOR = new Intl.Collator("zh-CN", { numeric: true, sensitivity: "base" });

function extensionOf(name: string): string {
  const dot = name.lastIndexOf(".");
  return dot > 0 && dot < name.length - 1 ? name.slice(dot + 1).toLowerCase() : "";
}

/** 修改时间的 epoch 秒；空值/解析失败按 0 处理。 */
function mtimeSeconds(raw: string): number {
  const n = Number(raw);
  return Number.isFinite(n) && n > 0 ? n : 0;
}

/** 返回排好序的新数组（不修改入参）。目录始终在前，方向只作用于同类型内部。 */
export function sortEntries(
  entries: readonly FileEntry[],
  key: SftpSortKey,
  direction: SortDirection,
): FileEntry[] {
  const sign = direction === "asc" ? 1 : -1;
  const compare = (a: FileEntry, b: FileEntry): number => {
    if (a.is_dir !== b.is_dir) return a.is_dir ? -1 : 1;
    switch (key) {
      case "name":
        return NAME_COLLATOR.compare(a.name, b.name) * sign;
      case "size":
        return (a.size - b.size) * sign;
      case "type":
        return (
          NAME_COLLATOR.compare(extensionOf(a.name), extensionOf(b.name)) * sign ||
          NAME_COLLATOR.compare(a.name, b.name) * sign
        );
      case "modified":
        return (mtimeSeconds(a.modified) - mtimeSeconds(b.modified)) * sign;
    }
  };
  return [...entries].sort(compare);
}
