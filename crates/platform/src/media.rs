//! What is playing, from whichever app plays it.
use crate::image::{self, Pixels};
use crate::Post;
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::Instant;
use windows::core::*;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::*;
use windows::Storage::Streams::*;

type Session = GlobalSystemMediaTransportControlsSession;
type Manager = GlobalSystemMediaTransportControlsSessionManager;

#[derive(Clone, Debug)]
pub struct Track {
    /// Identity of this session. Several browser tabs can share an app id.
    pub key: u64,
    pub app: String,
    pub title: String,
    pub artist: String,
    pub cover: Option<Arc<Pixels>>,
    pub playing: bool,
    /// Seconds at the moment `at`.
    pub position: f64,
    pub duration: f64,
    pub at: Instant,
    pub can_next: bool,
    pub can_prev: bool,
    pub can_seek: bool,
    pub can_play_pause: bool,
    /// One-based position in the list of available sessions.
    pub source: usize,
    pub sources: usize,
}
impl Track {
    pub fn now(&self) -> f64 {
        let p = self.position + if self.playing { self.at.elapsed().as_secs_f64() } else { 0.0 };
        if self.duration > 0.0 {
            p.min(self.duration)
        } else {
            p
        }
    }
}
impl PartialEq for Track {
    fn eq(&self, o: &Self) -> bool {
        let same_cover = match (&self.cover, &o.cover) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        same_cover
            && (self.key, self.source, self.can_play_pause) == (o.key, o.source, o.can_play_pause)
            && (&self.app, &self.title, &self.artist, self.playing, self.duration, self.can_next, self.can_prev, self.can_seek, self.sources)
                == (&o.app, &o.title, &o.artist, o.playing, o.duration, o.can_next, o.can_prev, o.can_seek, o.sources)
            && (self.now() - o.now()).abs() < 1.5
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cmd {
    /// Sessions came or went; look again.
    Sessions,
    /// Something about the current one changed.
    Changed,
    /// Title or cover changed.
    Song,
    Seek(u64, f64),
    Cycle(isize),
    Players,
    Press(u64, Button),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Button {
    Previous,
    Play,
    Pause,
    Next,
}

/// Window previews need only the transport state, even for players that are not current.
#[derive(Clone, Debug, PartialEq)]
pub struct Player {
    pub key: u64,
    pub app: String,
    pub playing: bool,
    pub can_play_pause: bool,
    pub can_prev: bool,
    pub can_next: bool,
}

struct Transport {
    key: u64,
    app: String,
    session: Session,
    token: Option<i64>,
}
impl Transport {
    fn new(key: u64, session: Session, tx: &Sender<Cmd>) -> Self {
        let app = session.SourceAppUserModelId().map(|s| s.to_string()).unwrap_or_default();
        let tx = tx.clone();
        let token = session
            .PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                let _ = tx.send(Cmd::Players);
                Ok(())
            }))
            .ok();
        Self { key, app, session, token }
    }

    fn state(&self) -> Result<Player> {
        let info = self.session.GetPlaybackInfo()?;
        let c = info.Controls()?;
        let playing = info.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
        Ok(Player {
            key: self.key,
            app: self.app.clone(),
            playing,
            can_play_pause: c.IsPlayPauseToggleEnabled()? || if playing { c.IsPauseEnabled()? } else { c.IsPlayEnabled()? },
            can_prev: c.IsPreviousEnabled()?,
            can_next: c.IsNextEnabled()?,
        })
    }

