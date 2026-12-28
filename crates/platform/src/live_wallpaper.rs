//! Native desktop wallpaper: hardware-accelerated video with Windows Media Foundation and static
//! images composited with WIC/GDI.
//!
//! ## Desktop integration & limitations
//! To draw behind desktop icons without replacing Explorer or breaking icon interaction,
//! this module isolates the standard Windows shell layering technique:
//! 1. Finds `Progman` and sends `0x052C` via `SendMessageTimeoutW` (1 s timeout) so Explorer
//!    prepares its background desktop layer.
//! 2. Handles both shell layouts:
//!    - Windows 11 24H2 / 25H2+: `SHELLDLL_DefView` and `WorkerW` are sibling children inside
//!      `Progman`. Parenting our host directly under `Progman` immediately behind
//!      `SHELLDLL_DefView` keeps it behind desktop icons and above the static wallpaper layer.
//!    - Classic Windows 10 / 11 22H2–23H2: top-level `WorkerW` sibling right after the
//!      top-level window containing `SHELLDLL_DefView`.
//! 3. Spawns only a single borderless child window (`WS_CHILD | WS_CLIPSIBLINGS |
//!    WS_CLIPCHILDREN`) with `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`. On stop or exit, the Media
//!    Engine is shut down cleanly, only our child window is destroyed, and the desktop is
//!    refreshed; Explorer windows are never destroyed or mutated.
//!
//! Diagnostics are appended to `live_wallpaper.log` inside Smooth's data directory.
// Video backend adapted from ahannan5293-create/smooth, upstream PR #512 (GPL-3.0-only).
use crate::image::Pixels;
use crate::Post;
use smooth_core::wallpaper::{cover_source_pixels, cover_source_rect, file_url, is_image_path, is_video_path, media_error_label};
use std::io::Write;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_LIVE_CMD: u32 = WM_APP + 17;
const WM_LIVE_EVENT: u32 = WM_APP + 18;
const WM_LIVE_RESIZE: u32 = WM_APP + 19;
const HOST_CLASS: PCWSTR = w!("SmoothLiveWallpaper");
const IMAGE_HOST_CLASS: PCWSTR = w!("SmoothImageWallpaper");
const LOG_MAX_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug)]
pub enum Cmd {
    Load { path: String, muted: bool, paused: bool },
    SetPaused(bool),
    SetMuted(bool),
    Resize,
    Stop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Ready,
    Playing,
    Paused,
    Error(String),
    Stopped,
}

#[derive(Clone, Debug)]
enum InternalEvent {
    LoadedMetadata,
    CanPlay,
    FirstFrameReady,
    FormatChange,
    Playing,
    Pause,
    Ended,
    Error(u16, i32),
}

