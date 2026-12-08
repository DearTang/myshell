// 拖拽上传（把本地文件/文件夹拖进终端 → 上传到远端当前目录）。
// Tauri 2 的拖放是窗口级原生事件（tauri://drag-*），不是 DOM dragover ——
// WebView2 里 HTML5 拖放被 wry 的 IDropTarget 接管，前端 dragover/drop
// 永远不会触发。事件订阅在 TerminalPanel 的每轮终端生命周期里做，判定与
// 传输状态都在这里。
import { ref } from "vue";
import type { Ref } from "vue";
import { toast } from "myui";
import {
  onSftpTransferDone,
  onSftpTransferProgress,
  sftpCancelTransfer,
  sftpCheckDirConflicts,
  sftpUpload,
  probeUploadCapabilities,
} from "@/api";
import type { SftpDirConflictReport, SftpTransferProgressPayload, UploadCapabilities } from "@/api";

export interface DropTransferState {
  phase: "upload";
  currentFile: string;
  fileIndex: number;
  fileCount: number;
  bytesDone: number;
  bytesTotal: number;
  errors: string[];
  done: boolean;
  startTime: number;
  requestId: string;
}

export interface PendingDrop {
  dest: string;
  paths: string[];
  conflictNames: string[];
}

export interface DropUploadDeps {
  /** 当前终端会话 id（重连会换新值）。 */
  getSessionId(): string;
  /** 本地终端没有 SSH 会话，sftp_upload 无从打开子系统。 */
  isLocalTerminal(): boolean;
  /** ZMODEM 会话进行中时终端输入被吞，拖入会污染协议流。 */
  isZmodemActive(): boolean;
  /** 向 PTY 写一行（rz 通道用）。 */
  sendTo(sid: string, data: string): Promise<void>;
  /** 取远端当前目录（哨兵探针，由 TerminalPanel 持有）。 */
  probeRemoteCwd(): Promise<string | null>;
}

export interface DropUploadController {
  /** 拖入时的落点高亮。 */
  fileDropActive: Ref<boolean>;
  /** 松手后的「准备中」遮罩（能力探测 + cwd 探针期间）。 */
  dropPreparing: Ref<boolean>;
  /** 进行中 / 已完成的传输浮层状态。 */
  dropTransfer: Ref<DropTransferState | null>;
  /** 计时器基准（每 1s 推进，驱动已用时间 / 速度 / 剩余）。 */
  dropTickNow: Ref<number>;
  /** 远端已存在同名目录时的待确认上传。 */
  pendingDrop: Ref<PendingDrop | null>;
  /** 两条通道都不可用时的安装指引。 */
  capsUnavailable: Ref<{ message: string | null; hint: string | null } | null>;
  /** 走 ZMODEM 通道时挂起的待传路径（等 zmodem_start 来取）。 */
  autoUploadPaths: Ref<string[] | null>;
  /** 本轮拖拽的 ZMODEM 会话是否在进行中。 */
  dragZmodemActive: Ref<boolean>;
  /** 拖放落点判定用的面板 DOM。 */
  panelEl: Ref<HTMLElement | null>;
  /** 用户在冲突对话框的三个出口上做的选择。 */
  resolveDropConflict(choice: "merge" | "skip" | "cancel"): void;
  /** 关闭传输浮层并摘掉监听。 */
  closeDropTransfer(): void;
  /** 取消进行中的传输。 */
  cancelTransfer(): void;
  /** 复制安装指引到剪贴板。 */
  copyInstallHint(): void;
  /** 取走挂起的 ZMODEM 上传路径（zmodem_start 到达时调用）。
   *  顺带停掉 rz 看门狗 —— 会话已经起了，看门狗再跑就是误报。 */
  takeAutoUploadPaths(): string[] | null;
  /** 拖入的路径开始走上传流程（落点已判定为本面板）。 */
  handleDroppedPaths(paths: string[]): void;
  /** 拖放事件处理器（由 TerminalPanel 在每轮生命周期里订阅）。 */
  dragHandlers: {
    onDragEnter(e: { payload?: { paths?: string[] } }): void;
    onDragOver(e: { payload: { position: { x: number; y: number } } }): void;
    onDragLeave(): void;
    onDrop(e: { payload: { paths?: string[]; position: { x: number; y: number } } }): void;
  };
  /** 终端生命周期结束时的收场（作废挂起状态、停看门狗）。 */
  dispose(): void;
}

