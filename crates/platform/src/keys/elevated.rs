//! Optional UAC-approved Alt+Tab routing. This process never loads the shell,
//! reads its settings or performs actions on other windows. Only fixed switcher
//! commands travel from here to the normal process.
use super::*;
use crate::{util, wins};
use std::cell::Cell;
use windows::core::{w, PCWSTR};

const SESSION: PCWSTR = w!("Smooth.Switcher.Session");
pub const MESSAGE: u32 = WM_APP + 3;
const NEXT: usize = 1;
const PREVIOUS: usize = 2;
const DONE: usize = 3;
const CANCEL: usize = 4;
const READY: usize = 5;
static RUNNING: AtomicBool = AtomicBool::new(false);

pub fn running() -> bool {
    RUNNING.load(Relaxed)
}

fn session(host: HWND) -> isize {
    unsafe { GetPropW(host, SESSION).0 as isize }
}

/// One request per opt-in or launch. Declining UAC keeps the usual hotkeys
/// without asking again on every focus change.
pub fn configure(host: isize, enabled: bool) {
    let window = util::hwnd(host);
    let active = session(window) != 0;
    if active == enabled {
        return;
    }
    if !enabled {
        RUNNING.store(false, Relaxed);
        foreground_changed();
        let _ = unsafe { RemovePropW(window, SESSION) };
        return;
    }
    if wins::elevated(std::process::id()) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let token = (unsafe { GetTickCount64() } as isize).max(1);
    if unsafe { SetPropW(window, SESSION, Some(HANDLE(token as _))) }.is_err() {
        return;
    }
    let args = format!("--switch-helper {host} {token}");
    util::thread("ask for switcher", move || {
        util::run(&exe.to_string_lossy(), &args, true);
    });
}

/// Only the main process interprets commands and chooses which window to show.
pub fn receive(host: isize, token: isize, action: usize) -> Option<Key> {
    if token == 0 || token != session(util::hwnd(host)) {
        return None;
    }
    match action {
        READY => {
            RUNNING.store(true, Relaxed);
            foreground_changed();
            None
        }
        NEXT | PREVIOUS => {
            SWITCHING.store(true, Relaxed);
            Some(Key::Switch(action == PREVIOUS))
        }
        DONE if SWITCHING.load(Relaxed) => Some(Key::SwitchDone),
        CANCEL if SWITCHING.load(Relaxed) => Some(Key::SwitchKey(VK_ESCAPE.0)),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct Target {
    host: HWND,
    token: isize,
    pid: u32,
}
impl Target {
    fn live(self) -> bool {
        session(self.host) == self.token && wins::pid(self.host) == self.pid
    }
    fn send(self, action: usize) -> bool {
        self.live() && unsafe { PostMessageW(Some(self.host), MESSAGE, WPARAM(action), LPARAM(self.token)) }.is_ok()
    }
}

thread_local! {
    static TARGET: Cell<Option<Target>> = const { Cell::new(None) };
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static TAB_DOWN: Cell<bool> = const { Cell::new(false) };
}

fn route(target: Target, key: VIRTUAL_KEY, down: bool, alt: bool) -> bool {
    match key {
        VK_TAB if !down => TAB_DOWN.replace(false),
        VK_TAB if alt => {
            if !ACTIVE.get() {
                let front = unsafe { GetForegroundWindow() };
                if held(&[VK_CONTROL, VK_LWIN, VK_RWIN]) || wins::front_is_locked() || wins::token_elevated(wins::pid(front)) != Some(true) {
                    return false;
                }
            }
            let sent = target.send(if held(&[VK_SHIFT]) { PREVIOUS } else { NEXT });
            ACTIVE.set(sent);
            TAB_DOWN.set(sent);
            sent
        }
        VK_LMENU | VK_RMENU | VK_MENU if !down && ACTIVE.replace(false) => {
            target.send(DONE);
            false
        }
        VK_ESCAPE | VK_RETURN if down && ACTIVE.replace(false) => target.send(if key == VK_ESCAPE { CANCEL } else { DONE }),
        _ => false,
    }
}

unsafe extern "system" fn shortcut(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 {
            let k = &*(l.0 as *const KBDLLHOOKSTRUCT);
            let down = matches!(w.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            if TARGET.get().is_some_and(|t| route(t, VIRTUAL_KEY(k.vkCode as u16), down, k.flags.contains(LLKHF_ALTDOWN))) {
                return LRESULT(1);
            }
        }
        CallNextHookEx(None, code, w, l)
    }
}

/// Entered before any regular shell initialization. The only permitted peer
/// is a live Smooth host running this exact executable.
pub fn run(host: isize, token: isize) {
    let host = util::hwnd(host);
    let target = Target { host, token, pid: wins::pid(host) };
    let me = std::process::id();
    if token == 0 || !target.live() || wins::class(host) != "SmoothShellHost" || wins::token_elevated(me) != Some(true) || wins::token_elevated(target.pid) != Some(false) {
        return;
    }
    let Some(path) = util::process_path(me) else { return };
    if !util::process_path(target.pid).is_some_and(|p| path.eq_ignore_ascii_case(&p)) {
        return;
    }
    unsafe {
        TARGET.set(Some(target));
        let Ok(hook) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(shortcut), None, 0) else { return };
        let timer = SetTimer(None, 0, 250, None);
        if timer != 0 && target.send(READY) {
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() && target.live() {
                if msg.message == WM_TIMER && ACTIVE.get() && !held(&[VK_MENU]) {
                    ACTIVE.set(false);
                    target.send(DONE);
                }
            }
        }
        let _ = UnhookWindowsHookEx(hook);
        let _ = KillTimer(None, timer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_bound_to_the_live_window_and_session() {
        unsafe {
            let host = CreateWindowExW(WS_EX_TOOLWINDOW, w!("STATIC"), None, WS_POPUP, 0, 0, 1, 1, None, None, None, None).unwrap();
            let peer = Target { host, token: 41, pid: std::process::id() };
            let id = host.0 as isize;
            assert!(!peer.send(NEXT));
            SetPropW(host, SESSION, Some(HANDLE(41 as _))).unwrap();
            assert!(!Target { pid: 0, ..peer }.send(PREVIOUS));
            assert_eq!(receive(id, 42, NEXT), None);
            assert_eq!(receive(id, 41, 99), None);
            for (action, expected) in [(NEXT, Key::Switch(false)), (PREVIOUS, Key::Switch(true)), (CANCEL, Key::SwitchKey(VK_ESCAPE.0)), (DONE, Key::SwitchDone)] {
                assert!(peer.send(action));
                let mut msg = MSG::default();
                assert!(PeekMessageW(&mut msg, Some(host), MESSAGE, MESSAGE, PM_REMOVE).as_bool());
                assert_eq!(receive(id, msg.lParam.0, msg.wParam.0), Some(expected));
            }
            SWITCHING.store(false, Relaxed);
            assert_eq!(receive(id, 41, DONE), None);
            assert!(!route(peer, VK_TAB, true, false));
            assert!(!route(peer, VK_ESCAPE, true, false));
            assert!(!route(peer, VK_A, true, true));
            RemovePropW(host, SESSION).unwrap();
            assert!(!peer.live());
            assert!(!peer.send(NEXT));
            DestroyWindow(host).unwrap();
        }
    }
}