    fn press(&self, button: Button) -> Result<()> {
        let s = &self.session;
        let info = s.GetPlaybackInfo()?;
        let c = info.Controls()?;
        let playing = info.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
        match button {
            Button::Previous if c.IsPreviousEnabled()? => {
                s.TrySkipPreviousAsync()?;
            }
            Button::Next if c.IsNextEnabled()? => {
                s.TrySkipNextAsync()?;
            }
            Button::Pause if playing && c.IsPauseEnabled()? => {
                s.TryPauseAsync()?;
            }
            Button::Play if !playing && c.IsPlayEnabled()? => {
                s.TryPlayAsync()?;
            }
            Button::Play | Button::Pause if playing == (button == Button::Pause) && c.IsPlayPauseToggleEnabled()? => {
                s.TryTogglePlayPauseAsync()?;
            }
            _ => {}
        }
        Ok(())
    }
}
impl Drop for Transport {
    fn drop(&mut self) {
        if let Some(token) = self.token {
            let _ = self.session.RemovePlaybackInfoChanged(token);
        }
    }
}

const TICKS: f64 = 1e7;

fn cover(r: &IRandomAccessStreamReference) -> Option<Pixels> {
    let s = r.OpenReadAsync().ok()?.join().ok()?;
    let n = s.Size().ok()?;
    if n == 0 || n > 20_000_000 {
        return None;
    }
    let rd = DataReader::CreateDataReader(&s.GetInputStreamAt(0).ok()?).ok()?;
    rd.LoadAsync(n as u32).ok()?.join().ok()?;
    let mut b = vec![0u8; n as usize];
    rd.ReadBytes(&mut b).ok()?;
    image::decode(&b, 400).ok()
}

// Only the selected session needs full metadata and timeline updates.
struct Watch {
    session: Session,
    song: Option<i64>,
    timeline: Option<i64>,
}
impl Watch {
    fn new(session: Session, tx: &Sender<Cmd>) -> Watch {
        let a = tx.clone();
        let song = session
            .MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                let _ = a.send(Cmd::Song);
                Ok(())
            }))
            .ok();
        let b = tx.clone();
        let timeline = session
            .TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| {
                let _ = b.send(Cmd::Changed);
                Ok(())
            }))
            .ok();
        Watch { session, song, timeline }
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(token) = self.song {
            let _ = self.session.RemoveMediaPropertiesChanged(token);
        }
        if let Some(token) = self.timeline {
            let _ = self.session.RemoveTimelinePropertiesChanged(token);
        }
    }
}

fn timeline(s: &Session, playing: bool) -> Result<(f64, f64)> {
    let t = s.GetTimelineProperties()?;
    let end = t.EndTime()?.Duration as f64 / TICKS - t.StartTime()?.Duration as f64 / TICKS;
    let stamp = t.LastUpdatedTime()?.UniversalTime as f64 / TICKS - 11_644_473_600.0;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let age = if playing && stamp > 1e9 { (now - stamp).clamp(0.0, 6.0 * 3600.0) } else { 0.0 };
    Ok(((t.Position()?.Duration as f64 / TICKS + age).max(0.0), end.max(0.0)))
}

type Song = (String, String, Option<Arc<Pixels>>);

fn read(p: &Transport, song: &Song, source: usize, sources: usize) -> Track {
    let state = p.state().ok();
    let playing = state.as_ref().is_some_and(|p| p.playing);
    let (position, duration) = timeline(&p.session, playing).unwrap_or_default();
    let can_seek = duration > 0.0 && p.session.GetPlaybackInfo().and_then(|i| i.Controls()?.IsPlaybackPositionEnabled()).unwrap_or(false);
    let title = if song.0.trim().is_empty() { crate::util::file_stem(&p.app) } else { song.0.clone() };
    Track {
        key: p.key,
        app: p.app.clone(),
        title,
        artist: song.1.clone(),
        cover: song.2.clone(),
        playing,
        position,
        duration,
        at: Instant::now(),
        can_next: state.as_ref().is_some_and(|p| p.can_next),
        can_prev: state.as_ref().is_some_and(|p| p.can_prev),
        can_play_pause: state.is_some_and(|p| p.can_play_pause),
        can_seek,
        source,
        sources,
    }
}