/// Append a timestamped line to `live_wallpaper.log` inside Smooth's data dir.
pub fn log(msg: &str) {
    let ts = crate::util::local_now();
    let line = format!("[{ts}] {msg}\n");
    if std::env::var_os("SMOOTH_LIVE_LOG").is_some() {
        eprint!("{line}");
    }
    let dir = crate::util::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("live_wallpaper.log");
    let truncate = path.metadata().is_ok_and(|m| m.len() > LOG_MAX_BYTES);
    let opened = std::fs::OpenOptions::new().create(true).write(true).append(!truncate).truncate(truncate).open(path);
    if let Ok(mut f) = opened {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Handle to the live wallpaper playback thread. Dropping it stops playback cleanly.
pub struct Controller {
    tx: Sender<Cmd>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl Controller {
    pub fn start(monitor: crate::util::Monitor, post: Post<Event>) -> Controller {
        let (tx, rx) = channel::<Cmd>();
        let (tid_tx, tid_rx) = channel::<u32>();
        let thread = std::thread::Builder::new().name("live-wallpaper".into()).spawn(move || run_worker(rx, tid_tx, monitor, post)).ok();
        let thread_id = tid_rx.recv().unwrap_or(0);
        log(&format!("controller started (thread_id={thread_id})"));
        Controller { tx, thread_id, thread }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_LIVE_CMD, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn stop(&mut self) {
        self.send(Cmd::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.stop();
    }
}

type EventQueue = Arc<Mutex<Vec<InternalEvent>>>;

fn push_internal(queue: &EventQueue, thread_id: u32, ev: InternalEvent) {
    if let Ok(mut q) = queue.lock() {
        q.push(ev);
    }
    if thread_id != 0 {
        unsafe {
            let _ = PostThreadMessageW(thread_id, WM_LIVE_EVENT, WPARAM(0), LPARAM(0));
        }
    }
}

#[implement(IMFMediaEngineNotify)]
struct EngineNotify {
    queue: EventQueue,
    thread_id: u32,
}

impl IMFMediaEngineNotify_Impl for EngineNotify_Impl {
    fn EventNotify(&self, event: u32, param1: usize, param2: u32) -> Result<()> {
        let ev = MF_MEDIA_ENGINE_EVENT(event as i32);
        let mapped = match ev {
            MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA => Some(InternalEvent::LoadedMetadata),
            MF_MEDIA_ENGINE_EVENT_CANPLAY => Some(InternalEvent::CanPlay),
            MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY => Some(InternalEvent::FirstFrameReady),
            MF_MEDIA_ENGINE_EVENT_FORMATCHANGE => Some(InternalEvent::FormatChange),
            MF_MEDIA_ENGINE_EVENT_PLAYING => Some(InternalEvent::Playing),
            MF_MEDIA_ENGINE_EVENT_PAUSE => Some(InternalEvent::Pause),
            MF_MEDIA_ENGINE_EVENT_ENDED => Some(InternalEvent::Ended),
            MF_MEDIA_ENGINE_EVENT_ERROR => Some(InternalEvent::Error(param1 as u16, param2 as i32)),
            MF_MEDIA_ENGINE_EVENT_LOADSTART | MF_MEDIA_ENGINE_EVENT_WAITING | MF_MEDIA_ENGINE_EVENT_STALLED | MF_MEDIA_ENGINE_EVENT_ABORT | MF_MEDIA_ENGINE_EVENT_SEEKED => {
                log(&format!("mf event: {ev:?} param1={param1} param2=0x{param2:08X}"));
                None
            }
            _ => None,
        };
        if let Some(m) = mapped {
            push_internal(&self.queue, self.thread_id, m);
        }
        Ok(())
    }
}

struct DesktopLayer {
    parent: HWND,
    behind: Option<HWND>,
    mode: &'static str,
}

fn win_class(h: HWND) -> String {
    let mut b = [0u16; 128];
    let n = unsafe { GetClassNameW(h, &mut b) };
    String::from_utf16_lossy(&b[..n.max(0) as usize])
}

fn win_rect(h: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(h, &mut r);
    }
    r
}

/// Find the safe desktop parent window behind icons, supporting both classic
/// `WorkerW` sibling layout and Windows 11 24H2/25H2+ `Progman` child layering.
fn find_desktop_layer() -> Option<DesktopLayer> {
    unsafe {
        let progman = match FindWindowW(w!("Progman"), None) {
            Ok(h) if !h.is_invalid() => h,
            Ok(_) => {
                log("find_desktop_layer: Progman handle invalid");
                return None;
            }
            Err(e) => {
                log(&format!("find_desktop_layer: FindWindowW(Progman) failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
                return None;
            }
        };
        let mut res = 0usize;
        let sent = SendMessageTimeoutW(progman, 0x052C, WPARAM(0xD), LPARAM(0x1), SMTO_NORMAL, 1000, Some(&mut res));
        let pr = win_rect(progman);
        log(&format!("Progman=0x{:X} rect=({},{},{},{}) 0x052C sent={} res={res}", progman.0 as usize, pr.left, pr.top, pr.right, pr.bottom, sent.0));

        struct Search {
            defview_parent: HWND,
            sibling_worker: HWND,
        }
        unsafe extern "system" fn enum_top(h: HWND, l: LPARAM) -> BOOL {
            unsafe {
                let s = &mut *(l.0 as *mut Search);
                let cls = win_class(h);
                if cls == "Progman" || cls == "WorkerW" {
                    let r = win_rect(h);
                    let vis = IsWindowVisible(h).as_bool();
                    let dv = FindWindowExW(Some(h), None, w!("SHELLDLL_DefView"), None).unwrap_or_default();
                    log(&format!("  top {cls}=0x{:X} vis={vis} rect=({},{},{},{}) defview=0x{:X}", h.0 as usize, r.left, r.top, r.right, r.bottom, dv.0 as usize));
                    if !dv.is_invalid() {
                        s.defview_parent = h;
                        if let Ok(next_w) = FindWindowExW(None, Some(h), w!("WorkerW"), None) {
                            if !next_w.is_invalid() {
                                s.sibling_worker = next_w;
                            }
                        }
                    }
                }
                true.into()
            }
        }
        let mut search = Search { defview_parent: HWND::default(), sibling_worker: HWND::default() };
        let _ = EnumWindows(Some(enum_top), LPARAM(&mut search as *mut _ as isize));

        // Inspect Progman children (Windows 11 24H2 / 25H2 / 26300 layered desktop).
        let defview_in_progman = FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), None).unwrap_or_default();
        let child_worker = FindWindowExW(Some(progman), None, w!("WorkerW"), None).unwrap_or_default();
        log(&format!(
            "  progman children: defview=0x{:X} child_worker=0x{:X} | classic defview_parent=0x{:X} sibling_worker=0x{:X}",
            defview_in_progman.0 as usize, child_worker.0 as usize, search.defview_parent.0 as usize, search.sibling_worker.0 as usize
        ));

        // Windows 11 24H2+: SHELLDLL_DefView sits directly inside Progman above the static WorkerW.
        // Parenting directly under Progman right behind SHELLDLL_DefView places video behind icons
        // and cleanly above the static wallpaper layer.
        if !defview_in_progman.is_invalid() && !child_worker.is_invalid() {
            log("find_desktop_layer: selected Win11-24H2+ Progman child behind SHELLDLL_DefView");
            return Some(DesktopLayer { parent: progman, behind: Some(defview_in_progman), mode: "progman-behind-defview" });
        }

        // Classic Windows 10 / 11 22H2–23H2: top-level sibling WorkerW right after DefView's parent.
        if !search.sibling_worker.is_invalid() && IsWindowVisible(search.sibling_worker).as_bool() {
            log(&format!("find_desktop_layer: selected classic sibling WorkerW=0x{:X}", search.sibling_worker.0 as usize));
            return Some(DesktopLayer { parent: search.sibling_worker, behind: None, mode: "classic-sibling-workerw" });
        }

        if !defview_in_progman.is_invalid() {
            log("find_desktop_layer: selected Progman behind SHELLDLL_DefView (no child WorkerW)");
            return Some(DesktopLayer { parent: progman, behind: Some(defview_in_progman), mode: "progman-behind-defview-only" });
        }

        if !child_worker.is_invalid() {
            log(&format!("find_desktop_layer: selected Progman child WorkerW=0x{:X}", child_worker.0 as usize));
            return Some(DesktopLayer { parent: child_worker, behind: None, mode: "progman-child-workerw" });
        }

        None
    }
}

unsafe extern "system" fn host_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match m {
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(h, &mut ps);
                let _ = EndPaint(h, &ps);
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                let tid = GetWindowLongPtrW(h, GWLP_USERDATA) as u32;
                if tid != 0 {
                    let _ = PostThreadMessageW(tid, WM_LIVE_RESIZE, WPARAM(0), LPARAM(0));
                }
                DefWindowProcW(h, m, w, l)
            }
            _ => DefWindowProcW(h, m, w, l),
        }
    }
}

fn create_host_window_with(layer: &DesktopLayer, user: isize, monitor: &crate::util::Monitor, class: PCWSTR, proc: WNDPROC) -> Option<HWND> {
    unsafe {
        let hi = GetModuleHandleW(None).ok()?;
        let wc =
            WNDCLASSW { style: CS_HREDRAW | CS_VREDRAW, lpfnWndProc: proc, hInstance: hi.into(), lpszClassName: class, hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0), ..Default::default() };
        let _ = RegisterClassW(&wc);

        let (vx, vy, vw, vh) = (monitor.x, monitor.y, monitor.w, monitor.h);
        let mut origin = POINT { x: vx, y: vy };
        let _ = ScreenToClient(layer.parent, &mut origin);
        let h = match CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            class,
            w!(""),
            WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
            origin.x,
            origin.y,
            vw,
            vh,
            Some(layer.parent),
            None,
            Some(hi.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                log(&format!("create_host_window failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
                return None;
            }
        };
        SetWindowLongPtrW(h, GWLP_USERDATA, user);
        let z = layer.behind.unwrap_or(HWND_BOTTOM);
        let _ = SetWindowPos(h, Some(z), origin.x, origin.y, vw, vh, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        let _ = UpdateWindow(h);
        let wr = win_rect(h);
        log(&format!(
            "host window created: hwnd=0x{:X} parent=0x{:X} ({}) z_after=0x{:X} rect=({},{},{},{}) client_origin=({},{}) size={}x{}",
            h.0 as usize, layer.parent.0 as usize, layer.mode, z.0 as usize, wr.left, wr.top, wr.right, wr.bottom, origin.x, origin.y, vw, vh
        ));
        Some(h)
    }
}

fn create_host_window(layer: &DesktopLayer, worker_tid: u32, monitor: &crate::util::Monitor) -> Option<HWND> {
    create_host_window_with(layer, worker_tid as isize, monitor, HOST_CLASS, Some(host_proc))
}

struct ImagePaint {
    tid: u32,
    pixels: Pixels,
}

unsafe extern "system" fn image_host_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match m {
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(h, &mut ps);
                let p = GetWindowLongPtrW(h, GWLP_USERDATA) as *const ImagePaint;
                let mut painted = 0;
                if !p.is_null() {
                    let src = &(*p).pixels;
                    let mut rc = RECT::default();
                    let _ = GetClientRect(h, &mut rc);
                    let (dw, dh) = ((rc.right - rc.left).max(1), (rc.bottom - rc.top).max(1));
                    let (sx, sy, sw, sh) = cover_source_pixels(src.w, src.h, dw, dh);
                    if sw > 0 && sh > 0 {
                        let bmi = BITMAPINFO {
                            bmiHeader: BITMAPINFOHEADER {
                                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                                biWidth: src.w as i32,
                                biHeight: -(src.h as i32),
                                biPlanes: 1,
                                biBitCount: 32,
                                ..Default::default()
                            },
                            ..Default::default()
                        };
                        painted = StretchDIBits(dc, 0, 0, dw, dh, sx, sy, sw, sh, Some(src.bgra.as_ptr() as _), &bmi, DIB_RGB_COLORS, SRCCOPY);
                    }
                }
                log(&format!("image paint: ptr=0x{:X} dc=0x{:X} painted={painted}", p as usize, dc.0 as usize));
                let _ = EndPaint(h, &ps);
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                let p = GetWindowLongPtrW(h, GWLP_USERDATA) as *const ImagePaint;
                if !p.is_null() {
                    let tid = (*p).tid;
                    if tid != 0 {
                        let _ = PostThreadMessageW(tid, WM_LIVE_RESIZE, WPARAM(0), LPARAM(0));
                    }
                }
                DefWindowProcW(h, m, w, l)
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(h, GWLP_USERDATA, 0);
                DefWindowProcW(h, m, w, l)
            }
            _ => DefWindowProcW(h, m, w, l),
        }
    }
}

