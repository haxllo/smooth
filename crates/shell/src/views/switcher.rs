//! Alt+Tab: a carousel of live pictures or a grid of all windows.
mod grid;

use crate::state::*;
use crate::ui::*;
use smooth_core::color::Color;
use smooth_core::config::SwitcherLayout;
use smooth_core::i18n::tr;
use smooth_core::{rect, Rect};

const PAD: f32 = 12.0;
const CLOSE_H: f32 = 34.0;
const FILTER_H: f32 = 40.0;
const LABEL_GAP: f32 = 20.0;
pub const LABEL_H: f32 = 38.0;

/// Width and height of the selected window's preview. Most normal and
/// maximized windows measure 16:9 (the live sample ranged 1.59-1.87).
fn cards(ctx: Ctx) -> (f32, f32) {
    let w = (ctx.w * 0.225).min(ctx.h * 0.4).min(640.0);
    (w, w * 9.0 / 16.0)
}

/// Size of the switcher surface for `n` windows.
fn panel_size(n: usize, filter: bool, ctx: Ctx) -> (f32, f32) {
    let extra = if filter { FILTER_H } else { 0.0 };
    if n == 0 {
        return (420.0f32.min(ctx.w - 24.0), 130.0 + extra);
    }
    let (bw, bh) = cards(ctx);
    let w = (bw * 3.54 + 2.0 * PAD).min(ctx.w - 24.0);
    let h = extra + CLOSE_H + bh + LABEL_GAP + LABEL_H + PAD;
    (w, h)
}

pub fn size(st: &State, ctx: Ctx) -> (f32, f32) {
    match st.cfg.switcher.layout {
        SwitcherLayout::Carousel => panel_size(st.switch.len(), !st.draft(Field::Filter).is_empty(), ctx),
        SwitcherLayout::Grid => grid::size(st, ctx),
    }
}

pub fn vertical_step(st: &State, ctx: Ctx, down: bool) -> isize {
    match st.cfg.switcher.layout {
        SwitcherLayout::Carousel => {
            if down {
                1
            } else {
                -1
            }
        }
        SwitcherLayout::Grid => grid::step(st.switch.len(), st.selected, ctx, down),
    }
}

/// Keep a gap between adjacent DWM pictures even midway through a turn.
fn place(center: (f32, f32), bw: f32, bh: f32, off: f32) -> Rect {
    let a = off.abs();
    let (dx, scale) = if a <= 1.0 {
        (0.88 * a, 1.0 - 0.32 * a)
    } else if a <= 2.0 {
        (0.88 + 0.61 * (a - 1.0), 0.68 - 0.22 * (a - 1.0))
    } else {
        let t = (a - 2.0) * 2.0;
        (1.49 + 0.25 * t, 0.46 * (1.0 - t))
    };
    let (w, h) = (bw * scale, bh * scale);
    let lift = (1.0 - scale) * bh * 0.12;
    rect(center.0 - w / 2.0 + dx * bw * off.signum(), center.1 - h / 2.0 + lift, w, h)
}