/** 本地路径的 basename（拖入路径可能是 Windows 或 POSIX 分隔符）。 */
function basenameOf(p: string): string {
  const i = Math.max(p.lastIndexOf("/"), p.lastIndexOf("\\"));
  return i >= 0 ? p.slice(i + 1) : p;
}

export function useDropUpload(deps: DropUploadDeps): DropUploadController {
  const fileDropActive = ref(false);
  const dropTransfer = ref<DropTransferState | null>(null);
  const dropTickNow = ref(Date.now());
  const dropPreparing = ref(false);
  const pendingDrop = ref<PendingDrop | null>(null);
  const capsUnavailable = ref<{ message: string | null; hint: string | null } | null>(null);
  const autoUploadPaths = ref<string[] | null>(null);
  const dragZmodemActive = ref(false);
  const panelEl = ref<HTMLElement | null>(null);

  let dropTickTimer: ReturnType<typeof setInterval> | null = null;
  let dropUnlisten: Array<() => void> = [];
  /** rz 启动看门狗：12s 内没等到 zmodem_start 就按「rz 不可用」收场。 */
  let rzWatchdog: ReturnType<typeof setTimeout> | null = null;
  /** 传输监听是否已被 closeDropTransfer 摘除（供 beginDropUpload 在订阅
   *  到位的瞬间判断自己是不是迟到了）。 */
  let dropListenersDetached = false;

  function startDropTick(): void {
    stopDropTick();
    dropTickNow.value = Date.now();
    dropTickTimer = setInterval(() => {
      dropTickNow.value = Date.now();
    }, 1000);
  }

  function stopDropTick(): void {
    if (dropTickTimer !== null) {
      clearInterval(dropTickTimer);
      dropTickTimer = null;
    }
  }

  /** 完成提示。目录数由后端给出（前端从进度事件里推不出来）。 */
  function announceDropResult(fileCount: number, createdDirs: number): void {
    const files = Math.max(0, fileCount);
    if (files === 0 && createdDirs === 0) return;
    let msg: string;
    if (files > 0 && createdDirs > 0) msg = `已上传 ${files} 个文件，创建 ${createdDirs} 个目录`;
    else if (files > 0) msg = `已上传 ${files} 个文件`;
    else msg = `已创建 ${createdDirs} 个目录`;
    toast(msg, { type: "success", duration: 4000 });
  }

  /** 真正发起传输（预检与用户确认都已完成）。 */
  async function beginDropUpload(paths: string[], dest: string): Promise<void> {
    if (paths.length === 0) return;
    const requestId = crypto.randomUUID();
    dropTransfer.value = {
      phase: "upload",
      currentFile: "",
      fileIndex: 0,
      fileCount: 0,
      bytesDone: 0,
      bytesTotal: 0,
      errors: [],
      done: false,
      startTime: Date.now(),
      requestId,
    };
    startDropTick();
    // 先订阅再调用：最早的 progress 事件不能丢（与 SftpPanel.runTransfer 同序）。
    // 订阅本身是异步的（IPC 往返）：在 await 期间 dispose 可能先跑完，那时
    // closeDropTransfer 已经退过、拿不到这两个 unlisten，监听就会泄漏（并在
    // 下一个会话里继续收到旧 requestId 的事件）。所以用一个显式标志让
    // closeDropTransfer 知道「有订阅在路上」，等它们到位再补摘。
    dropListenersDetached = false;
    const unP = await onSftpTransferProgress(requestId, (p: SftpTransferProgressPayload) => {
      const tr = dropTransfer.value;
      if (!tr || tr.requestId !== requestId) return;
      tr.currentFile = p.currentFile;
      tr.fileIndex = p.fileIndex;
      tr.fileCount = p.fileCount;
      tr.bytesDone = p.bytesDone;
      tr.bytesTotal = p.bytesTotal;
    });
    const unD = await onSftpTransferDone(requestId, (errors, createdDirs) => {
      const tr = dropTransfer.value;
      if (!tr || tr.requestId !== requestId) return;
      tr.done = true;
      tr.errors = errors;
      dropTickNow.value = Date.now();
      // 完成提示只在这里发：createdDirs 只有事件载荷带，命令返回值没有。
      // await 分支若也发，事件晚到一帧就会变成两条 toast。
      announceDropResult(tr.fileCount, createdDirs);
    });
    if (dropListenersDetached) {
      // 订阅还没到位，closeDropTransfer 已经执行过——立刻自摘，别泄漏。
      dropListenersDetached = false;
      unP();
      unD();
      return;
    }
    dropUnlisten.push(unP, unD);
    try {
      await sftpUpload(deps.getSessionId(), paths, dest, requestId);
      // 事件通常已先到；若还没到，只把浮层收成「完成」态，不重复提示。
      const tr = dropTransfer.value;
      if (tr && tr.requestId === requestId && !tr.done) {
        tr.done = true;
        dropTickNow.value = Date.now();
      }
    } catch (e) {
      const tr = dropTransfer.value;
      if (tr && tr.requestId === requestId) {
        tr.done = true;
        tr.errors = [...tr.errors, String(e)];
        dropTickNow.value = Date.now();
      }
    }
  }

  /** 冲突对话框的三个出口。 */
  function resolveDropConflict(choice: "merge" | "skip" | "cancel"): void {
    const pending = pendingDrop.value;
    pendingDrop.value = null;
    if (!pending) return;
    if (choice === "cancel") return;
    let paths = pending.paths;
    if (choice === "skip") {
      const names = new Set(pending.conflictNames);
      paths = pending.paths.filter((p) => !names.has(basenameOf(p)));
      if (paths.length === 0) {
        toast("已存在的目录均已跳过，没有需要上传的内容", { type: "info", duration: 4000 });
        return;
      }
    }
    void beginDropUpload(paths, pending.dest);
  }

  function closeDropTransfer(): void {
    stopDropTick();
    dropUnlisten.forEach((u) => u());
    dropUnlisten = [];
    // 让「订阅还在在路上」的 beginDropUpload 自行摘除刚拿到的监听。
    dropListenersDetached = true;
    dropTransfer.value = null;
  }

  function cancelTransfer(): void {
    const tr = dropTransfer.value;
    if (!tr) return;
    sftpCancelTransfer(tr.requestId).catch(() => {});
  }

  function copyInstallHint(): void {
    const hint = capsUnavailable.value?.hint;
    if (!hint) return;
    void navigator.clipboard
      .writeText(hint)
      .then(() => toast("已复制安装命令", { type: "success", duration: 2500 }))
      .catch(() => toast("复制失败，请手动选择命令复制", { type: "warning", duration: 3000 }));
  }

  function takeAutoUploadPaths(): string[] | null {
    const paths = autoUploadPaths.value;
    autoUploadPaths.value = null;
    if (rzWatchdog !== null) {
      clearTimeout(rzWatchdog);
      rzWatchdog = null;
    }
    return paths;
  }

  /** SFTP 通道（含目标目录预检、重名剔除、同名目录弹窗）。zmodemFallback
   *  为 true 时，预检因 SFTP 不可用而失败会自动改走 ZMODEM。 */
  async function startDropUploadSftp(
    rawPaths: string[],
    cwd: string | null,
    zmodemFallback: boolean,
  ): Promise<void> {
    const sid = deps.getSessionId();
    if (cwd === null) {
      toast("未能获取终端当前目录，将上传到主目录", { type: "warning", duration: 5000 });
    }
    let dest = cwd ?? "~";

    let report: SftpDirConflictReport;
    try {
      report = await sftpCheckDirConflicts(sid, rawPaths, dest);
    } catch (e) {
      if (zmodemFallback) {
        // SFTP 探测说可用但预检失败（探测与使用之间服务端拒绝/挂起）——
        // 有 lrzsz 就别让用户白等，直接换通道。
        toast("SFTP 子系统不可用，改用 ZMODEM 通道上传", { type: "info", duration: 4000 });
        startDropUploadZmodem(rawPaths);
        return;
      }
      toast(`无法检查远端目标目录，已取消上传：${e}`, { type: "error", duration: 6000 });
      return;
    }

    // 目标目录在拖入后、上传前被删掉（或探针拿到的是个已消失的路径）：
    // 回退主目录再检一次，避免后面每一步 create_dir 都失败。
    if (!report.destExists) {
      if (dest !== "~") {
        toast(`目标目录不存在或不可访问，已改用主目录：${dest}`, {
          type: "warning",
          duration: 6000,
        });
        dest = "~";
        try {
          report = await sftpCheckDirConflicts(sid, rawPaths, dest);
        } catch (e) {
          toast(`无法检查远端主目录，已取消上传：${e}`, { type: "error", duration: 6000 });
          return;
        }
      }
      if (!report.destExists) {
        toast(`远端目录不可用，已取消上传：${report.resolvedDest}`, {
          type: "error",
          duration: 6000,
        });
        return;
      }
    }

    // 批次内同名目录：两棵不同的本地树会落到同一个远端路径并静默混合，
    // 任何自动选择（先到先得/合并/改名）都是替用户猜。剔除并明确告知。
    let paths = rawPaths;
    const dupPaths = new Set(report.duplicatePaths);
    if (dupPaths.size > 0) {
      paths = rawPaths.filter((p) => !dupPaths.has(p));
      toast(
        `以下目录本次拖入重名，已跳过：${report.duplicateDirs.join("、")}（请分开拖入）`,
        { type: "warning", duration: 7000 },
      );
      if (paths.length === 0) return;
    }

    // 远端已存在同名目录 → 让用户决定合并还是跳过，不默认覆盖。
    if (report.existingDirs.length > 0) {
      pendingDrop.value = {
        dest: report.resolvedDest,
        paths,
        conflictNames: report.existingDirs,
      };
      return;
    }
    await beginDropUpload(paths, report.resolvedDest);
  }

  /** ZMODEM 通道：向 PTY 发 rz，等 zmodem_start 后把拖入的路径交给
   *  zmodemStartUpload（远端 rz 按 offer 的相对路径自动重建目录树）。
   *  这条路上没有同名目录弹窗——目录创建语义归远端 rz，客户端无法预检。 */
  function startDropUploadZmodem(paths: string[]): void {
    if (autoUploadPaths.value !== null) return; // 已有一轮在等 rz 启动
    autoUploadPaths.value = paths;
    dragZmodemActive.value = true;
    // rz 12s 内没起会话就收场。command not found 时 shell 早已回到提示符，
    // 不用补发任何按键；若恰好赶上启动，迟到的 zmodem_start 走正常选择器。
    rzWatchdog = setTimeout(() => {
      rzWatchdog = null;
      dragZmodemActive.value = false;
      if (autoUploadPaths.value !== null) {
        autoUploadPaths.value = null;
        toast("远端 rz 未在 12 秒内启动，已取消上传（安装 lrzsz 后重试）", {
          type: "error",
          duration: 6000,
        });
      }
    }, 12000);
    // `-y` = 覆盖已存在的同名文件。裸 rz 对已存在文件回 ZSKIP 直接拒收，
    // 用户看到的只是「传输失败」——实测 lrzsz 的默认行为就是跳过。
    deps.sendTo(deps.getSessionId(), "rz -y\n").catch(() => {
      if (rzWatchdog !== null) {
        clearTimeout(rzWatchdog);
        rzWatchdog = null;
      }
      autoUploadPaths.value = null;
      dragZmodemActive.value = false;
      toast("发送 rz 失败，已取消上传", { type: "error", duration: 5000 });
    });
  }

  async function startDropUploadInner(rawPaths: string[]): Promise<void> {
    let caps: UploadCapabilities;
    try {
      caps = await probeUploadCapabilities(deps.getSessionId());
    } catch (e) {
      toast(`无法探测服务端上传能力：${e}`, { type: "error", duration: 6000 });
      return;
    }

    const cwd = await deps.probeRemoteCwd();

    // 探测没跑完（exec 也不可用/超时）→ 能力未知，按旧逻辑试 SFTP，
    // 失败只能如实报错——此时不能建议装 lrzsz（可能装不上）。
    if (caps.sftpAvailable || !caps.probeCompleted) {
      await startDropUploadSftp(rawPaths, cwd, caps.zmodemAvailable && cwd !== null);
      return;
    }

    if (caps.zmodemAvailable) {
      // ZMODEM 在 PTY 的当前目录执行 rz；cwd 未知时不猜目录，直接取消
      // （此时往 PTY 发命令可能落进用户正开着的全屏程序里）。
      if (cwd === null) {
        toast("未能确定终端当前目录，已取消上传；请回到 shell 提示符后重试", {
          type: "warning",
          duration: 6000,
        });
        return;
      }
      startDropUploadZmodem(rawPaths);
      return;
    }

    // 两条路都没有：给可操作的安装指引，而不是一句无法执行的错误。
    capsUnavailable.value = {
      message: caps.message ?? "服务端既不支持 SFTP 子系统，也没有 lrzsz",
      hint: caps.installHint,
    };
  }

  async function startDropUpload(rawPaths: string[]): Promise<void> {
    if (rawPaths.length === 0) return;
    dropPreparing.value = true;
    try {
      await startDropUploadInner(rawPaths);
    } finally {
      dropPreparing.value = false;
    }
  }

  // 落点判定。Tauri 的 drag-drop 载荷带的是 **PhysicalPosition（物理像素）**
  // —— wry 在 WebView2 上把 ScreenToClient 的结果原样传出，经 tauri-runtime-wry
  // 包成 PhysicalPosition 交给前端；而 getBoundingClientRect() 返回的是
  // **CSS 像素**。DPR ≠ 1 的屏幕（125%/150%/200% 缩放）上两者不等，
  // 直接比会让整个落点区域按 DPR 缩放后偏移：150% 缩放下拖到面板左上角
  // 会被判成落在面板外，拖到窗口右下角反而命中。
  // 用 devicePixelRatio 把物理坐标换成 CSS 坐标再比。
  function hitSelf(physX: number, physY: number): boolean {
    const el = panelEl.value;
    if (!el) return false;
    // 所有标签面板都保持挂载（tab-stack.is-hidden），隐藏面板的 rect 仍在
    // 屏幕上与活动面板重叠。不看可见性的话，一次拖入会同时命中隐藏的终端
    // 面板与当前面板（双上传）。
    if (el.closest(".tab-stack.is-hidden")) return false;
    const dpr = window.devicePixelRatio || 1;
    const x = physX / dpr;
    const y = physY / dpr;
    const r = el.getBoundingClientRect();
    return x >= r.left && x <= r.right && y >= r.top && y <= r.bottom;
  }

  const dragPos = (e: { payload: { position: { x: number; y: number } } }) =>
    hitSelf(e.payload.position.x, e.payload.position.y);

  function onDragEnter(e: { payload?: { paths?: string[] } }): void {
    const paths = e.payload?.paths;
    if (!paths || paths.length === 0) return;
    fileDropActive.value = dragPos(e as never);
  }

  function onDragOver(e: { payload: { position: { x: number; y: number } } }): void {
    fileDropActive.value = dragPos(e);
  }

  function onDragLeave(): void {
    fileDropActive.value = false;
  }

  function onDrop(e: { payload: { paths?: string[]; position: { x: number; y: number } } }): void {
    fileDropActive.value = false;
    const paths = e.payload?.paths;
    if (!paths || paths.length === 0) return;
    if (!dragPos(e)) return;
    // 本地终端没有 SSH 会话，sftp_upload 无从打开子系统；本地 tab
    // 拖入文件没有意义（用户要传的是远端），直接忽略而不是报错。
    if (deps.isLocalTerminal()) return;
    // ZMODEM 会话期间终端输入被吞以保护协议流，探针的 echo 会直接打进
    // 字节流污染传输 —— 宁可拒绝本次拖拽。
    if (deps.isZmodemActive()) {
      toast("ZMODEM 传输进行中，请等待结束再拖拽上传", { type: "warning", duration: 4000 });
      return;
    }
    if (dropTransfer.value || pendingDrop.value || dropPreparing.value || autoUploadPaths.value) {
      toast("已有上传任务在进行中", { type: "warning", duration: 3000 });
      return;
    }
    void startDropUpload(paths);
  }

  function handleDroppedPaths(paths: string[]): void {
    void startDropUpload(paths);
  }

  function dispose(): void {
    // 进行中的拖拽上传随本次终端一起收场。底层 sftp_upload 仍会在 Rust 侧
    // 跑完（或随旧 SSH 会话断开而失败），它 emit 的 progress/done 已无人
    // 监听、被丢弃 —— 重连后从零开始符合用户预期，不跨会话继承半截传输。
    closeDropTransfer();
    // 挂起的冲突对话框也必须一起作废：它记录的是这一次拖入的 dest 与路径，
    // 若用户在 dispose 前最后一点击到「合并覆盖」，beginDropUpload 会拿
    // 旧 sid 发起上传，而那个会话已经不在 ssh_sessions 里。
    pendingDrop.value = null;
    // ZMODEM 自动上传同样作废：挂起的路径属于旧会话，迟到的 zmodem_start
    // 会把文件发给已断开的连接。看门狗一并停掉。
    if (rzWatchdog !== null) {
      clearTimeout(rzWatchdog);
      rzWatchdog = null;
    }
    autoUploadPaths.value = null;
    dragZmodemActive.value = false;
  }

  return {
    fileDropActive,
    dropPreparing,
    dropTransfer,
    dropTickNow,
    pendingDrop,
    capsUnavailable,
    autoUploadPaths,
    dragZmodemActive,
    panelEl,
    resolveDropConflict,
    closeDropTransfer,
    cancelTransfer,
    copyInstallHint,
    takeAutoUploadPaths,
    handleDroppedPaths,
    dragHandlers: { onDragEnter, onDragOver, onDragLeave, onDrop },
    dispose,
  };
}
