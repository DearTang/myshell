import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export interface RemoteEditorTarget {
  sessionId: string;
  source: "ssh" | "ftp";
  path: string;
}

interface TransferDone {
  requestId: string;
  errors: string[];
}

const MAX_TEXT_BYTES = 2 * 1024 * 1024;
const MAX_PATH_BYTES = 4096;
const TRANSFER_TIMEOUT_MS = 120_000;

function validateTarget(target: RemoteEditorTarget): void {
  if (!target.sessionId) throw new Error("远程编辑：会话 ID 不能为空");
  if (target.source !== "ssh" && target.source !== "ftp") {
    throw new Error("远程编辑：不支持的连接类型");
  }
  if (!target.path || target.path.includes("\0") || new TextEncoder().encode(target.path).length > MAX_PATH_BYTES) {
    throw new Error(`远程编辑：文件路径无效（${target.path}）`);
  }
}

function splitRemotePath(path: string): { directory: string; name: string } {
  const trimmed = path.replace(/\/+$/, "");
  const slash = trimmed.lastIndexOf("/");
  if (slash < 0 || slash === trimmed.length - 1) {
    throw new Error(`远程编辑：文件路径无效（${path}）`);
  }
  return { directory: trimmed.slice(0, slash) || "/", name: trimmed.slice(slash + 1) };
}

function validateContent(content: string): void {
  if (new TextEncoder().encode(content).length > MAX_TEXT_BYTES) {
    throw new Error(`远程编辑：内容超过 ${MAX_TEXT_BYTES} 字节上限`);
  }
}

async function transferFile(
  target: RemoteEditorTarget,
  workspace: string,
  direction: "download" | "upload",
): Promise<void> {
  const { directory, name } = splitRemotePath(target.path);
  const separator = workspace.includes("\\") ? "\\" : "/";
  const localPath = `${workspace}${separator}${name}`;
  const requestId = crypto.randomUUID();
  let unlisten: UnlistenFn | undefined;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let settle!: () => void;
  let fail!: (error: Error) => void;
  const done = new Promise<void>((resolve, reject) => {
    settle = resolve;
    fail = reject;
  });
  try {
    unlisten = await listen<TransferDone>("sftp_transfer_done", (event) => {
      if (event.payload.requestId !== requestId) return;
      if (event.payload.errors.length) fail(new Error(event.payload.errors.join("；")));
      else settle();
    });
    timer = setTimeout(() => fail(new Error("传输超时")), TRANSFER_TIMEOUT_MS);
    if (direction === "upload") {
      await invoke("sftp_upload", {
        sessionId: target.sessionId,
        localPaths: [localPath],
        remoteDestDir: directory,
        requestId,
      });
    } else {
      await invoke("sftp_download", {
        sessionId: target.sessionId,
        remotePaths: [target.path],
        localDestDir: workspace,
        requestId,
        concurrency: 1,
      });
    }
    await done;
  } finally {
    clearTimeout(timer);
    unlisten?.();
  }
}

async function createWorkspace(): Promise<string> {
  return await invoke<string>("create_transfer_workspace");
}

async function cleanupWorkspace(path: string): Promise<void> {
  try {
    await invoke("cleanup_transfer_workspace", { path });
  } catch {
    // Cleanup failure must not mask the transfer/read error.
  }
}

function localFilePath(workspace: string, remotePath: string): string {
  return `${workspace}${workspace.includes("\\") ? "\\" : "/"}${splitRemotePath(remotePath).name}`;
}

export async function loadRemoteText(target: RemoteEditorTarget): Promise<string> {
  validateTarget(target);
  splitRemotePath(target.path);
  const workspace = await createWorkspace();
  try {
    await transferFile(target, workspace, "download");
    return await invoke<string>("read_transfer_text", { path: localFilePath(workspace, target.path) });
  } finally {
    await cleanupWorkspace(workspace);
  }
}

export async function saveRemoteText(target: RemoteEditorTarget, content: string): Promise<void> {
  validateTarget(target);
  validateContent(content);
  splitRemotePath(target.path);
  const workspace = await createWorkspace();
  try {
    const localPath = localFilePath(workspace, target.path);
    await invoke("write_transfer_text", { path: localPath, content });
    await transferFile(target, workspace, "upload");
  } finally {
    await cleanupWorkspace(workspace);
  }
}
