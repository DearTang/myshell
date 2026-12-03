// 长按拖拽把连接移动到文件夹（从旧 src-legacy/hooks/useConnectionDrag.ts 原样移植为
// Vue 组合式函数）。时序/并发护栏不可改动：
//   - 长按 600ms 才激活拖拽（Phase A），位移超过 5px 视为滚动意图并取消；
//   - 激活后切换到 Phase B（document 级监听 + elementFromPoint 命中测试），
//     依赖宿主给拖拽中的连接行设置 pointer-events:none，elementFromPoint 才能
//     穿过被拖行命中其下的 [data-folder-path] 文件夹；
//   - ESC / 失焦 / pointercancel 随时取消；落点为空或原文件夹时 no-op；
//   - isMoving 护栏防止移动请求在途时的二次 drop 双发。
import { onUnmounted, ref, type Ref } from "vue";
import type { ConnectionConfig, ConnType } from "@/api";
import { moveConnection } from "@/api";

// ── Tunables ───────────────────────────────────────────────────────────────
/** How long the user must press before drag activates. 600ms is the mobile
 * long-press standard; combined with MOVE_CANCEL_PX, a normal click or
 * double-click can never trigger a drag. */
const LONG_PRESS_MS = 600;
/** Pointer displacement beyond which a pending long-press is cancelled
 * (treated as a scroll/pan intent rather than a hold). */
const MOVE_CANCEL_PX = 5;

// ── Types ───────────────────────────────────────────────────────────────────
export interface DragState {
  connId: string;
  connName: string;
  /** Folder the connection currently lives in ("/" = root). Used to no-op a
   * drop onto the connection's own current folder. */
  connGroupPath: string;
  /** Folder under the cursor right now (null = over empty area / no folder). */
  hoverFolderPath: string | null;
  /** Viewport coordinates for the floating drag preview. */
  pointerX: number;
  pointerY: number;
  /** Connection type used to render the preview icon. */
  connType: ConnType;
}

export interface UseConnectionDragOptions {
  /** Called after a successful move so the host can auto-expand the target
   * folder and refresh the connection tree. */
  onMoved: (targetFolderPath: string) => void | Promise<void>;
  /** Called when moveConnection rejects, so the host can surface an error. */
  onMoveError: (connId: string, err: unknown) => void;
}

export interface UseConnectionDrag {
  /** null when idle. Non-null while a drag is active — the host should switch
   * to a compact "folders only" drop-target view. */
  dragState: Ref<DragState | null>;
  /** Attach to a ConnRow's pointerdown. Returns early for non-primary
   * buttons or while a drag/move is already in flight. */
  beginDrag: (conn: ConnectionConfig, e: PointerEvent, holdMs?: number) => void;
  /** Shared by pointer drag and the keyboard move dialog. */
  moveToFolder: (connId: string, targetFolderPath: string) => Promise<void>;
  /** True while either drag-drop or the keyboard move request is in flight. */
  moveInFlight: Ref<boolean>;
}

