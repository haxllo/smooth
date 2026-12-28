//! Live desktop wallpaper: native Media Foundation video and WIC/GDI images.
use crate::jobs::{Link, Msg};
use smooth_core::config::LiveWallpaper;
use smooth_core::wallpaper::{is_image_path, is_video_path};
use smooth_platform::live_wallpaper::{Cmd, Controller, Event};
use smooth_platform::util::Monitor;
use std::path::Path;
use std::sync::Arc;

#[derive(Default)]
pub struct Live {
    generation: u64,
    video: Option<(u64, Controller, bool)>,
}

impl Live {
    /// Stops any current wallpaper and applies the configured one to its selected display.
    pub fn apply(&mut self, cfg: &LiveWallpaper, link: &Link, monitors: &[Monitor]) -> Result<(), String> {
        self.stop();
        if cfg.path.is_empty() {
            return Ok(());
        }
        if !Path::new(&cfg.path).is_file() {
            return Err(format!("Wallpaper file not found: {}", cfg.path));
        }
        if !is_video_path(&cfg.path) && !is_image_path(&cfg.path) {
            return Err("Unsupported wallpaper type; choose a video or image file".into());
        }
        let monitor = monitors.iter().find(|m| m.name == cfg.monitor).or_else(|| monitors.iter().find(|m| m.primary)).or_else(|| monitors.first()).cloned().ok_or("No display found")?;
        let generation = self.generation;
        let sender = link.clone();
        let post: smooth_platform::Post<Event> = Arc::new(move |event| sender.send(Msg::LiveVideo(generation, event)));
        let controller = Controller::start(monitor, post);
        controller.send(Cmd::Load { path: cfg.path.clone(), muted: true, paused: cfg.paused });
        self.video = Some((generation, controller, cfg.paused));
        Ok(())
    }

    pub fn pause(&mut self, paused: bool) {
        if let Some((_, controller, was)) = self.video.as_mut() {
            if *was != paused {
                *was = paused;
                controller.send(Cmd::SetPaused(paused));
            }
        }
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
        self.video.take();
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.video.take();
    }
}
