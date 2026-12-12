/// <reference types="vite/client" />

// Vite `?raw` suffix imports a file's contents as a string at build time.
// Used to bundle CHANGELOG.md into the frontend for the about/whats-new dialog.
declare module "*.md?raw" {
  const content: string;
  export default content;
}

// 单测夹具：真实 PTY 字节流（去标识后）原样读入，避免为读几个文件引入
// @types/node —— tsconfig 的 types 只声明了 vite/client。扩展名用 .pty
// 而不是 .log：仓库 .gitignore 里有 `*.log`，用 .log 夹具根本提交不上去。
declare module "*.pty?raw" {
  const content: string;
  export default content;
}

// zmodem.js ships pure CommonJS with no bundled types. Treat it as any
// — the API surface we use (Session.parse, set_sender, consume, send_offer,
// accept, send, end, abort, on, type) is exercised through ZmodemBridge.
declare module "zmodem.js" {
  const Zmodem: any;
  export default Zmodem;
}

