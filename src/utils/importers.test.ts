import { describe, expect, it } from "vitest";
import { parseOsc7Path } from "@/utils/osc7";
import { parseFinalShell, parseXshell } from "@/utils/importers";

describe("parseOsc7Path", () => {
  it("解析 file://host/path 并做 URI 解码", () => {
    expect(parseOsc7Path("file://host/var/log")).toBe("/var/log");
    expect(parseOsc7Path("file://my%20host/home/user/my%20dir")).toBe("/home/user/my dir");
  });

  it("非 OSC 7 形态返回 null", () => {
    expect(parseOsc7Path("http://example.com/x")).toBeNull();
    expect(parseOsc7Path("file://hostonly")).toBeNull();
  });
});

describe("importers FinalShell / Xshell", () => {
  it("FinalShell JSON 解析主机、端口、用户名与密钥方式", () => {
    const json = JSON.stringify({
      name: "prod-web",
      host: "10.1.2.3",
      port: "2222",
      user_name: "deploy",
      method: "publickey",
      group_name: "/ops",
    });
    const result = parseFinalShell(json);
    expect(result.errors).toEqual([]);
    expect(result.configs).toHaveLength(1);
    const c = result.configs[0];
    expect(c.name).toBe("prod-web");
    expect(c.host).toBe("10.1.2.3");
    expect(c.port).toBe(2222);
    expect(c.username).toBe("deploy");
    expect(c.auth_method).toBe("key");
    expect(c.group_path).toBe("/ops");
  });

  it("Xshell UTF-16LE 交错文本解析并回退文件名作会话名", () => {
    const ascii =
      "[CONNECTION]\r\nProtocol=SSH\r\nHost=10.9.8.7\r\nPort=2200\r\nUserName=admin\r\n";
    const mangled = "\uFEFF" + ascii.split("").map((ch) => ch + "\u0000").join("");
    const result = parseXshell(mangled, "C:\\sessions\\prod-db.xsh");
    expect(result.errors).toEqual([]);
    expect(result.configs).toHaveLength(1);
    const c = result.configs[0];
    expect(c.name).toBe("prod-db");
    expect(c.host).toBe("10.9.8.7");
    expect(c.port).toBe(2200);
    expect(c.username).toBe("admin");
  });
});
