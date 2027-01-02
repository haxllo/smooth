//! Alt+Tab: live pictures of every window, filtered by typing.
use crate::state::*;
use crate::ui::*;
use smooth_core::i18n::tr;
use smooth_core::rect;

const PAD: f32 = 16.0;
const HEAD: f32 = 32.0;
const MIN_WIDTH: f32 = 96.0;

// On a small logical screen shrink the header and margins with the preview.
// A fixed header would use up the entire row with many windows open.
fn scale(width: f32) -> f32 {
    (width / MIN_WIDTH).min(1.0)
}

fn height(width: f32) -> f32 {
    width / 1.6 + HEAD * scale(width)
}

/// Columns and tile size for `n` windows on this screen.
fn grid(n: usize, ctx: Ctx) -> (usize, f32, f32) {
    let n = n.max(1);
    let room = ((ctx.w * 0.86 - 2.0 * PAD).max(1.0), (ctx.h * 0.74 - 2.0 * PAD).max(1.0));
    let min_height = height(MIN_WIDTH);
    let tile = |cols: usize| {
        let row = room.1 / n.div_ceil(cols) as f32;
        let w = if row < min_height { row * MIN_WIDTH / min_height } else { (row - HEAD) * 1.6 };
        (room.0 / cols as f32).min(330.0).min(w)
    };
    // Try extra columns only when nine would already force compact tiles.
    let full_rows = (room.1 / min_height).max(1.0) as usize;
    let columns = 1..=n.min(9.max(n.div_ceil(full_rows)));
    // Allow a small reduction in tile width to avoid an unnecessarily tall grid.
    // E.g. nine windows on a 1920x1080 screen fit 5+4 almost as large as 3+3+3.
    let most = columns.clone().map(tile).fold(0.0, f32::max);
    let shape = |cols: usize| {
        let rows = n.div_ceil(cols);
        let w = tile(cols);
        let wide = cols as f32 * w / (rows as f32 * height(w));
        let empty = (cols * rows - n) as f32 / cols as f32;
        (wide / 2.6).ln().abs() + 0.75 * empty
    };
    let cols = columns.filter(|c| tile(*c) >= most * 0.95).min_by(|a, b| shape(*a).total_cmp(&shape(*b))).unwrap_or(1);
    let w = tile(cols);
    (cols, w, height(w))
}

/// Column and row of the `i`th of `n` windows. A last row that is not full stands in the middle.
fn cell(i: usize, n: usize, cols: usize) -> (f32, f32) {
    let row = i / cols;
    let free = cols - (n - row * cols).min(cols);
    ((i % cols) as f32 + free as f32 / 2.0, row as f32)
}

/// Follow the nearest column into the row above or below, including a short
/// centred row. The filter and close buttons are not window positions.
pub(super) fn step(n: usize, selected: usize, ctx: Ctx, down: bool) -> isize {
    if selected >= n {
        return 0;
    }
    let (cols, _, _) = grid(n, ctx);
    let (x, _) = cell(selected, n, cols);
    let row = selected / cols;
    let row = if down { row + 1 } else { row.saturating_sub(1) };
    (row * cols..((row + 1) * cols).min(n)).min_by(|&a, &b| (cell(a, n, cols).0 - x).abs().total_cmp(&(cell(b, n, cols).0 - x).abs())).map_or(0, |i| i as isize - selected as isize)
}

pub(super) fn size(st: &State, ctx: Ctx) -> (f32, f32) {
    let n = st.switch.len();
    let filter = if st.draft(Field::Filter).is_empty() { 0.0 } else { 40.0 };
    if n == 0 {
        return (380.0, 130.0 + filter);
    }
    let (cols, w, h) = grid(n, ctx);
    ((cols as f32 * w + 2.0 * PAD).max(260.0), n.div_ceil(cols) as f32 * h + 2.0 * PAD + filter)
}

