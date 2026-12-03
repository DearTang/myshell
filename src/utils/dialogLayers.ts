/** myui 的 MyDialog 经 Teleport 挂到 body；命令式对话框另带 .my-overlay-host。
 *  焦点进入上层对话框后，下层自定义浮层必须让出 Escape。 */
export function isFocusInOverlayDialog(target: EventTarget | null = document.activeElement): boolean {
  return target instanceof Element && target.closest(".my-dialog, .my-overlay-host") !== null;
}
