const { app, BrowserWindow, protocol, session, net } = require('electron');
const { realpath } = require('node:fs/promises');
const path = require('node:path');
const os = require('node:os');
const { pathToFileURL } = require('node:url');
const { Worker } = require('node:worker_threads');

app.setPath('userData', path.join(os.tmpdir(), 'SmoothWallpaperRenderer'));
app.enableSandbox();
const scale = Number(process.env.SMOOTH_WALL_SCALE) || 1;
if (scale >= 1) app.commandLine.appendSwitch('force-device-scale-factor', String(scale));
const width = Math.max(1, Math.round((Number(process.env.SMOOTH_WALL_WIDTH) || 1280) / scale));
const height = Math.max(1, Math.round((Number(process.env.SMOOTH_WALL_HEIGHT) || 720) / scale));
const overrides = {};
if (process.env.SMOOTH_WALL_QUALITY) overrides.quality = { value: process.env.SMOOTH_WALL_QUALITY };
if (process.env.SMOOTH_WALL_FPS !== undefined) overrides.fps = { value: Number(process.env.SMOOTH_WALL_FPS) };
app.commandLine.appendSwitch('force-webrtc-ip-handling-policy', 'disable_non_proxied_udp');
protocol.registerSchemesAsPrivileged([{ scheme: 'wall', privileges: { standard: true, secure: true, supportFetchAPI: true, stream: true } }]);
let window;
let paused = false;
let stopping = false;
function pause(value) {
  paused = value;
  if (window?.webContents.debugger.isAttached()) {
    window.webContents.debugger.sendCommand('Page.setWebLifecycleState', { state: paused ? 'frozen' : 'active' }).catch(() => app.exit(1));
  }
}
const parentPid = Number(process.env.SMOOTH_WALL_PARENT);
if (parentPid) setInterval(() => { try { process.kill(parentPid, 0); } catch { app.exit(0); } }, 2000);
// Electron's stdin stream sees EOF at once on Windows; a worker does raw reads from fd 0.
const reader = new Worker(`
const fs = require('node:fs');
const send = require('node:worker_threads').parentPort.postMessage.bind(require('node:worker_threads').parentPort);
const buf = Buffer.alloc(1024);
let carry = '';
for (;;) {
  let n;
  try { n = fs.readSync(0, buf, 0, buf.length, null); } catch { break; }
  if (!n) break;
  carry += buf.toString('utf8', 0, n);
  let i;
  while ((i = carry.indexOf('\\n')) >= 0) {
    send(carry.slice(0, i).replace(/\\r$/, ''));
    carry = carry.slice(i + 1);
  }
}
send(null);
`, { eval: true });
reader.on('message', line => {
  if (line === null) { stopping = true; app.quit(); }
  else if (line === 'show') window?.showInactive();
  else pause(line === 'pause');
});
reader.on('error', () => app.exit(1));
reader.on('exit', () => app.quit());

app.whenReady().then(async () => {
  const entry = await realpath(process.argv.at(-1));
  const root = path.dirname(entry);
  const isolated = session.fromPartition('wallpaper');
  isolated.setPermissionRequestHandler((_wc, _permission, done) => done(false));
  isolated.setPermissionCheckHandler(() => false);
  isolated.on('will-download', event => event.preventDefault());
  isolated.webRequest.onBeforeRequest((request, done) => done({ cancel: !/^(wall:\/\/project\/|blob:wall:|data:)/.test(request.url) }));
  isolated.protocol.handle('wall', async request => {
    const url = new URL(request.url);
    if (url.host !== 'project') return new Response(null, { status: 403 });
    try {
      const file = await realpath(path.resolve(root, '.' + decodeURIComponent(url.pathname)));
      const rel = path.relative(root, file);
      if (rel.startsWith('..') || path.isAbsolute(rel)) return new Response(null, { status: 403 });
      const result = await net.fetch(pathToFileURL(file).href, { bypassCustomProtocolHandlers: true });
      const headers = new Headers(result.headers);
      headers.set('Content-Security-Policy', "default-src 'self' data: blob:; script-src 'self' 'unsafe-inline' 'wasm-unsafe-eval' blob:; style-src 'self' 'unsafe-inline'; connect-src 'self'; frame-src 'none'; object-src 'none'; form-action 'none'; base-uri 'none'");
      return new Response(result.body, { headers, status: result.status });
    } catch { return new Response(null, { status: 404 }); }
  });
  window = new BrowserWindow({ width, height, show: false, frame: false, focusable: false, skipTaskbar: true, transparent: true, backgroundColor: '#00000000', webPreferences: { session: isolated, sandbox: true, nodeIntegration: false, contextIsolation: true, backgroundThrottling: false } });
  window.setIgnoreMouseEvents(true);
  window.webContents.setAudioMuted(true);
  window.webContents.setWindowOpenHandler(() => ({ action: 'deny' }));
  window.webContents.on('will-navigate', event => event.preventDefault());
  window.webContents.on('render-process-gone', () => app.exit(1));
  window.on('closed', () => app.exit(stopping ? 0 : 1));
  await window.loadURL('wall://project/' + encodeURIComponent(path.basename(entry)));
  if (Object.keys(overrides).length) {
    const script = `(() => { const l = window.wallpaperPropertyListener; if (l && typeof l.applyUserProperties === 'function') { l.applyUserProperties(${JSON.stringify(overrides)}); return true; } return false; })()`;
    await window.webContents.executeJavaScript(script).catch(() => {});
  }
  window.webContents.debugger.attach();
  pause(paused);
  const handle = window.getNativeWindowHandle();
  process.stdout.write('WINDOW ' + (handle.length >= 8 ? handle.readBigUInt64LE() : handle.readUInt32LE()) + '\n');
}).catch(error => { console.error(error); app.exit(1); });