pub fn draw(ui: &mut Ui) {
    let (st, c) = (ui.st, ui.c);
    let area = ui.p.area();
    st.switch_pill.set(None);
    if st.cfg.switcher.layout == SwitcherLayout::Grid {
        return grid::draw(ui);
    }
    let filter = !st.draft(Field::Filter).is_empty();
    let mut top = CLOSE_H;
    if filter {
        let mut f = rect(area.x, area.y + 2.0, area.w, 34.0).center((area.w - 2.0 * PAD).min(420.0), 34.0);
        ui.highlight(f, 17.0, c.solid.alpha(0.92));
        f = f.inset(12.0, 0.0);
        ui.p.icon(g::SEARCH, f.cut_left(18.0), 13.0, c.dim);
        f.cut_left(6.0);
        ui.edit(f, Field::Filter, "", 14.0);
        top += FILTER_H;
    }
    let n = st.switch.len();
    if n == 0 {
        let a = rect(area.x + PAD, area.y + top, area.w - 2.0 * PAD, area.bottom() - area.y - top - PAD);
        return ui.empty(a, g::WINDOW, tr("No windows"), if filter { tr("Nothing matches") } else { "" });
    }
    let (bw, bh) = cards(ui.ctx);
    let center = (area.cx(), area.y + top + bh / 2.0);
    let mut cards = st.window_wheel.visible(n);
    cards.sort_unstable_by_key(|c| c.0);
    for (i, off) in cards {
        let hwnd = st.switch[i];
        let Some(win) = st.wins.iter().find(|x| x.hwnd == hwnd) else { continue };
        let r = place(center, bw, bh, off);
        if r.h < 4.0 {
            continue;
        }
        let id = st.owner.get(&hwnd).cloned().unwrap_or_default();
        let chosen = i == st.selected;
        let focus = (1.0 - off.abs()).max(0.0);
        // DWM paints above this layer, so the rim and the app badges sit outside its bounds.
        for j in 1..=4 {
            let depth = j as f32 * (1.0 + focus);
            ui.p.fill(r.inset(-depth, -depth).offset(0.0, depth * 0.6), 9.0 + depth, Color::BLACK.alpha(0.055));
        }
        if chosen {
            ui.p.stroke(r.inset(-4.0, -4.0), 13.0, 2.5, c.accent);
        } else if st.pointed == Some(hwnd) {
            ui.p.stroke(r.inset(-3.0, -3.0), 12.0, 1.5, c.text.alpha(0.85));
        } else {
            ui.p.stroke(r.inset(-1.0, -1.0), 10.0, 1.0, Color::WHITE.alpha(0.35));
        }
        if win.minimized {
            // Show the app icon on a themed glass card. DWM's last picture of a
            // minimized window is requested too and covers this when available.
            ui.highlight(r, 9.0, c.solid.alpha(if c.dark { 0.62 } else { 0.78 }));
            let side = (r.h * 0.30).min(r.w * 0.30).max(24.0);
            ui.picture(&IconRef::App(id.clone()), r.center(side, side));
        }
        ui.out.thumbs.push((hwnd, r));
        let s = ui.spot(r, &win.title, 12.0, Act::Window(hwnd));
        s.role = Role::Radio(i == st.selected);
        s.glow = None;
        // Keep the close button above DWM's picture. Shrink with the card at the ends of a turn.
        let width = r.w.min(30.0);
        let b = rect(r.right() - width, r.y - CLOSE_H, width, CLOSE_H);
        let k = width / 30.0;
        let dot = b.center(26.0 * k, 26.0 * k).offset(0.0, -2.0);
        ui.highlight(dot, 13.0 * k, c.solid.alpha(0.94));
        ui.p.icon(g::CLOSE, dot, 14.0 * k, c.text);
        ui.spot(b, &format!("{} {}", tr("Close"), win.title), 14.0 * k, Act::CloseWindow(hwnd));
        let badge = (off.abs().min(1.0) * 30.0).min(r.w * 0.35);
        if badge >= 10.0 && !id.is_empty() {
            let b = rect(r.cx() - badge / 2.0, r.bottom() + 8.0, badge, badge);
            ui.highlight(b, badge * 0.5, c.solid.alpha(0.88));
            ui.p.stroke(b, badge * 0.5, 1.0, c.line);
            ui.picture(&IconRef::App(id), b.inset(badge * 0.18, badge * 0.18));
        }
    }

    // Pin the caption below the whole strip. It stays legible even when key repeat
    // moves the selected window several places ahead of the pictures.
    let Some(hwnd) = st.switch.get(st.selected) else { return };
    let Some(win) = st.wins.iter().find(|w| w.hwnd == *hwnd) else { return };
    let id = st.owner.get(hwnd).cloned().unwrap_or_default();
    let name = st.app_name(&id);
    let title = if name.is_empty() || win.title.contains(&name) {
        win.title.clone()
    } else if win.title.is_empty() {
        name
    } else {
        format!("{name}  ·  {}", win.title)
    };
    let count = format!("{} / {n}", st.selected + 1);
    let counter = if n > 1 { ui.p.measure(&count, 12.0, 600).ceil() + 22.0 } else { 0.0 };
    let icon = if id.is_empty() { 0.0 } else { 28.0 };
    let pw = (ui.p.measure(&title, 13.0, 600).ceil() + icon + counter + 28.0).min(area.w - PAD * 2.0).min(540.0);
    let pill = rect(center.0 - pw / 2.0, center.1 + bh / 2.0 + LABEL_GAP, pw, LABEL_H);
    // The live lens draws the frosted capsule under this content when it is running.
    st.switch_pill.set(Some(pill));
    if !st.lens_live.get() {
        ui.p.fill(pill.inset(-2.0, -2.0), LABEL_H / 2.0 + 2.0, Color::BLACK.alpha(0.12));
        ui.p.fill(pill, LABEL_H / 2.0, c.solid.alpha(if c.dark { 0.86 } else { 0.90 }));
        ui.p.stroke(pill, LABEL_H / 2.0, 1.0, c.line);
    }
    let mut row = pill.inset(14.0, 0.0);
    if icon > 0.0 {
        ui.picture(&IconRef::App(id), row.cut_left(icon).center(20.0, 20.0).offset(-4.0, 0.0));
    }
    if n > 1 {
        let tail = row.cut_right(counter);
        ui.p.fill(rect(tail.x + 10.0, tail.cy() - 7.0, 1.0, 14.0), 0.5, c.line);
        ui.right(&count, tail, 12.0, 600, c.dim);
    }
    ui.text(&title, row, 13.0, 600, c.text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neighbouring_live_pictures_never_obscure_each_other() {
        for step in -250..=150 {
            let d = step as f32 / 100.0;
            let a = place((0.0, 0.0), 400.0, 225.0, d);
            let b = place((0.0, 0.0), 400.0, 225.0, d + 1.0);
            assert!(a.right() + 6.0 < b.x, "{d}");
        }
    }

    /// Draw the windows given as (window, app, minimized), and say which have a live picture.
    fn drawn(st: &mut State, windows: &[(isize, &str, bool)]) -> Vec<isize> {
        out(st, windows).thumbs.iter().map(|t| t.0).collect()
    }
    fn queue() -> windows::System::DispatcherQueueController {
        use windows::Win32::System::WinRT::*;
        // The compositor wants one on its thread.
        let queue = DispatcherQueueOptions { dwSize: size_of::<DispatcherQueueOptions>() as u32, threadType: DQTYPE_THREAD_CURRENT, apartmentType: DQTAT_COM_STA };
        unsafe { CreateDispatcherQueueController(queue) }.unwrap()
    }
    fn out(st: &mut State, windows: &[(isize, &str, bool)]) -> Out {
        let _queue = queue();
        let gfx = smooth_compose::Gfx::new().unwrap();
        out_with(&gfx, st, windows)
    }
    fn out_with(gfx: &smooth_compose::Gfx, st: &mut State, windows: &[(isize, &str, bool)]) -> Out {
        for &(hwnd, id, minimized) in windows {
            st.wins.push(smooth_platform::wins::Win { hwnd, title: "Files".into(), aumid: id.into(), exe: String::new(), pid: 1, minimized, monitor: 0 });
            st.owner.insert(hwnd, id.into());
            st.switch.push(hwnd);
        }
        let st = &*st;
        let ctx = Ctx { apps: 0, monitor: 0, w: 1920.0, h: 1080.0 };
        let (w, h) = size(st, ctx);
        let mut out = Out::default();
        gfx.offscreen(w.ceil() as u32, h.ceil() as u32, 1.0, |p| {
            p.inner(rect(0.0, 0.0, w, h), |p| {
                let mut ui = Ui::new(p, st, ctx);
                draw(&mut ui);
                out = ui.done();
            })
        })
        .unwrap();
        out
    }
    fn state() -> State {
        let look = smooth_platform::util::SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "en", accent: None };
        State::new(Default::default(), look)
    }
    #[test]
    fn minimized_windows_have_a_picture_too() {
        assert_eq!(drawn(&mut state(), &[(1, "", false), (2, "", true)]), [1, 2]);
    }
    #[test]
    fn close_buttons_stay_in_place_with_or_without_hover() {
        let _queue = queue();
        let gfx = smooth_compose::Gfx::new().unwrap();
        for layout in SwitcherLayout::ALL {
            let buttons = |pointed| {
                let mut st = state();
                st.cfg.switcher.layout = *layout;
                st.pointed = pointed;
                let result = out_with(&gfx, &mut st, &[(1, "", false), (2, "", true)]);
                let buttons: Vec<_> = result
                    .spots
                    .iter()
                    .filter_map(|s| match s.act {
                        Act::CloseWindow(hwnd) => Some((hwnd, s.r)),
                        _ => None,
                    })
                    .collect();
                assert_eq!(buttons.len(), result.thumbs.len());
                for ((hwnd, button), (window, picture)) in buttons.iter().zip(&result.thumbs) {
                    assert_eq!(hwnd, window);
                    assert!(button.bottom() <= picture.y + 0.01);
                    let hit = result.spots.iter().rev().find(|s| s.r.contains(button.cx(), button.cy())).unwrap();
                    assert!(matches!(hit.act, Act::CloseWindow(id) if id == *window));
                }
                buttons
            };
            let initial = buttons(None);
            assert_eq!(initial.len(), 2);
            assert_eq!(initial, buttons(Some(1)));
            assert_eq!(initial, buttons(Some(2)));
        }
    }
    #[test]
    fn grid_exposes_every_preview_and_keeps_the_filter_out_of_navigation() {
        let mut st = state();
        st.cfg.switcher.layout = SwitcherLayout::Grid;
        st.cfg.switcher.by_click = true;
        st.selected = 4;
        st.pointed = Some(3);
        st.drafts.entry(Field::Filter).or_default().insert("files");
        let windows: Vec<_> = (1..=9).map(|i| (i, "files", i == 7)).collect();
        let result = out(&mut st, &windows);
        assert_eq!(result.thumbs.iter().map(|t| t.0).collect::<Vec<_>>(), (1..=9).collect::<Vec<_>>());
        let tiles: Vec<_> = result.spots.iter().filter(|s| matches!(s.act, Act::Window(_))).collect();
        assert_eq!(tiles.len(), 9);
        assert_eq!(result.ring.unwrap().0, tiles[4].r);
        assert!(tiles.iter().all(|s| s.glow.is_some()));
        assert_eq!(result.spots.iter().filter(|s| matches!(s.act, Act::CloseWindow(_))).count(), 9);
        assert!(st.switch_pill.get().is_none());
        let ctx = Ctx { apps: 0, monitor: 0, w: 1920.0, h: 1080.0 };
        assert_eq!(vertical_step(&st, ctx, true), 4);
        st.cfg.switcher.layout = SwitcherLayout::Carousel;
        assert_eq!(vertical_step(&st, ctx, true), 1);
    }

    #[test]
    fn carousel_limits_live_pictures_and_keeps_their_original_window_ids() {
        let mut st = state();
        let windows: Vec<_> = (1..=12).map(|i| (i, "files", false)).collect();
        assert_eq!(drawn(&mut st, &windows), [1, 2, 3, 11, 12]);
        assert!(st.switch_pill.get().is_some());
    }

    #[test]
    fn a_chosen_icon_is_shown_here_too() {
        let mut st = state();
        st.cfg.bar.icons.insert("a".into(), r"C:\a.png".into());
        drawn(&mut st, &[(1, "a", false), (2, "b", false)]);
        let mut asked: Vec<String> = st.wanted.borrow_mut().drain().collect();
        asked.sort();
        assert_eq!(asked, [r"C:\a.png", "a", "b"], "its own one as well, until the chosen one is there");
    }

    #[test]
    fn any_number_of_windows_fits_the_screen() {
        for (w, h) in [(1920.0, 1080.0), (1366.0, 768.0), (1080.0, 1920.0), (2560.0, 1440.0)] {
            let ctx = Ctx { apps: 0, monitor: 0, w, h };
            for n in 1..60 {
                for filter in [false, true] {
                    let (pw, ph) = panel_size(n, filter, ctx);
                    assert!(pw <= w - 24.0 && ph < h, "{n} on {w}x{h}: {pw}x{ph}");
                }
            }
        }
    }
}