/// A still picture on the desktop, presented through DirectComposition.
///
/// Windows 11 draws the desktop wallpaper inside DWM's own composition, so a host window
/// that paints itself with GDI sits under it: measured on 24H2, the window is in the right
/// z-order and holds the picture, yet the wallpaper is what is seen. A composition
/// swapchain on the same host window is composited the way the media engine composites
/// the video.
struct PicComp {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swapchain: IDXGISwapChain1,
    dcomp: IDCompositionDevice,
    target: IDCompositionTarget,
    visual: IDCompositionVisual,
    size: (u32, u32),
}

impl PicComp {
    fn create(host: HWND, pixels: &Pixels, w: u32, h: u32) -> Result<Self> {
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context))?;
            let device = device.ok_or_else(|| Error::from(E_FAIL))?;
            let context = context.ok_or_else(|| Error::from(E_FAIL))?;
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w,
                Height: h,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: 0,
            };
            let swapchain: IDXGISwapChain1 = factory.CreateSwapChainForComposition(&device, &desc, None)?;
            let dxgi: IDXGIDevice = device.cast()?;
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            let target: IDCompositionTarget = dcomp.CreateTargetForHwnd(host, true)?;
            let visual: IDCompositionVisual = dcomp.CreateVisual()?;
            let comp = Self { device, context, swapchain, dcomp, target, visual, size: (w, h) };
            comp.draw(pixels)?;
            comp.visual.SetContent(&comp.swapchain)?;
            comp.target.SetRoot(&comp.visual)?;
            comp.dcomp.Commit()?;
            Ok(comp)
        }
    }

    fn draw(&self, pixels: &Pixels) -> Result<()> {
        unsafe {
            let (w, h) = self.size;
            let frame = crate::wallpaper::crop(pixels, w, h);
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let data = D3D11_SUBRESOURCE_DATA { pSysMem: frame.bgra.as_ptr() as *const _, SysMemPitch: w * 4, SysMemSlicePitch: 0 };
            let mut tex: Option<ID3D11Texture2D> = None;
            self.device.CreateTexture2D(&desc, Some(&data), Some(&mut tex))?;
            let tex = tex.ok_or_else(|| Error::from(E_FAIL))?;
            let back: ID3D11Texture2D = self.swapchain.GetBuffer(0)?;
            self.context.CopyResource(&back, &tex);
            self.swapchain.Present(0, DXGI_PRESENT(0)).ok()?;
            Ok(())
        }
    }

    fn resize(&mut self, pixels: &Pixels, w: u32, h: u32) -> Result<()> {
        unsafe {
            if self.size == (w, h) {
                return Ok(());
            }
            self.swapchain.ResizeBuffers(2, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0))?;
            self.size = (w, h);
            self.draw(pixels)
        }
    }
}

