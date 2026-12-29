//! Cycle wallpaper files on the primary display, for manual transition checks.
//!
//! `cargo run --release -p smooth-platform --example wall_probe -- wall.png [seconds] [more files...]`
use smooth_platform::live_wallpaper::{Cmd, Controller};
use std::sync::Arc;
use std::time::Duration;

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: wall_probe <wallpaper path> [seconds]");
        return;
    };
    let seconds: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(8);
    let monitors = smooth_platform::util::monitors();
    let m = monitors.iter().find(|m| m.primary).or_else(|| monitors.first()).cloned().unwrap();
    eprintln!("monitor {}x{}", m.w, m.h);
    let post: smooth_platform::Post<smooth_platform::live_wallpaper::Event> = Arc::new(|ev| eprintln!("event: {ev:?}"));
    let mut c = Controller::start(m, post);
    for path in std::iter::once(path).chain(args) {
        c.send(Cmd::Load { path, muted: true, paused: false, transition: Duration::from_millis(640) });
        std::thread::sleep(Duration::from_secs(seconds));
    }
    c.stop();
}
