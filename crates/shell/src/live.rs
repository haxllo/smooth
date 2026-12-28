//! Live desktop wallpaper: native Media Foundation video and optional HTML renderer.
use crate::jobs::{Link, Msg};
use smooth_core::config::LiveWallpaper;
use smooth_core::wallpaper::{is_html_path, is_video_path};
use smooth_platform::live_wallpaper::{Cmd, Controller, DesktopPane, Event};
use smooth_platform::util::Monitor;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;

#[derive(Default)]
pub struct Live {
    generation: u64,
    video: Option<(u64, Controller, bool)>,
    html: Option<Html>,
}

struct Html {
    child: Child,
    input: ChildStdin,
    pane: Option<DesktopPane>,
    monitor: Monitor,
    paused: bool,
}

impl Html {
    fn send(&mut self, line: &str) {
        let _ = writeln!(self.input, "{line}");
        let _ = self.input.flush();
    }
}

impl Drop for Html {
    fn drop(&mut self) {
        self.pane.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn renderer() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [dir.join("wallpaper-renderer"), dir.parent()?.join("release/wallpaper-renderer")].into_iter().find(|d| d.join("runtime/electron.exe").is_file() && d.join("main.cjs").is_file())
}

impl Live {
    /// Stops any current wallpaper and applies the configured one to its selected display.
    pub fn apply(&mut self, cfg: &LiveWallpaper, link: &Link, monitors: &[Monitor]) -> Result<(), String> {
        self.stop();
        if cfg.path.is_empty() {
            return Ok(());
        }
        let path = Path::new(&cfg.path);
        if !path.is_file() {
            return Err(format!("Wallpaper file not found: {}", cfg.path));
        }
        let monitor = monitors.iter().find(|m| m.name == cfg.monitor).or_else(|| monitors.iter().find(|m| m.primary)).or_else(|| monitors.first()).cloned().ok_or("No display found")?;
        let generation = self.generation;
        if is_video_path(&cfg.path) {
            let sender = link.clone();
            let post: smooth_platform::Post<Event> = Arc::new(move |event| sender.send(Msg::LiveVideo(generation, event)));
            let controller = Controller::start(monitor, post);
            controller.send(Cmd::Load { path: cfg.path.clone(), muted: true, paused: cfg.paused });
            self.video = Some((generation, controller, cfg.paused));
            return Ok(());
        }
        if !is_html_path(&cfg.path) {
            return Err("Unsupported wallpaper type; choose a video or an HTML file".into());
        }
        let dir = renderer().ok_or("HTML wallpaper renderer is not installed")?;
        let mut cmd = Command::new(dir.join("runtime/electron.exe"));
        cmd.arg(dir.join("main.cjs"))
            .arg(&cfg.path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .env_remove("ELECTRON_RUN_AS_NODE")
            .env("SMOOTH_WALL_PARENT", std::process::id().to_string())
            .env("SMOOTH_WALL_WIDTH", monitor.w.to_string())
            .env("SMOOTH_WALL_HEIGHT", monitor.h.to_string())
            .env("SMOOTH_WALL_SCALE", monitor.scale.clamp(1.0, 4.0).to_string());
        if let Some(q) = cfg.quality.value() {
            cmd.env("SMOOTH_WALL_QUALITY", q);
        }
        if let Some(fps) = cfg.fps.value() {
            cmd.env("SMOOTH_WALL_FPS", fps.to_string());
        }
        let mut child = cmd.stderr(Stdio::null()).creation_flags(0x0800_0000).spawn().map_err(|e| format!("Could not start HTML wallpaper renderer: {e}"))?;
        let input = child.stdin.take().ok_or("HTML wallpaper renderer has no input")?;
        let stdout = child.stdout.take().ok_or("HTML wallpaper renderer has no output")?;
        let mut html = Html { child, input, pane: None, monitor, paused: cfg.paused };
        if cfg.paused {
            html.send("pause");
        }
        let link = link.clone();
        std::thread::Builder::new()
            .name("wallpaper-renderer".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if let Some(handle) = line.strip_prefix("WINDOW ") {
                        if let Ok(hwnd) = handle.trim().parse::<isize>() {
                            link.send(Msg::LiveReady(generation, hwnd));
                        }
                        return;
                    }
                }
                link.send(Msg::LiveFailed(generation, "HTML wallpaper renderer closed before showing a window".into()));
            })
            .map_err(|e| format!("Could not watch HTML wallpaper renderer: {e}"))?;
        self.html = Some(html);
        Ok(())
    }

    /// Attaches the renderer window it opened in response to `Msg::LiveReady`.
    pub fn attach(&mut self, generation: u64, hwnd: isize) -> Result<(), String> {
        if generation != self.generation {
            return Ok(());
        }
        let Some(html) = self.html.as_mut() else { return Ok(()) };
        let pane = DesktopPane::attach(hwnd, &html.monitor).ok_or("Could not place HTML wallpaper behind the desktop icons")?;
        html.pane = Some(pane);
        html.send("show");
        html.send(if html.paused { "pause" } else { "active" });
        Ok(())
    }

    pub fn pause(&mut self, paused: bool) {
        if let Some((_, controller, was)) = self.video.as_mut() {
            if *was != paused {
                *was = paused;
                controller.send(Cmd::SetPaused(paused));
            }
        }
        if let Some(html) = self.html.as_mut() {
            if html.pane.is_some() && html.paused != paused {
                html.paused = paused;
                html.send(if paused { "pause" } else { "active" });
            }
        }
    }

    /// Detects a renderer process that exited after its window appeared.
    pub fn check(&mut self) -> Option<String> {
        let exited = self.html.as_mut().is_some_and(|h| h.child.try_wait().ok().flatten().is_some());
        if !exited {
            return None;
        }
        self.html.take();
        Some("HTML wallpaper renderer stopped unexpectedly".into())
    }

    /// A renderer exit/error. Returns the message when it concerns the current wallpaper.
    pub fn failed(&mut self, generation: u64, message: String) -> Option<String> {
        if generation != self.generation {
            return None;
        }
        if self.html.take().is_some() {
            return Some(message);
        }
        if self.video.take().is_some() {
            return Some(message);
        }
        None
    }

    pub fn video_event(&mut self, generation: u64, event: Event) -> Option<String> {
        if generation != self.generation {
            return None;
        }
        match event {
            Event::Error(message) => {
                self.video.take();
                Some(message)
            }
            _ => None,
        }
    }

    pub fn stop(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.html.take();
        self.video.take();
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.html.take();
        self.video.take();
    }
}
