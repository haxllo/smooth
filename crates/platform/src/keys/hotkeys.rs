//! Windows delivers registered shortcuts even when an administrator window has the
//! keyboard. Register the first modifier only for that foreground. The rest of the
//! chord then goes through the same keyboard state machine as an ordinary press.
use super::*;
use crate::wins;
use std::sync::atomic::AtomicIsize;
use windows::core::w;

const REFRESH: u32 = WM_APP + 1;
const SHORTCUTS: [(HOT_KEY_MODIFIERS, VIRTUAL_KEY); 4] = [
    (MOD_WIN, VK_LWIN),
    (MOD_WIN, VK_RWIN),
    // WM_HOTKEY reports VK_MENU for both Alt keys. Exclude Ctrl+Alt (AltGr).
    (MOD_ALT, VK_MENU),
    (HOT_KEY_MODIFIERS(MOD_ALT.0 | MOD_SHIFT.0), VK_MENU),
];

static HOLDER: AtomicIsize = AtomicIsize::new(0);
static BEFORE: AtomicIsize = AtomicIsize::new(0);

/// Keep the original window first in the switcher and give it back on Escape.
pub(crate) fn behind(front: isize) -> isize {
    if front != 0 && front == HOLDER.load(Relaxed) {
        BEFORE.load(Relaxed)
    } else {
        front
    }
}

pub fn foreground_changed() {
    let thread = THREAD.load(Relaxed);
    if thread != 0 {
        let _ = unsafe { PostThreadMessageW(thread, REFRESH, WPARAM(0), LPARAM(0)) };
    }
}

fn give_back() {
    let before = BEFORE.swap(0, Relaxed);
    unsafe {
        if before != 0 && GetForegroundWindow().0 as isize == HOLDER.load(Relaxed) {
            let _ = SetForegroundWindow(HWND(before as _));
        }
    }
}

fn pass_through(v: VIRTUAL_KEY, down: bool, verdict: &Verdict) -> bool {
    match v {
        VK_LWIN | VK_RWIN | VK_MENU | VK_LMENU | VK_RMENU => !down && verdict.key.is_none(),
        VK_SHIFT | VK_LSHIFT | VK_RSHIFT | VK_CONTROL | VK_LCONTROL | VK_RCONTROL => false,
        _ => down && !verdict.swallow,
    }
}

pub(super) fn after_key(v: VIRTUAL_KEY, down: bool, verdict: &Verdict) {
    if BEFORE.load(Relaxed) != 0 && pass_through(v, down, verdict) {
        // Win+E, Alt+F4 etc. still belong to the original foreground.
        give_back();
    }
}

fn wanted(key: VIRTUAL_KEY, win: bool, their_start: bool, alt_tab: bool) -> bool {
    // The helper can see the complete press. Grabbing the modifier here would
    // steal focus mid-chord and race its Win release or Alt+Tab handling.
    if elevated::running() {
        return false;
    }
    match key {
        VK_LWIN | VK_RWIN => win && !their_start,
        VK_MENU => alt_tab,
        _ => false,
    }
}

fn pressed(key: VIRTUAL_KEY, now: u32) -> Machine {
    let mut machine = Machine::default();
    machine.step(key.0, true, &On::default(), now, false);
    machine
}

pub(super) struct Shortcuts {
    window: HWND,
    registered: [bool; SHORTCUTS.len()],
}

impl Shortcuts {
    pub(super) fn new() -> Self {
        let mut this = Self { window: HWND::default(), registered: [false; SHORTCUTS.len()] };
        this.refresh();
        this
    }

    fn refresh(&mut self) {
        let front = unsafe { GetForegroundWindow() };
        if front == self.window && !front.is_invalid() {
            return;
        }
        let id = wins::pid(front);
        let eligible = !elevated::running() && id != 0 && id != std::process::id() && wins::token_elevated(id) == Some(true) && !wins::elevated(std::process::id()) && !wins::front_is_locked();
        if eligible && self.window.is_invalid() {
            unsafe {
                let Ok(h) = CreateWindowExW(WS_EX_TOOLWINDOW, w!("STATIC"), None, WS_POPUP, -32000, -32000, 1, 1, None, None, None, None) else { return };
                let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
                self.window = h;
                HOLDER.store(h.0 as isize, Relaxed);
            }
        }
        for (i, (mods, key)) in SHORTCUTS.into_iter().enumerate() {
            let on = eligible && wanted(key, WIN.load(Relaxed), THEIR_START.load(Relaxed), ALT_TAB.load(Relaxed));
            let id = i as i32 + 1;
            if on && !self.registered[i] {
                self.registered[i] = unsafe { RegisterHotKey(None, id, mods | MOD_NOREPEAT, key.0 as u32) }.is_ok();
            } else if !on && self.registered[i] {
                let _ = unsafe { UnregisterHotKey(None, id) };
                self.registered[i] = false;
            }
        }
    }