// ── Composable ──────────────────────────────────────────────────────────────
export function useConnectionDrag({ onMoved, onMoveError }: UseConnectionDragOptions): UseConnectionDrag {
  const dragState = ref<DragState | null>(null);
  const moveInFlight = ref(false);

  // 回调经 useConnectionDrag(options) 一次性传入，闭包直接引用即等价于旧版的
  // onMovedRef/onMoveErrorRef 镜像（Vue 里没有 re-render 重绑问题）。

  // A drag is active from pointerdown until drop/cancel, even during the
  // 600ms pre-activation window — blocks a second pointerdown from stacking.
  let active = false;
  // Guards a move already in flight so a rapid second drop can't double-fire.
  let isMoving = false;
  // Hoisted so `onUnmounted` can reach the Phase-B teardown. The listeners it
  // installs live in closures only reachable from inside `activate()`'s body,
  // so without this the component could not remove them — and an orphaned
  // `onUpB` would keep firing `moveConnection` on the next pointerup anywhere
  // in the window, long after the drag UI and the component were gone.
  let detachB: (() => void) | null = null;
  // Phase A listeners also need unmount teardown during the 600ms hold.
  let detachA: (() => void) | null = null;
  let disposed = false;

  async function moveToFolder(connId: string, targetFolderPath: string): Promise<void> {
    if (active || isMoving || disposed || !targetFolderPath) {
      throw new Error("当前无法移动连接");
    }
    isMoving = true;
    moveInFlight.value = true;
    try {
      await moveConnection(connId, targetFolderPath);
      await onMoved(targetFolderPath);
    } catch (err) {
      onMoveError(connId, err);
      throw err;
    } finally {
      isMoving = false;
      moveInFlight.value = false;
    }
  }

  function beginDrag(conn: ConnectionConfig, e: PointerEvent, holdMs = LONG_PRESS_MS): void {
    // Only primary button; ignore right/middle/synthetic.
    if (e.button !== 0) return;
    // Never start a new drag while one is active or a move is in flight.
    if (active || isMoving || disposed) return;

    const el = e.currentTarget as HTMLElement;
    const pointerId = e.pointerId;
    const startX = e.clientX;
    const startY = e.clientY;
    const connGroupPath = conn.group_path || "/";
    // `dragActivated` flips true when the timer fires (Phase A → Phase B).
    // cleanupA uses it to know whether it still owns pointer capture.
    let dragActivated = false;
    // Declared with `let` so cleanupA's timer branch can null it.
    let timerId: number | null = null;

    active = true;

    try {
      el.setPointerCapture(pointerId);
    } catch {
      // setPointerCapture throws if the element is detached mid-press; the
      // element-level listeners below are still attached and will still fire.
    }

    // ── Phase A: long-press detection (listeners on the captured element) ──
    const cleanupA = (): void => {
      if (timerId !== null) {
        window.clearTimeout(timerId);
        timerId = null;
      }
      el.removeEventListener("pointermove", onMoveA);
      el.removeEventListener("pointerup", onUpA);
      el.removeEventListener("pointercancel", onCancelA);
      window.removeEventListener("blur", onBlurA);
      document.removeEventListener("keydown", onKeyA);
      // Release capture only while still in Phase A; once activate() has
      // handed off to Phase B it releases capture itself.
      if (!dragActivated && el.hasPointerCapture(pointerId)) {
        try {
          el.releasePointerCapture(pointerId);
        } catch {
          /* ignore */
        }
      }
      detachA = null;
      active = false;
    };
    detachA = cleanupA;
    const onMoveA = (ev: PointerEvent): void => {
      if (dragActivated || ev.pointerId !== pointerId) return;
      // 拖动手柄按下即进入拖动；整行仍用位移阈值区分长按与滚动。
      if (holdMs === 0 || Math.hypot(ev.clientX - startX, ev.clientY - startY) > MOVE_CANCEL_PX) {
        activate();
        onMoveB(ev);
      }
    };
    const onUpA = (ev: PointerEvent): void => {
      if (ev.pointerId === pointerId) cleanupA();
    };
    const onCancelA = (ev: PointerEvent): void => {
      if (ev.pointerId === pointerId) cleanupA();
    };
    const onBlurA = (): void => cleanupA();
    const onKeyA = (ke: KeyboardEvent): void => {
      if (ke.key === "Escape") cleanupA();
    };

    // ── Phase B: dragging (listeners on document for hit-testing) ──────────
    let onMoveB: (ev: PointerEvent) => void;

    const activate = (): void => {
      dragActivated = true;
      // Tear down Phase A listeners + release element capture so document
      // receives the stream of pointer events.
      cleanupA();
      try {
        if (el.hasPointerCapture(pointerId)) el.releasePointerCapture(pointerId);
      } catch {
        /* ignore */
      }
      active = true;
      // cleanupA 已把 active 置回 false；Phase B 重新接管这段生命周期。
      // Body affordances: grab cursor + suppress text selection while held.
      const prevCursor = document.body.style.cursor;
      const prevUserSelect = document.body.style.userSelect;
      document.body.style.cursor = "grabbing";
      document.body.style.userSelect = "none";

      dragState.value = {
        connId: conn.id,
        connName: conn.name,
        connGroupPath,
        hoverFolderPath: null,
        pointerX: e.clientX,
        pointerY: e.clientY,
        connType: conn.conn_type || "ssh",
      };

      const hitTestFolderPath = (ev: PointerEvent): string | null => {
        // pointerEvents:none on the dragged ConnRow (set by the host) ensures
        // elementFromPoint returns the folder beneath, not the dragged row.
        const hit = document.elementFromPoint(ev.clientX, ev.clientY);
        const folder =
          hit && typeof hit.closest === "function"
            ? hit.closest<HTMLElement>("[data-folder-path]")
            : null;
        return folder?.getAttribute("data-folder-path") ?? null;
      };

      onMoveB = (ev: PointerEvent): void => {
        if (ev.pointerId !== pointerId) return;
        const path = hitTestFolderPath(ev);
        // Update preview coordinates on every move; only replace hover state
        // when the target changes (avoids rebuilding the whole folder list).
        const s = dragState.value;
        if (!s) return;
        if (s.hoverFolderPath !== path) {
          dragState.value = { ...s, hoverFolderPath: path, pointerX: ev.clientX, pointerY: ev.clientY };
        } else {
          s.pointerX = ev.clientX;
          s.pointerY = ev.clientY;
        }
      };

      const detachActive = (): void => {
        document.removeEventListener("pointermove", onMoveB, true);
        document.removeEventListener("pointerup", onUpB, true);
        document.removeEventListener("pointercancel", onCancelB, true);
        document.removeEventListener("keydown", onKeyB);
        window.removeEventListener("blur", onBlurB);
        document.body.style.cursor = prevCursor;
        document.body.style.userSelect = prevUserSelect;
        dragState.value = null;
        active = false;
        detachB = null;
      };

      const onCancelB = (ev: PointerEvent): void => {
        if (ev.pointerId === pointerId) detachActive();
      };
      const onBlurB = (): void => detachActive();
      const onKeyB = (ke: KeyboardEvent): void => {
        if (ke.key === "Escape") detachActive();
      };

      const onUpB = async (ev: PointerEvent): Promise<void> => {
        if (ev.pointerId !== pointerId) return;
        // folders-only 视图在 pointerup 时会被 DOM 复用/替换；先取落点再卸载监听。
        const targetPath = dragState.value?.hoverFolderPath ?? hitTestFolderPath(ev);
        detachActive();
        // Empty area or the connection's own current folder → no-op.
        if (!targetPath || targetPath === "/" || targetPath === connGroupPath) return;
        await moveToFolder(conn.id, targetPath).catch(() => {});
      };

      document.addEventListener("pointermove", onMoveB, true);
      document.addEventListener("pointerup", onUpB, true);
      document.addEventListener("pointercancel", onCancelB, true);
      document.addEventListener("keydown", onKeyB);
      window.addEventListener("blur", onBlurB);
      // Publish the teardown so `onUnmounted` can run it.
      detachB = detachActive;
    };

    el.addEventListener("pointermove", onMoveA);
    el.addEventListener("pointerup", onUpA);
    el.addEventListener("pointercancel", onCancelA);
    window.addEventListener("blur", onBlurA);
    document.addEventListener("keydown", onKeyA);

    timerId = window.setTimeout(activate, holdMs);
  }

  // Unmounting mid-drag (e.g. the tree reload swapped the ConnRow) must tear
  // the Phase-B listeners down. The old comment admitted they leaked "acceptable
  // for v1" — but the consequence was worse than a style leak: the orphaned
  // `onUpB` stayed bound to `document` and would still call `moveConnection`
  // on the next pointerup anywhere in the window, and `onMoveB` kept running
  // `elementFromPoint` on every pointermove, with `document.body` left in its
  // drag styling.
  onUnmounted(() => {
    disposed = true;
    detachA?.();
    detachB?.();
    dragState.value = null;
    active = false;
  });

  return { dragState, beginDrag, moveToFolder, moveInFlight };
}