pub(super) fn draw(ui: &mut Ui) {
    let (st, c) = (ui.st, ui.c);
    let mut a = ui.p.area().inset(PAD, PAD);
    let filtering = !st.draft(Field::Filter).is_empty();
    if filtering {
        let mut f = a.cut_top(34.0);
        a.cut_top(6.0);
        ui.p.icon(g::SEARCH, f.cut_left(28.0), 14.0, c.dim);
        ui.edit(f, Field::Filter, "", 14.0);
    }
    if st.switch.is_empty() {
        return ui.empty(a, g::WINDOW, tr("No windows"), if filtering { tr("Nothing matches") } else { "" });
    }
    let (cols, w, h) = grid(st.switch.len(), ui.ctx);
    let k = scale(w);
    let left = a.cx() - cols as f32 * w / 2.0;
    for (i, hwnd) in st.switch.iter().enumerate() {
        let Some(win) = st.wins.iter().find(|x| x.hwnd == *hwnd) else { continue };
        let id = st.owner.get(hwnd).cloned().unwrap_or_default();
        let (x, y) = cell(i, st.switch.len(), cols);
        let r = rect(left + x * w, a.y + y * h, w, h).inset(4.0 * k, 4.0 * k);
        let on = i == st.selected;
        if on {
            ui.out.ring = Some((r, 16.0 * k));
        }
        let s = ui.spot(r, &win.title, 16.0 * k, Act::Window(*hwnd));
        s.role = Role::Radio(on);
        // Where pointing does not choose, it still has to show what a click would hit.
        s.glow = st.cfg.switcher.by_click.then_some(16.0 * k);
        let mut t = rect(r.x + 10.0 * k, r.y + 5.0 * k, r.w - 14.0 * k, 22.0 * k);
        ui.picture(&IconRef::App(id.clone()), t.cut_left(18.0 * k).center(17.0 * k, 17.0 * k));
        t.cut_left(7.0 * k);
        let close = t.cut_right(24.0 * k).center(24.0 * k, 24.0 * k);
        ui.p.icon(g::CLOSE, close, 15.0 * k, c.dim);
        let label = format!("{} {}", tr("Close"), win.title);
        let button = ui.spot(close, &label, close.h / 2.0, Act::CloseWindow(*hwnd));
        button.tip = Some(label);
        ui.text(&win.title, t, 12.0 * k, if on { 600 } else { 400 }, if on { c.text } else { c.dim });
        let shot = rect(r.x + 7.0 * k, r.y + 30.0 * k, r.w - 14.0 * k, r.h - 37.0 * k);
        ui.plate(shot, 11.0 * k, c.card);
        if win.minimized {
            // The window manager keeps the last picture of it, which covers this. One that was never open has none.
            ui.picture(&IconRef::App(id), shot.center(48.0 * k, 48.0 * k));
        }
        ui.out.thumbs.push((*hwnd, shot));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arrows_follow_the_closest_column_in_a_centred_row() {
        let ctx = Ctx { apps: 0, monitor: 0, w: 1920.0, h: 1080.0 };
        assert_eq!(step(0, 0, ctx, true), 0);
        assert_eq!(step(9, 2, ctx, false), 0);
        assert_eq!(step(9, 0, ctx, true), 5);
        assert_eq!(step(9, 4, ctx, true), 4);
        assert_eq!(step(9, 5, ctx, false), -5);
        assert_eq!(step(9, 8, ctx, true), 0);
        assert_eq!(step(8, 6, ctx, false), -4);
    }

    #[test]
    fn dense_grid_keeps_room_for_live_pictures_on_scaled_displays() {
        for (w, h) in [(640.0, 360.0), (800.0, 450.0), (768.0, 1024.0)] {
            let ctx = Ctx { apps: 0, monitor: 0, w, h };
            for n in [40usize, 60, 90, 144] {
                let (cols, tw, th) = grid(n, ctx);
                assert!(tw - 22.0 * scale(tw) > 18.0 && th - 45.0 * scale(tw) > 10.0);
                assert!(cols as f32 * tw + 2.0 * PAD <= w && n.div_ceil(cols) as f32 * th + 2.0 * PAD + 40.0 <= h);
            }
        }
    }

    #[test]
    fn any_number_of_windows_fits_the_screen() {
        for (w, h) in [(1920.0, 1080.0), (1366.0, 768.0), (1080.0, 1920.0), (2560.0, 1440.0)] {
            let ctx = Ctx { apps: 0, monitor: 0, w, h };
            for n in 1..60 {
                let (cols, tw, th) = grid(n, ctx);
                assert!(cols as f32 * tw + 2.0 * PAD <= w && n.div_ceil(cols) as f32 * th + 2.0 * PAD <= h * 0.8, "{n} on {w}x{h}");
                assert!(tw > 40.0, "{n} on {w}x{h}: {tw}");
            }
        }
    }

    #[test]
    fn a_short_last_row_stands_in_the_middle() {
        let cells = |n, cols| (0..n).map(|i| cell(i, n, cols)).collect::<Vec<_>>();
        assert_eq!(cells(5, 3), [(0.0, 0.0), (1.0, 0.0), (2.0, 0.0), (0.5, 1.0), (1.5, 1.0)]);
        assert_eq!(cells(4, 2), [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)]);
        assert_eq!(cells(1, 1), [(0.0, 0.0)]);
    }

    #[test]
    fn nine_windows_use_two_centered_rows_on_landscape_screens() {
        for (w, h) in [(1920.0, 1080.0), (1366.0, 768.0), (2560.0, 1440.0), (3840.0, 2160.0)] {
            let ctx = Ctx { apps: 0, monitor: 0, w, h };
            assert_eq!(grid(8, ctx).0, 4);
            let (cols, tw, th) = grid(9, ctx);
            assert_eq!(cols, 5);
            assert_eq!(cell(5, 9, cols), (0.5, 1.0));
            assert_eq!(cell(8, 9, cols), (3.5, 1.0));
            assert!(cols as f32 * tw + 2.0 * PAD <= w * 0.86 + 0.01);
            assert!(2.0 * th + 2.0 * PAD <= h * 0.74 + 0.01);
            assert_eq!(grid(10, ctx).0, 5);
        }
    }

    #[test]
    fn wide_rather_than_tall() {
        let ctx = Ctx { apps: 10, monitor: 1, w: 1920.0, h: 1080.0 };
        let cols = |n| grid(n, ctx).0;
        assert_eq!((cols(1), cols(2), cols(3), cols(4)), (1, 2, 3, 2));
        assert_eq!((cols(5), cols(6), cols(7), cols(8), cols(9)), (3, 3, 4, 4, 5));
    }
}
