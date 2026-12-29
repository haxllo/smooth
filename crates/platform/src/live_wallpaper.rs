//! Native desktop wallpaper: hardware-accelerated video with Windows Media Foundation and static
//! images and video layers sharing a DirectComposition target.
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
use crate::Post;
use smooth_core::wallpaper::{cover_source_rect, file_url, is_image_path, is_video_path, media_error_label};
use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_LIVE_CMD: u32 = WM_APP + 17;
const WM_LIVE_EVENT: u32 = WM_APP + 18;
const WM_LIVE_RESIZE: u32 = WM_APP + 19;
const HOST_CLASS: PCWSTR = w!("SmoothLiveWallpaper");
const LOG_MAX_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug)]
pub enum Cmd {
    Load { path: String, muted: bool, paused: bool, transition: std::time::Duration },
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
    Rejected { path: String, previous: Option<String>, message: String },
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
    thread_id: Arc<AtomicU32>,
    thread: Option<JoinHandle<()>>,
}

impl Controller {
    pub fn start(monitor: crate::util::Monitor, post: Post<Event>) -> Controller {
        Self::start_after(None, monitor, post)
    }

    /// Serialize hosts without ever making the shell wait for Explorer or a decoder.
    pub fn start_after(previous: Option<JoinHandle<()>>, monitor: crate::util::Monitor, post: Post<Event>) -> Controller {
        let (tx, rx) = channel::<Cmd>();
        let thread_id = Arc::new(AtomicU32::new(0));
        let ready = thread_id.clone();
        let notify = post.clone();
        let thread = std::thread::Builder::new()
            .name("live-wallpaper".into())
            .spawn(move || {
                if let Some(old) = previous {
                    let _ = old.join();
                }
                run_worker(rx, ready, monitor, notify)
            })
            .map_err(|e| post(Event::Error(e.to_string())))
            .ok();
        Controller { tx, thread_id, thread }
    }

