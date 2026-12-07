import { createApp, nextTick, type App } from "vue";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { setupMyUII18n } from "myui";
import { i18n } from "@/i18n";
import KnownHostsSection from "./KnownHostsSection.vue";

const api = vi.hoisted(() => ({
  planKnownHostsImport: vi.fn(),
  applyKnownHostsImport: vi.fn(),
  listKnownHostsForExport: vi.fn(),
  exportKnownHosts: vi.fn(),
}));
const dialog = vi.hoisted(() => ({ open: vi.fn(), save: vi.fn() }));

vi.mock("@/api", () => api);
vi.mock("@tauri-apps/plugin-dialog", () => dialog);

setupMyUII18n(i18n);

let app: App | null = null;
let host: HTMLElement | null = null;

function mount(): HTMLElement {
  host = document.createElement("div");
  document.body.appendChild(host);
  app = createApp(KnownHostsSection);
  app.use(i18n);
  app.mount(host);
  return host;
}

function buttons(): HTMLButtonElement[] {
  return [...document.body.querySelectorAll("button")];
}

async function clickText(text: string): Promise<void> {
  const button = [...buttons()].reverse().find((candidate) => candidate.textContent?.includes(text));
  if (!button) throw new Error(`button not found: ${text}`);
  button.click();
  await nextTick();
}

beforeEach(() => {
  vi.clearAllMocks();
  api.applyKnownHostsImport.mockResolvedValue({ imported: 1, duplicates: 1, conflicts: 1 });
  api.listKnownHostsForExport.mockResolvedValue([
    { host: "example.com", port: 22, keyType: "ssh-ed25519", publicKey: "AAAA", fingerprint: "SHA256:a", firstSeen: "0" },
    { host: "legacy.example", port: 22, keyType: "ssh-rsa", publicKey: "", fingerprint: "SHA256:b", firstSeen: "1" },
  ]);
  api.exportKnownHosts.mockResolvedValue(1);
});

afterEach(() => {
  app?.unmount();
  app = null;
  host?.remove();
  host = null;
  document.body.innerHTML = "";
});

describe("KnownHostsSection", () => {
  it("previews duplicates/conflicts and submits only new source lines", async () => {
    dialog.open.mockResolvedValue("C:/keys/known_hosts");
    api.planKnownHostsImport.mockResolvedValue({
      items: [
        { entry: { host: "new.example", port: 22, keyType: "ssh-ed25519", publicKey: "AAAA", fingerprint: "SHA256:a", lineNumber: 1 }, status: "imported" },
        { entry: { host: "same.example", port: 22, keyType: "ssh-rsa", publicKey: "BBBB", fingerprint: "SHA256:b", lineNumber: 2 }, status: "duplicate" },
        { entry: { host: "changed.example", port: 22, keyType: "ssh-ed25519", publicKey: "CCCC", fingerprint: "SHA256:c", lineNumber: 3 }, status: "conflict" },
      ],
      errors: [{ lineNumber: 4, reason: "公钥非法" }],
    });
    mount();
    await clickText("导入 known_hosts");
    await nextTick();
    expect(api.planKnownHostsImport).toHaveBeenCalledWith("C:/keys/known_hosts");
    expect(document.body.textContent).toContain("重复（跳过）");
    expect(document.body.textContent).toContain("冲突（不覆盖）");
    expect(document.body.textContent).toContain("第 4 行");
    await nextTick();
    await clickText("导入 1 项");
    expect(api.applyKnownHostsImport).toHaveBeenCalledWith([1]);
    expect(document.body.textContent).toContain("冲突未覆盖 1 项");
  });

  it("exports only records with a real public key to the chosen new file", async () => {
    dialog.save.mockResolvedValue("D:/backup/myshell-known-hosts.txt");
    mount();
    await clickText("导出到新文件");
    await nextTick();
    expect(document.body.textContent).toContain("已排除 1 项");
    await nextTick();
    await clickText("导出到新文件");
    expect(api.exportKnownHosts).toHaveBeenCalledTimes(1);
    const [records, path] = api.exportKnownHosts.mock.calls[0];
    expect(records).toHaveLength(1);
    expect(records[0].host).toBe("example.com");
    expect(path).toBe("D:/backup/myshell-known-hosts.txt");
    expect(document.body.textContent).toContain("已导出 1 项到新文件");
  });

  it("does not write a fake export when all records lack public keys", async () => {
    dialog.save.mockResolvedValue("D:/backup/myshell-known-hosts.txt");
    api.listKnownHostsForExport.mockResolvedValue([
      { host: "legacy.example", port: 22, keyType: "ssh-rsa", publicKey: "", fingerprint: "SHA256:b", firstSeen: "1" },
    ]);
    mount();
    await clickText("导出到新文件");
    await nextTick();
    expect(document.body.textContent).toContain("没有可导出的记录");
    expect(api.exportKnownHosts).not.toHaveBeenCalled();
  });
});
