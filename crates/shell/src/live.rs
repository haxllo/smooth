//! Stills and video share one desktop host at a time. Only shutdown waits for it.
use crate::jobs::{Link, Msg};
use smooth_core::config::LiveWallpaper;
use smooth_platform::live_wallpaper::{Cmd, Controller, Event};
use smooth_platform::util::Monitor;
use std::sync::Arc;
use std::thread::JoinHandle;

struct Active {
    monitor: Monitor,
    path: String,
    paused: bool,
    controller: Controller,
}

#[derive(Default)]
pub struct Live {
    generation: u64,
    active: Option<Active>,
    retiring: Option<JoinHandle<()>>,
}

impl Live {
    pub fn monitor(&self) -> Option<isize> {
        self.active.as_ref().map(|a| a.monitor.id)
    }

    pub fn apply(&mut self, cfg: &LiveWallpaper, link: &Link, monitors: &[Monitor], paused: bool, transition: std::time::Duration) -> Result<(), String> {
        if cfg.path.is_empty() {
            self.stop();
            return Ok(());
        }
        let Some(monitor) = monitors.iter().find(|m| m.name == cfg.monitor).or_else(|| monitors.iter().find(|m| m.primary)).or_else(|| monitors.first()) else {
            self.stop();
            return Err("No display found".into());
        };
        let load = || Cmd::Load { path: cfg.path.clone(), muted: true, paused, transition };
        if let Some(active) = self.active.as_mut().filter(|a| a.monitor == *monitor) {
            if active.path == cfg.path {
                self.pause(paused);
            } else {
                active.path.clone_from(&cfg.path);
                active.paused = paused;
                active.controller.send(load());
            }
            return Ok(());
        }
        self.stop();
        let generation = self.generation;
        let sender = link.clone();
        let post = Arc::new(move |event| sender.send(Msg::LiveVideo(generation, event)));
        // The worker checks the file too. Even a metadata query here can stall on a sleeping drive.
        let controller = Controller::start_after(self.retiring.take(), monitor.clone(), post);
        controller.send(load());
        self.active = Some(Active { monitor: monitor.clone(), path: cfg.path.clone(), paused, controller });
        Ok(())
    }

    pub fn pause(&mut self, paused: bool) {
        if let Some(a) = self.active.as_mut().filter(|a| a.paused != paused) {
            a.paused = paused;
            a.controller.send(Cmd::SetPaused(paused));
        }
    }

    pub fn video_event(&mut self, generation: u64, event: Event) -> Option<(String, Option<String>)> {
        if generation != self.generation {
            return None;
        }
        match event {
            Event::Rejected { path, previous, message } => {
                let a = self.active.as_mut().filter(|a| a.path == path)?;
                if let Some(ref p) = previous {
                    a.path.clone_from(p);
                } else {
                    self.stop();
                }
                Some((message, previous))
            }
            Event::Error(message) => {
                self.stop();
                Some((message, None))
            }
            _ => None,
        }
    }

    pub fn stop(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(mut a) = self.active.take() {
            self.retiring = a.controller.retire();
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.stop();
        if let Some(t) = self.retiring.take() {
            let _ = t.join();
        }
    }
}