impl Drop for PicComp {
    fn drop(&mut self) {
        unsafe {
            let _ = self.visual.SetContent(None::<&IUnknown>);
            let _ = self.target.SetRoot(None::<&IDCompositionVisual>);
            let _ = self.dcomp.Commit();
        }
    }
}

struct ImageWall {
    monitor: crate::util::Monitor,
    layer: DesktopLayer,
    host: HWND,
    _paint: Box<ImagePaint>,
    comp: Option<PicComp>,
}

impl ImageWall {
    fn open(monitor: crate::util::Monitor, tid: u32, path: &str) -> Result<Self> {
        log(&format!("ImageWall::open START: path={} monitor={}", path, monitor.name));
        match find_desktop_layer() {
            Some(layer) => {
                log(&format!("ImageWall::open: desktop layer found mode={}", layer.mode));
                let max = monitor.w.max(monitor.h).max(1) as u32 * 2;
                log(&format!("ImageWall::open: will decode {}px long side max, monitor {}x{}", max, monitor.w, monitor.h));
                match crate::image::load(path, max) {
                    Ok(pixels) => {
                        log(&format!("ImageWall::open: decoded OK {}x{} bgra_len={}", pixels.w, pixels.h, pixels.bgra.len()));
                        let paint = Box::new(ImagePaint { tid, pixels });
                        log(&format!("ImageWall::open: creating host window"));
                        match create_host_window_with(&layer, &*paint as *const ImagePaint as isize, &monitor, IMAGE_HOST_CLASS, Some(image_host_proc)) {
                            Some(host) => {
                                log(&format!("ImageWall::open: host created hwnd=0x{:X}", host.0 as usize));
                                let comp = match PicComp::create(host, &paint.pixels, monitor.w.max(1) as u32, monitor.h.max(1) as u32) {
                                    Ok(c) => {
                                        log("image wallpaper: presented with DirectComposition");
                                        Some(c)
                                    }
                                    Err(e) => {
                                        log(&format!("image wallpaper: DirectComposition failed ({}), painting with GDI instead", e.message()));
                                        None
                                    }
                                };
                                log(&format!("image wallpaper loaded: path={} size={}x{}", path, paint.pixels.w, paint.pixels.h));
                                Ok(Self { monitor, layer, host, _paint: paint, comp })
                            }
                            None => {
                                log(&format!("ImageWall::open FAIL: create_host_window_with returned null path={}", path));
                                Err(Error::from_hresult(E_FAIL))
                            }
                        }
                    }
                    Err(_) => {
                        log(&format!("ImageWall::open FAIL: image::load failed path={} wic_decode_error", path));
                        Err(Error::from_hresult(E_FAIL))
                    }
                }
            }
            None => {
                log(&format!("ImageWall::open FAIL: find_desktop_layer returned None path={}", path));
                Err(Error::from_hresult(E_FAIL))
            }
        }
    }