    pub fn send(&self, cmd: Cmd) {
        if self.tx.send(cmd).is_err() {
            return;
        }
        let id = self.thread_id.load(Ordering::SeqCst);
        if id != 0 {
            unsafe {
                let _ = PostThreadMessageW(id, WM_LIVE_CMD, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn retire(&mut self) -> Option<JoinHandle<()>> {
        let thread = self.thread.take()?;
        self.send(Cmd::Stop);
        Some(thread)
    }

    pub fn stop(&mut self) {
        if let Some(t) = self.retire() {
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
        // Explorer usually already has a wallpaper layer. Don't ask it to rebuild it.
        if let Ok(icons) = FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), None) {
            if FindWindowExW(Some(progman), None, w!("WorkerW"), None).is_ok() {
                return Some(DesktopLayer { parent: progman, behind: Some(icons), mode: "progman-behind-defview" });
            }
        }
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

fn create_host_window(layer: &DesktopLayer, worker_tid: u32, monitor: &crate::util::Monitor) -> Option<HWND> {
    unsafe {
        let hi = GetModuleHandleW(None).ok()?;
        let wc = WNDCLASSW { style: CS_HREDRAW | CS_VREDRAW, lpfnWndProc: Some(host_proc), hInstance: hi.into(), lpszClassName: HOST_CLASS, ..Default::default() };
        let _ = RegisterClassW(&wc);

        let (vx, vy, vw, vh) = (monitor.x, monitor.y, monitor.w, monitor.h);
        let mut origin = POINT { x: vx, y: vy };
        let _ = ScreenToClient(layer.parent, &mut origin);
        let h = match CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP,
            HOST_CLASS,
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
        SetWindowLongPtrW(h, GWLP_USERDATA, worker_tid as isize);
        let z = layer.behind.unwrap_or(HWND_BOTTOM);
        let _ = SetWindowPos(h, Some(z), origin.x, origin.y, vw, vh, SWP_NOACTIVATE);
        let wr = win_rect(h);
        log(&format!(
            "host window created: hwnd=0x{:X} parent=0x{:X} ({}) z_after=0x{:X} rect=({},{},{},{}) client_origin=({},{}) size={}x{}",
            h.0 as usize, layer.parent.0 as usize, layer.mode, z.0 as usize, wr.left, wr.top, wr.right, wr.bottom, origin.x, origin.y, vw, vh
        ));
        Some(h)
    }
}

/// One host for the life of this display. Only the two layers involved in a
/// transition coexist. WIC pixels are dropped immediately after the upload.
struct Frame {
    path: String,
    visual: IDCompositionVisual,
    video: Option<Session>,
}

struct Canvas {
    host: HWND,
    layer: DesktopLayer,
    monitor: crate::util::Monitor,
    device: ID3D11Device,
    dc: IDCompositionDevice,
    _target: IDCompositionTarget,
    root: IDCompositionVisual,
    current: Option<Frame>,
    outgoing: Option<Frame>,
    timer: usize,
}

/// From the top midpoint to both bottom corners, plus an antialiasing margin.
fn curtain_radius(width: f32, height: f32) -> f32 {
    (0.5 * width).hypot(height) + 2.0
}

/// Integrate a U-shaped speed curve. The edge travels at 1.9 times the
/// average speed near the corners and 0.55 times at the centre.
fn curtain_cubic(distance: f32, seconds: f32) -> (f32, f32, f32) {
    let k = 1.0 / seconds;
    (1.9 * distance * k, -2.7 * distance * k * k, 1.8 * distance * k * k * k)
}

impl Canvas {
    fn new(monitor: crate::util::Monitor, tid: u32) -> Result<Self> {
        unsafe {
            let mut device = None;
            for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
                if D3D11CreateDevice(None, driver, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, None).is_ok() {
                    break;
                }
            }
            let device = device.ok_or(Error::from(E_FAIL))?;
            let dxgi: IDXGIDevice = device.cast()?;
            let dc = DCompositionCreateDevice::<_, IDCompositionDevice>(&dxgi)?;
            let root = dc.CreateVisual()?;
            let layer = find_desktop_layer().ok_or(Error::from(E_FAIL))?;
            let host = create_host_window(&layer, tid, &monitor).ok_or(Error::from(E_FAIL))?;
            let target = dc
                .CreateTargetForHwnd(host, true)
                .and_then(|t| {
                    t.SetRoot(&root)?;
                    Ok(t)
                })
                .inspect_err(|_| {
                    let _ = DestroyWindow(host);
                })?;
            Ok(Self { host, layer, monitor, device, dc, _target: target, root, current: None, outgoing: None, timer: 0 })
        }
    }

    fn still(&self, path: String) -> Result<Frame> {
        let (w, h) = (self.monitor.w.max(1) as u32, self.monitor.h.max(1) as u32);
        let pixels = crate::image::desktop(&path, w, h)?;
        unsafe {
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
            let swapchain: IDXGISwapChain1 = factory.CreateSwapChainForComposition(&self.device, &desc, None)?;

            let back: ID3D11Texture2D = swapchain.GetBuffer(0)?;
            self.device.GetImmediateContext()?.UpdateSubresource(&back, 0, None, pixels.bgra.as_ptr().cast(), w * 4, 0);
            swapchain.Present(0, DXGI_PRESENT(0)).ok()?;
            let visual = self.dc.CreateVisual()?;
            visual.SetContent(&swapchain)?;
            log(&format!("image wallpaper loaded: {w}x{h}"));
            Ok(Frame { path, visual, video: None })
        }
    }

    fn movie(&self, mut video: Session) -> Result<Frame> {
        let visual = unsafe { self.dc.CreateVisual()? };
        let surface = video.surface.take().ok_or(Error::from(E_FAIL))?;
        unsafe { visual.SetContent(&surface)? };
        Ok(Frame { path: video.path.clone(), visual, video: Some(video) })
    }

    /// Expand a semicircle down from the top centre. Both images stay still
    /// and opaque. Only the compositor moves the edge.
    fn animate(&self, v: &IDCompositionVisual, seconds: f32) -> Result<()> {
        unsafe {
            let (w, h) = (self.monitor.w as f32, self.monitor.h as f32);
            let sweep = |from: f32, to: f32| -> Result<IDCompositionAnimation> {
                let a = self.dc.CreateAnimation()?;
                let (linear, quadratic, cubic) = curtain_cubic(to - from, seconds);
                a.AddCubic(0.0, from, linear, quadratic, cubic)?;
                a.End(seconds as f64, to)?;
                Ok(a)
            };
            let cx = 0.5 * w;
            let r = curtain_radius(w, h);
            let clip = self.dc.CreateRectangleClip()?;
            // Both lower corners meet on the centreline. Use pixels on both
            // axes so a wide monitor doesn't stretch the circle into an oval.
            clip.SetTop2(-r)?;
            clip.SetLeft(&sweep(cx, cx - r)?)?;
            clip.SetRight(&sweep(cx, cx + r)?)?;
            clip.SetBottom(&sweep(0.0, r)?)?;
            clip.SetBottomLeftRadiusX(&sweep(0.0, r)?)?;
            clip.SetBottomLeftRadiusY(&sweep(0.0, r)?)?;
            clip.SetBottomRightRadiusX(&sweep(0.0, r)?)?;
            clip.SetBottomRightRadiusY(&sweep(0.0, r)?)?;
            v.SetClip(&clip)
        }
    }

    fn present(&mut self, frame: Frame, duration: std::time::Duration) -> Result<()> {
        unsafe {
            let animate = self.current.is_some() && !duration.is_zero() && self.animate(&frame.visual, duration.as_secs_f32()).is_ok();
            // Use the outgoing visual as the reference. With a null reference
            // DirectComposition interprets "above" as the bottom of the stack.
            self.root.AddVisual(&frame.visual, true, self.current.as_ref().map(|f| &f.visual))?;
            if let Err(e) = self.dc.Commit() {
                let _ = self.root.RemoveVisual(&frame.visual);
                return Err(e);
            }
            self.outgoing = self.current.replace(frame);
            if self.outgoing.is_none() {
                let _ = self.dc.WaitForCommitCompletion();
                let _ = ShowWindow(self.host, SW_SHOWNOACTIVATE);
            } else if animate {
                // No per-frame wakeups. Allow a compositor frame before releasing the old surface.
                self.timer = SetTimer(None, 0, duration.as_millis() as u32 + 40, None);
                log(&format!("wallpaper curtain reveal: {} ms", duration.as_millis()));
            }
            if self.timer == 0 {
                self.finish();
            }
        }
        Ok(())
    }

    fn finish(&mut self) {
        unsafe {
            if self.timer != 0 {
                let _ = KillTimer(None, self.timer);
                self.timer = 0;
            }
            if let Some(old) = self.outgoing.take() {
                if let Some(f) = &self.current {
                    let _ = f.visual.SetClip(None::<&IDCompositionClip>);
                }
                let _ = self.root.RemoveVisual(&old.visual);
                let _ = self.dc.Commit();
                log("wallpaper transition complete");
            }
        }
    }

    fn resize(&self) {
        let m = &self.monitor;
        unsafe {
            let mut origin = POINT { x: m.x, y: m.y };
            let _ = ScreenToClient(self.layer.parent, &mut origin);
            let _ = SetWindowPos(self.host, Some(self.layer.behind.unwrap_or(HWND_BOTTOM)), origin.x, origin.y, m.w, m.h, SWP_NOACTIVATE);
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        self.finish();
        self.current = None;
        unsafe {
            let _ = DestroyWindow(self.host);
        }
    }
}

fn create_media_engine(queue: EventQueue, thread_id: u32) -> Result<(IMFMediaEngine, Option<ID3D11Device>, bool)> {
    unsafe {
        let factory: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER).inspect_err(|e| {
            log(&format!("CoCreateInstance(IMFMediaEngineClassFactory) failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
        })?;

        let notify: IMFMediaEngineNotify = EngineNotify { queue, thread_id }.into();

        // Attempt 1: Hardware-accelerated D3D11 decoding with multithread protection.
        if let Some((engine, d3d)) = try_create_hw(&factory, &notify) {
            log("IMFMediaEngine created with D3D11 hardware acceleration");
            return Ok((engine, Some(d3d), true));
        }

        // Attempt 2: Software fallback without DXGI device manager.
        log("falling back to software IMFMediaEngine");
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 4)?;
        let attrs = attrs.ok_or_else(|| Error::from_hresult(E_FAIL))?;
        attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
        let engine = factory.CreateInstance(0, &attrs).inspect_err(|e| {
            log(&format!("software IMFMediaEngine CreateInstance failed: {} (0x{:08X})", e.message(), e.code().0 as u32));
        })?;
        let _ = engine.SetLoop(true);
        log("IMFMediaEngine created in software mode");
        Ok((engine, None, false))
    }
}

unsafe fn try_create_hw(factory: &IMFMediaEngineClassFactory, notify: &IMFMediaEngineNotify) -> Option<(IMFMediaEngine, ID3D11Device)> {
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
    path: String,
    host: HWND,
    queue: EventQueue,
    engine: IMFMediaEngine,
    _d3d: Option<ID3D11Device>,
    surface: Option<IUnknown>,
    want_play: bool,
    ready: bool,
    first_frame: bool,
}

impl Session {
    fn open(host: HWND, tid: u32, path: String, muted: bool, paused: bool) -> Result<Self> {
        // Each engine owns its callback queue. When a new movie replaces one still
        // opening, late callbacks from the old engine can't publish the new layer.
        let queue = EventQueue::default();
        let (engine, d3d, _) = create_media_engine(queue.clone(), tid)?;
        let s = Self { host, path, queue, engine, _d3d: d3d, surface: None, want_play: !paused, ready: false, first_frame: false };
        unsafe {
            s.engine.SetMuted(muted)?;
            s.engine.SetAutoPlay(!paused)?;
            s.engine.SetSource(&BSTR::from(file_url(&s.path)))?;
            s.engine.Load()?;
        }
        Ok(s)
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

    fn events(&mut self, dc: &IDCompositionDevice, post: &Post<Event>) -> Result<()> {
        let events = self.queue.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default();
        for ev in events {
            match ev {
                InternalEvent::LoadedMetadata => unsafe {
                    let ex: IMFMediaEngineEx = self.engine.cast()?;
                    ex.EnableWindowlessSwapchainMode(true)?;
                    self.update_video_stream();
                    let handle = ex.GetVideoSwapchainHandle()?;
                    let surface = dc.CreateSurfaceFromHandle(handle);
                    let _ = CloseHandle(handle);
                    self.surface = Some(surface?);
                },
                InternalEvent::CanPlay => {
                    self.ready = true;
                    self.set_paused(!self.want_play);
                    post(Event::Ready);
                }
                InternalEvent::FirstFrameReady => {
                    self.first_frame = true;
                    log("FirstFrameReady: video ready for composition");
                }
                InternalEvent::FormatChange => self.update_video_stream(),
                InternalEvent::Playing => post(Event::Playing),
                InternalEvent::Pause => post(Event::Paused),
                InternalEvent::Ended => {
                    if self.want_play {
                        unsafe {
                            let _ = self.engine.SetCurrentTime(0.0);
                            let _ = self.engine.Play();
                        }
                    }
                }
                InternalEvent::Error(code, hr) => {
                    log(&format!("MediaEngine error: {} (0x{hr:08X})", media_error_label(code)));
                    return Err(E_FAIL.into());
                }
            }
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            let _ = self.engine.Shutdown();
        }
    }
}

struct Player {
    canvas: Canvas,
    tid: u32,
    post: Post<Event>,
    mf: bool,
    pending: Option<Session>,
    transition: std::time::Duration,
    queued: Option<Cmd>,
}

impl Player {
    fn reject(&self, path: String, e: Error) {
        log(&format!("wallpaper load failed: {e}"));
        let message = if !std::path::Path::new(&path).is_file() {
            "Live wallpaper file is missing"
        } else if is_image_path(&path) {
            "Could not load this image file"
        } else {
            "Could not play this video file"
        };
        let previous = self.canvas.current.as_ref().map(|f| f.path.clone());
        (self.post)(Event::Rejected { path, previous, message: message.into() });
    }

    fn load(&mut self, path: &str, muted: bool, paused: bool) -> Result<()> {
        self.pending = None;
        if is_image_path(path) {
            let frame = self.canvas.still(path.to_owned())?;
            self.canvas.present(frame, self.transition)?;
            (self.post)(if paused { Event::Paused } else { Event::Playing });
        } else {
            if !is_video_path(path) || !std::path::Path::new(path).is_file() {
                return Err(E_INVALIDARG.into());
            }
            if !self.mf {
                unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)? };
                self.mf = true;
            }
            self.pending = Some(Session::open(self.canvas.host, self.tid, path.to_owned(), muted, paused)?);
        }
        Ok(())
    }

    fn events(&mut self) {
        if let Some(s) = self.canvas.current.as_mut().and_then(|f| f.video.as_mut()) {
            if let Err(e) = s.events(&self.canvas.dc, &self.post) {
                log(&format!("playback error: {e}"));
                if self.pending.is_none() {
                    (self.post)(Event::Error("Could not play this video file".into()));
                }
            }
        }
        let Some(mut s) = self.pending.take() else { return };
        if let Err(e) = s.events(&self.canvas.dc, &self.post) {
            self.reject(s.path.clone(), e);
        } else if s.first_frame && s.surface.is_some() {
            let path = s.path.clone();
            if let Err(e) = self.canvas.movie(s).and_then(|frame| self.canvas.present(frame, self.transition)) {
                self.reject(path, e);
            }
        } else {
            self.pending = Some(s);
        }
    }

    fn start_queued(&mut self) {
        if self.canvas.outgoing.is_some() {
            return;
        }
        if let Some(Cmd::Load { path, muted, paused, transition }) = self.queued.take() {
            self.transition = transition;
            if let Err(e) = self.load(&path, muted, paused) {
                self.reject(path, e);
            }
        }
    }

    fn command(&mut self, cmd: Cmd) {
        let current = self.canvas.current.as_mut().and_then(|f| f.video.as_mut());
        let videos = current.into_iter().chain(self.pending.iter_mut());
        match cmd {
            Cmd::Load { .. } => self.queued = Some(cmd),
            Cmd::SetPaused(value) => {
                if let Some(Cmd::Load { paused, .. }) = &mut self.queued {
                    *paused = value;
                }
                for s in videos {
                    s.set_paused(value);
                }
            }
            Cmd::SetMuted(value) => {
                if let Some(Cmd::Load { muted, .. }) = &mut self.queued {
                    *muted = value;
                }
                for s in videos {
                    unsafe {
                        let _ = s.engine.SetMuted(value);
                    }
                }
            }
            Cmd::Resize => {
                for s in videos {
                    s.update_video_stream();
                }
                self.canvas.resize();
            }
            Cmd::Stop => unreachable!(),
        }
    }
}

fn run_worker(rx: std::sync::mpsc::Receiver<Cmd>, ready: Arc<AtomicU32>, monitor: crate::util::Monitor, post: Post<Event>) {
    unsafe {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        let tid = windows::Win32::System::Threading::GetCurrentThreadId();
        ready.store(tid, Ordering::SeqCst);
        // Commands queued before publication had no thread to wake up.
        let _ = PostThreadMessageW(tid, WM_LIVE_CMD, WPARAM(0), LPARAM(0));
        let com_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        match Canvas::new(monitor, tid) {
            Ok(canvas) => {
                let mut player = Player { canvas, tid, post: post.clone(), mf: false, pending: None, transition: std::time::Duration::ZERO, queued: None };
                'messages: while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    match msg.message {
                        WM_LIVE_CMD => {
                            while let Ok(cmd) = rx.try_recv() {
                                if matches!(cmd, Cmd::Stop) {
                                    break 'messages;
                                }
                                player.command(cmd);
                            }
                            player.start_queued();
                        }
                        WM_LIVE_EVENT => player.events(),
                        WM_LIVE_RESIZE => player.command(Cmd::Resize),
                        WM_TIMER if msg.hwnd.0.is_null() && msg.wParam.0 == player.canvas.timer => {
                            player.canvas.finish();
                            player.start_queued();
                        }
                        _ => {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                }
                let mf = player.mf;
                drop(player);
                if mf {
                    let _ = MFShutdown();
                }
                post(Event::Stopped);
            }
            Err(e) => {
                log(&format!("wallpaper host failed: {e}"));
                post(Event::Error("Could not create the desktop wallpaper".into()));
            }
        }
        ready.store(0, Ordering::SeqCst);
        if com_ok {
            CoUninitialize();
        }
        log("worker exited cleanly");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curtain_covers_each_display_with_a_slow_middle_and_no_reversal() {
        for (w, h) in [(1920.0, 1080.0), (1080.0, 1920.0), (5120.0, 1440.0)] {
            let r = curtain_radius(w, h);
            let radius = |t: f32| {
                let (a, b, c) = curtain_cubic(r, 0.64);
                let s = t * 0.64;
                s * (a + s * (b + s * c))
            };
            assert_eq!(radius(0.0), 0.0);
            assert!((radius(0.5) - r * 0.5).abs() < 0.001);
            assert!(radius(1.0) > (w * 0.5).hypot(h));
            let step = |i: i32| radius((i + 1) as f32 / 100.0) - radius(i as f32 / 100.0);
            assert!((0..100).all(|i| step(i) > 0.0));
            assert!(step(0) > 3.0 * step(50) && step(99) > 3.0 * step(50));
        }
    }
}