    fn begin(&self, key: VIRTUAL_KEY) {
        if !wanted(key, WIN.load(Relaxed), THEIR_START.load(Relaxed), ALT_TAB.load(Relaxed)) || !held(&[key]) || held(&[VK_CONTROL]) {
            return;
        }
        let front = unsafe { GetForegroundWindow() };
        if front == self.window || self.window.is_invalid() || wins::token_elevated(wins::pid(front)) != Some(true) {
            return;
        }
        BEFORE.store(front.0 as isize, Relaxed);
        unsafe {
            let _ = SetForegroundWindow(self.window);
            if GetForegroundWindow() != self.window || !held(&[key]) {
                return give_back();
            }
            // A release lost during a focus change must never leave an empty window active.
            SetTimer(Some(self.window), 1, 80, None);
        }
        STATE.with_borrow_mut(|(m, _)| *m = pressed(key, unsafe { GetTickCount64() } as u32));
        if key != VK_MENU {
            // The registered press was already seen by Windows. Cancel native Start
            // now, before a shortcut can move the foreground again.
            mask_key();
        }
    }

    pub(super) fn message(&mut self, msg: &MSG) {
        match msg.message {
            REFRESH => self.refresh(),
            WM_HOTKEY => self.begin(VIRTUAL_KEY((msg.lParam.0 >> 16) as u16)),
            WM_TIMER if msg.hwnd == self.window => unsafe {
                if GetForegroundWindow() != self.window || !held(&[VK_MENU, VK_LWIN, VK_RWIN]) {
                    let _ = KillTimer(Some(self.window), 1);
                    give_back();
                }
            },
            _ => {}
        }
    }
}

impl Drop for Shortcuts {
    fn drop(&mut self) {
        give_back();
        HOLDER.store(0, Relaxed);
        for (i, &registered) in self.registered.iter().enumerate() {
            if registered {
                let _ = unsafe { UnregisterHotKey(None, i as i32 + 1) };
            }
        }
        if !self.window.is_invalid() {
            let _ = unsafe { DestroyWindow(self.window) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_win_uses_the_regular_shortcut_rules() {
        let on = On { win: true, ..Default::default() };
        for key in [VK_LWIN, VK_RWIN] {
            assert!(!wanted(key, true, true, true));
            assert!(!wanted(key, false, false, true));
            assert!(wanted(key, true, false, false));
            let release = pressed(key, 1).step(key.0, false, &on, 2, false);
            assert_eq!(release.key, Some(Key::Win));
            assert!(release.mask && !pass_through(key, false, &release));
            let mut chord = pressed(key, 1);
            assert!(pass_through(VK_E, true, &chord.step(VK_E.0, true, &on, 2, false)));
            assert_eq!(chord.step(key.0, false, &on, 3, false).key, None);
        }
    }

    #[test]
    fn registered_alt_switches_both_ways_and_releases_other_chords() {
        assert!(!wanted(VK_MENU, true, false, false));
        assert!(wanted(VK_MENU, false, true, true));
        for shift in [false, true] {
            let mut on = On { alt_tab: true, ..Default::default() };
            let mut m = pressed(VK_MENU, 1);
            m.agree(VK_TAB.0, Held { alt: true, shift, ctrl: false, win: false }, 2);
            let tab = m.step(VK_TAB.0, true, &on, 2, false);
            assert_eq!(tab.key, Some(Key::Switch(shift)));
            assert!(tab.swallow && !pass_through(VK_TAB, true, &tab));
            on.switching = true;
            assert_eq!(m.step(VK_LMENU.0, false, &on, 3, false).key, Some(Key::SwitchDone));
        }
        let mut m = pressed(VK_MENU, 1);
        assert!(pass_through(VK_F4, true, &m.step(VK_F4.0, true, &On::default(), 2, false)));
        assert!(pass_through(VK_RMENU, false, &Verdict::default()));
        assert!(!pass_through(VK_LSHIFT, true, &Verdict::default()));
    }
}