    fn resize(&mut self) {
        let m = &self.monitor;
        let (vx, vy, vw, vh) = (m.x, m.y, m.w, m.h);
        unsafe {
            let mut origin = POINT { x: vx, y: vy };
            let _ = ScreenToClient(self.layer.parent, &mut origin);
            let z = self.layer.behind.unwrap_or(HWND_BOTTOM);
            let _ = SetWindowPos(self.host, Some(z), origin.x, origin.y, vw, vh, SWP_NOACTIVATE);
            match self.comp.as_mut() {
                Some(c) => {
                    if let Err(e) = c.resize(&self._paint.pixels, vw.max(1) as u32, vh.max(1) as u32) {
                        log(&format!("image wallpaper resize failed: {}", e.message()));
                    }
                }
                None => {
                    let _ = InvalidateRect(Some(self.host), None, true);
                    let _ = UpdateWindow(self.host);
                }
            }
        }
    }
}

impl Drop for ImageWall {
    fn drop(&mut self) {
        log("image wallpaper stopping: destroying host window");
        self.comp = None;
        unsafe {
            let _ = DestroyWindow(self.host);
            let _ = InvalidateRect(Some(self.layer.parent), None, true);
        }
    }
}

fn create_media_engine(host: HWND, queue: EventQueue, thread_id: u32) -> Result<(IMFMediaEngine, Option<ID3D11Device>, bool)> {
    unsafe {
        let factory: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER).inspect_err(|e| {
            log(&format!("CoCreateInstance(IMFMediaEngineClassFactory) failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
        })?;

        let notify: IMFMediaEngineNotify = EngineNotify { queue, thread_id }.into();

        // Attempt 1: Hardware-accelerated D3D11 decoding with multithread protection.
        if let Some((engine, d3d)) = try_create_hw(&factory, host, &notify) {
            log("IMFMediaEngine created with D3D11 hardware acceleration");
            return Ok((engine, Some(d3d), true));
        }

        // Attempt 2: Software fallback without DXGI device manager.
        log("falling back to software IMFMediaEngine");
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 4)?;
        let attrs = attrs.ok_or_else(|| Error::from_hresult(E_FAIL))?;
        attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
        attrs.SetUINT64(&MF_MEDIA_ENGINE_PLAYBACK_HWND, host.0 as u64)?;
        attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;
        let engine = factory.CreateInstance(0, &attrs).inspect_err(|e| {
            log(&format!("software IMFMediaEngine CreateInstance failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
        })?;
        let _ = engine.SetLoop(true);
        log("IMFMediaEngine created in software mode");
        Ok((engine, None, false))
    }
}

unsafe fn try_create_hw(factory: &IMFMediaEngineClassFactory, host: HWND, notify: &IMFMediaEngineNotify) -> Option<(IMFMediaEngine, ID3D11Device)> {
    let mut d3d_dev: Option<ID3D11Device> = None;
    let d3d_flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    if let Err(e) = D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), d3d_flags, None, D3D11_SDK_VERSION, Some(&mut d3d_dev), None, None) {
        log(&format!("D3D11CreateDevice failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
        return None;
    }
    let dev = d3d_dev?;
    // Media Foundation requires multithread protection on the shared D3D11 device.
    if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
        let _ = mt.SetMultithreadProtected(true);
    } else {
        log("warning: ID3D11Multithread unavailable on D3D11 device");
    }

    let mut reset_token = 0u32;
    let mut mgr: Option<IMFDXGIDeviceManager> = None;
    if let Err(e) = MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr) {
        log(&format!("MFCreateDXGIDeviceManager failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
        return None;
    }
    let mgr = mgr?;
    if let Err(e) = mgr.ResetDevice(&dev, reset_token) {
        log(&format!("IMFDXGIDeviceManager::ResetDevice failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
        return None;
    }

    let mut attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut attrs, 4).ok()?;
    let attrs = attrs?;
    attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, notify).ok()?;
    attrs.SetUINT64(&MF_MEDIA_ENGINE_PLAYBACK_HWND, host.0 as u64).ok()?;
    attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32).ok()?;
    attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &mgr).ok()?;

    match factory.CreateInstance(0, &attrs) {
        Ok(engine) => {
            let _ = engine.SetLoop(true);
            Some((engine, dev))
        }
        Err(e) => {
            log(&format!("HW IMFMediaEngine CreateInstance failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
            None
        }
    }
}

struct Session {
    monitor: crate::util::Monitor,
    layer: DesktopLayer,
    host: HWND,
    engine: IMFMediaEngine,
    _d3d: Option<ID3D11Device>,
    hw_accel: bool,
    want_play: bool,
    ready: bool,
    first_frame_logged: bool,
}

impl Session {
    fn open(queue: EventQueue, thread_id: u32, monitor: crate::util::Monitor) -> Result<Self> {
        let layer = find_desktop_layer().ok_or_else(|| Error::from_hresult(E_FAIL))?;
        let host = create_host_window(&layer, thread_id, &monitor).ok_or_else(|| Error::from_hresult(E_FAIL))?;
        match create_media_engine(host, queue, thread_id) {
            Ok((engine, d3d, hw_accel)) => Ok(Self { monitor, layer, host, engine, _d3d: d3d, hw_accel, want_play: false, ready: false, first_frame_logged: false }),
            Err(e) => {
                unsafe {
                    let _ = DestroyWindow(host);
                }
                Err(e)
            }
        }
    }

    fn update_video_stream(&self) {
        let mut cr = RECT::default();
        unsafe {
            let _ = GetClientRect(self.host, &mut cr);
        }
        let dst_w = (cr.right - cr.left).max(1);
        let dst_h = (cr.bottom - cr.top).max(1);
        let dst = RECT { left: 0, top: 0, right: dst_w, bottom: dst_h };
        let (mut src_w, mut src_h) = (0u32, 0u32);
        let has_size = unsafe { self.engine.GetNativeVideoSize(Some(&mut src_w), Some(&mut src_h)).is_ok() && src_w > 0 && src_h > 0 };
        let src_norm = if has_size {
            let (left, top, right, bottom) = cover_source_rect(src_w, src_h, dst_w, dst_h);
            Some(MFVideoNormalizedRect { left, top, right, bottom })
        } else {
            None
        };
        let black = MFARGB { rgbBlue: 0, rgbGreen: 0, rgbRed: 0, rgbAlpha: 255 };
        unsafe {
            if let Ok(ex) = self.engine.cast::<IMFMediaEngineEx>() {
                match ex.UpdateVideoStream(src_norm.as_ref().map(|r| r as *const _), Some(&dst), Some(&black)) {
                    Ok(()) => {
                        if has_size {
                            log(&format!("UpdateVideoStream: src={src_w}x{src_h} dst={dst_w}x{dst_h} crop={src_norm:?}"));
                        }
                    }
                    Err(e) => log(&format!("UpdateVideoStream failed: {} (0x{:08X})", e.message(), e.code().0 as u32)),
                }
            } else {
                log("warning: IMFMediaEngineEx cast failed");
            }
        }
    }

    fn resize(&self) {
        let m = &self.monitor;
        let (vx, vy, vw, vh) = (m.x, m.y, m.w, m.h);
        unsafe {
            let mut origin = POINT { x: vx, y: vy };
            let _ = ScreenToClient(self.layer.parent, &mut origin);
            let z = self.layer.behind.unwrap_or(HWND_BOTTOM);
            let _ = SetWindowPos(self.host, Some(z), origin.x, origin.y, vw, vh, SWP_NOACTIVATE);
        }
        self.update_video_stream();
    }

    fn load(&mut self, path: &str, muted: bool, paused: bool) -> Result<()> {
        let url_str = file_url(path);
        log(&format!("load: path={path} url={url_str} muted={muted} paused={paused} hw={}", self.hw_accel));
        let url = BSTR::from(url_str);
        self.want_play = !paused;
        self.ready = false;
        self.first_frame_logged = false;
        unsafe {
            let _ = self.engine.SetMuted(muted);
            let _ = self.engine.SetLoop(true);
            let _ = self.engine.SetAutoPlay(!paused);
            self.engine.SetSource(&url).inspect_err(|e| {
                log(&format!("SetSource failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
            })?;
            self.engine.Load().inspect_err(|e| {
                log(&format!("Load failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
            })?;
            self.resize();
            if paused {
                let _ = self.engine.Pause();
            }
        }
        Ok(())
    }

    fn set_paused(&mut self, paused: bool) {
        self.want_play = !paused;
        unsafe {
            if paused {
                let _ = self.engine.Pause();
            } else if self.ready {
                if let Err(e) = self.engine.Play() {
                    log(&format!("Play failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
                }
            }
        }
    }

    fn handle_event(&mut self, ev: InternalEvent, post: &Post<Event>) {
        match ev {
            InternalEvent::LoadedMetadata => {
                let (mut w, mut h) = (0u32, 0u32);
                unsafe {
                    let _ = self.engine.GetNativeVideoSize(Some(&mut w), Some(&mut h));
                    let dur = self.engine.GetDuration();
                    log(&format!("LoadedMetadata: {w}x{h} duration={dur:.2}s ready_state={}", self.engine.GetReadyState()));
                }
                self.update_video_stream();
            }
            InternalEvent::CanPlay => {
                self.ready = true;
                self.update_video_stream();
                if self.want_play {
                    unsafe {
                        match self.engine.Play() {
                            Ok(()) => log("CanPlay -> Play() succeeded"),
                            Err(e) => log(&format!("CanPlay -> Play() failed: {} (0x{:08X})", e.message(), e.code().0 as u32)),
                        }
                    }
                } else {
                    unsafe {
                        let _ = self.engine.Pause();
                    }
                }
                post(Event::Ready);
            }
            InternalEvent::FirstFrameReady => {
                self.ready = true;
                self.update_video_stream();
                if !self.first_frame_logged {
                    self.first_frame_logged = true;
                    unsafe {
                        let _ = ShowWindow(self.host, SW_SHOWNOACTIVATE);
                    }
                    log("FirstFrameReady: first decoded video frame presented");
                }
                post(if self.want_play { Event::Playing } else { Event::Paused });
            }
            InternalEvent::FormatChange => {
                log("FormatChange -> UpdateVideoStream");
                self.update_video_stream();
            }
            InternalEvent::Playing => {
                let t = unsafe { self.engine.GetCurrentTime() };
                log(&format!("Playing (t={t:.2}s)"));
                post(Event::Playing);
            }
            InternalEvent::Pause => {
                let t = unsafe { self.engine.GetCurrentTime() };
                log(&format!("Paused (t={t:.2}s)"));
                post(Event::Paused);
            }
            InternalEvent::Ended => {
                log("Ended -> restarting loop");
                if self.want_play {
                    unsafe {
                        let _ = self.engine.SetCurrentTime(0.0);
                        let _ = self.engine.Play();
                    }
                }
            }
            InternalEvent::Error(code, hr) => {
                let ext = unsafe { self.engine.GetError().ok().and_then(|e| e.GetExtendedErrorCode().err().map(|x| x.code().0)).unwrap_or(hr) };
                let label = media_error_label(code);
                log(&format!("MediaEngine ERROR: code={code} ({label}) hr=0x{:08X} ext=0x{:08X}", hr as u32, ext as u32));
                post(Event::Error(format!("Could not play this video file ({label})")));
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        log("session stopping: shutting down IMFMediaEngine and destroying host window");
        unsafe {
            let _ = self.engine.Pause();
            let _ = self.engine.Shutdown();
            let _ = DestroyWindow(self.host);
            let _ = InvalidateRect(Some(self.layer.parent), None, true);
        }
    }
}

fn run_worker(rx: std::sync::mpsc::Receiver<Cmd>, tid_tx: Sender<u32>, monitor: crate::util::Monitor, post: Post<Event>) {
    unsafe {
        // Force creation of the thread message queue before advertising our thread ID.
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        let tid = windows::Win32::System::Threading::GetCurrentThreadId();
        let _ = tid_tx.send(tid);
        let com_res = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let com_ok = com_res.is_ok();
        let mf_res = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
        let mf_ok = mf_res.is_ok();
        log(&format!("worker init: tid={tid} com=0x{:08X} mf={}", com_res.0 as u32, mf_ok));
        if let Err(ref e) = mf_res {
            log(&format!("worker MFStartup failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
        }
        let queue: EventQueue = Arc::new(Mutex::new(Vec::new()));
        let mut session: Option<Session> = None;
        let mut image: Option<ImageWall> = None;
        let mut quit = false;

        let handle_cmd = |cmd: Cmd, session: &mut Option<Session>, image: &mut Option<ImageWall>, quit: &mut bool| match cmd {
            Cmd::Load { path, muted, paused } => {
                if is_image_path(&path) {
                    *session = None;
                    *image = None;
                    if !std::path::Path::new(&path).is_file() {
                        log(&format!("image Cmd::Load rejected (missing): {path}"));
                        post(Event::Error("Live wallpaper file is missing".into()));
                        return;
                    }
                    match ImageWall::open(monitor.clone(), tid, &path) {
                        Ok(w) => {
                            *image = Some(w);
                            post(if paused { Event::Paused } else { Event::Playing });
                        }
                        Err(e) => {
                            log(&format!("ImageWall::open failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
                            post(Event::Error("Could not load this image file".into()));
                        }
                    }
                    return;
                }
                *image = None;
                if !is_video_path(&path) || !std::path::Path::new(&path).is_file() {
                    log(&format!("Cmd::Load rejected (missing/unsupported): {path}"));
                    post(Event::Error("Live wallpaper file is missing".into()));
                    return;
                }
                if !mf_ok {
                    post(Event::Error("Could not play this video file".into()));
                    return;
                }
                if session.is_none() {
                    match Session::open(queue.clone(), tid, monitor.clone()) {
                        Ok(s) => *session = Some(s),
                        Err(e) => {
                            log(&format!("Session::open failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
                            post(Event::Error("Could not play this video file".into()));
                            return;
                        }
                    }
                }
                match session.as_mut() {
                    Some(s) => match s.load(&path, muted, paused) {
                        Ok(()) => post(if paused { Event::Paused } else { Event::Playing }),
                        Err(e) => {
                            log(&format!("Session::load failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
                            post(Event::Error("Could not play this video file".into()));
                        }
                    },
                    None => post(Event::Error("Could not play this video file".into())),
                }
            }
            Cmd::SetPaused(paused) => {
                if let Some(s) = session.as_mut() {
                    s.set_paused(paused);
                    post(if paused { Event::Paused } else { Event::Playing });
                } else if image.is_some() {
                    post(if paused { Event::Paused } else { Event::Playing });
                }
            }
            Cmd::SetMuted(muted) => {
                if let Some(s) = session.as_ref() {
                    let _ = s.engine.SetMuted(muted);
                    log(&format!("SetMuted({muted})"));
                }
            }
            Cmd::Resize => {
                if let Some(s) = session.as_ref() {
                    s.resize();
                }
                if let Some(w) = image.as_mut() {
                    w.resize();
                }
            }
            Cmd::Stop => {
                *session = None;
                *image = None;
                post(Event::Stopped);
                *quit = true;
            }
        };

        let mut msg = MSG::default();
        while !quit && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            match msg.message {
                WM_LIVE_CMD => {
                    while let Ok(cmd) = rx.try_recv() {
                        handle_cmd(cmd, &mut session, &mut image, &mut quit);
                        if quit {
                            break;
                        }
                    }
                }
                WM_LIVE_EVENT => {
                    let events: Vec<InternalEvent> = queue.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default();
                    for ev in events {
                        if let Some(s) = session.as_mut() {
                            s.handle_event(ev, &post);
                        }
                    }
                }
                WM_LIVE_RESIZE => {
                    if let Some(s) = session.as_ref() {
                        s.resize();
                    }
                    if let Some(w) = image.as_mut() {
                        w.resize();
                    }
                }
                _ => {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
        drop(session);
        drop(image);
        if mf_ok {
            let _ = MFShutdown();
        }
        if com_ok {
            CoUninitialize();
        }
        log("worker exited cleanly");
    }
}