pub fn start(post: Post<Option<Track>>, post_players: Post<Vec<Player>>) -> Sender<Cmd> {
    let (tx, rx) = channel();
    let own = tx.clone();
    crate::util::thread("media", move || {
        let Ok(m) = Manager::RequestAsync().and_then(|a| a.join()) else { return };
        let send = own.clone();
        let _ = m.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
            let _ = send.send(Cmd::Sessions);
            Ok(())
        }));
        let send = own.clone();
        let _ = m.SessionsChanged(&TypedEventHandler::new(move |_, _| {
            let _ = send.send(Cmd::Sessions);
            Ok(())
        }));
        let mut watch: Option<Watch> = None;
        let mut picked = None;
        let mut selected = None;
        let mut song: Song = Default::default();
        let mut last: Option<Track> = None;
        let mut cmd = Cmd::Sessions;
        let mut transports: Vec<Transport> = Vec::new();
        let mut players = Vec::new();
        let mut sequence = 0;
        loop {
            if cmd == Cmd::Sessions {
                if let Ok(v) = m.GetSessions() {
                    // Preserve both the user's order and each surviving COM object's key.
                    let all: Vec<_> = v.into_iter().collect();
                    transports.retain(|p| all.contains(&p.session));
                    for s in all {
                        if !transports.iter().any(|p| p.session == s) {
                            sequence += 1;
                            transports.push(Transport::new(sequence, s, &own));
                        }
                    }
                }
            }
            if let Cmd::Press(key, button) = cmd {
                if let Some(p) = transports.iter().find(|p| p.key == key) {
                    let _ = p.press(button);
                }
            }
            if let Cmd::Seek(key, t) = cmd {
                if let Some(p) = transports.iter().find(|p| p.key == key) {
                    let _ = p.session.TryChangePlaybackPositionAsync((t * TICKS) as i64);
                }
            }
            if matches!(cmd, Cmd::Sessions | Cmd::Players) {
                let next: Vec<_> = transports.iter().filter_map(|p| p.state().ok()).collect();
                if players != next {
                    players = next;
                    post_players(players.clone());
                }
            }
            if matches!(cmd, Cmd::Sessions | Cmd::Cycle(_)) {
                let current = m.GetCurrentSession().ok().and_then(|s| transports.iter().find(|p| p.session == s)).map(|p| p.key);
                let playing = players.iter().find(|p| p.playing).map(|p| p.key);
                let keys: Vec<_> = transports.iter().map(|p| p.key).collect();
                let step = if let Cmd::Cycle(by) = cmd { by } else { 0 };
                let key = smooth_core::tasks::media_selection(&keys, &mut picked, selected, current.or(playing), step);
                if key != selected {
                    selected = key;
                    song = Default::default();
                    watch = transports.iter().find(|p| Some(p.key) == key).map(|p| Watch::new(p.session.clone(), &own));
                    cmd = Cmd::Song;
                }
            }
            if let Some(w) = &watch {
                if cmd == Cmd::Song {
                    if let Ok(p) = w.session.TryGetMediaPropertiesAsync().and_then(|a| a.join()) {
                        let title = p.Title().map(|t| t.to_string()).unwrap_or_default();
                        let artist = p.Artist().map(|t| t.to_string()).unwrap_or_default();
                        let new = p.Thumbnail().ok().and_then(|t| cover(&t));
                        if song.0 != title || song.1 != artist || song.2.as_deref() != new.as_ref() {
                            song = (title, artist, new.map(Arc::new));
                        }
                    }
                }
            }
            let now = transports.iter().enumerate().find(|(_, p)| Some(p.key) == selected).map(|(i, p)| read(p, &song, i + 1, transports.len()));
            if now != last {
                last = now.clone();
                post(now);
            }
            cmd = match rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            };
            // Players announce every change several times over.
            while cmd == Cmd::Changed {
                match rx.try_recv() {
                    Ok(c) => cmd = c,
                    Err(_) => break,
                }
            }
        }
    });
    tx
}
