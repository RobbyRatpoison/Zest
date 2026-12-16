//! Gamepad cursor movement over cards. Pure functions: the callers supply card positions and act on the answer.

use crate::gamepad::Nav;

/// Library grid: rows of `(first index, count)`; the cursor is a game index. Up/Down keep the column (clamped to a short last row),
/// Left/Right step one card and wrap to the neighbouring row, page moves `page_rows` rows.
pub fn grid_move(rows: &[(usize, usize)], cur: usize, dir: Nav, page_rows: usize) -> usize {
    let Some(ri) = rows.iter().position(|&(f, c)| cur >= f && cur < f + c) else { return rows.first().map_or(0, |r| r.0) };
    let (first, count) = rows[ri];
    let col = cur - first;
    let to_row = |r: usize| { let (f, c) = rows[r]; f + col.min(c.saturating_sub(1)) };
    match dir {
        Nav::Left => if col > 0 { cur - 1 } else if ri > 0 { rows[ri - 1].0 + rows[ri - 1].1 - 1 } else { cur },
        Nav::Right => if col + 1 < count { cur + 1 } else if ri + 1 < rows.len() { rows[ri + 1].0 } else { cur },
        Nav::Up => if ri > 0 { to_row(ri - 1) } else { cur },
        Nav::Down => if ri + 1 < rows.len() { to_row(ri + 1) } else { cur },
        Nav::PagePrev => to_row(ri.saturating_sub(page_rows.max(1))),
        Nav::PageNext => to_row((ri + page_rows.max(1)).min(rows.len() - 1)),
        _ => cur,
    }
}

/// The scroll offset that brings a row (top, height) into a viewport of `view_h` starting at `scroll`, moving as little as possible.
pub fn scroll_into_view(scroll: f32, view_h: f32, top: f32, h: f32, margin: f32) -> f32 {
    if top - margin < scroll { (top - margin).max(0.0) } else if top + h + margin > scroll + view_h { top + h + margin - view_h } else { scroll }
}

/// Free-form cards (Home shelves, Pick 6): the nearest card in the direction pressed. A candidate must lie beyond the current card's
/// edge on that side; the score is the distance along the direction plus twice the sideways offset, so a card straight ahead beats a
/// nearer one off to the side. `None` when nothing lies that way. Rects are (x, y, w, h).
pub fn nearest(cards: &[(i64, [f32; 4])], cur: i64, dir: Nav) -> Option<i64> {
    let c = cards.iter().find(|c| c.0 == cur)?.1;
    let (cx, cy) = (c[0] + c[2] / 2.0, c[1] + c[3] / 2.0);
    // First choice: a card in the same row (for Left/Right) or column (Up/Down), so a wide neighbour on the row above or below can never
    // beat the card straight across; the nearest of those wins.
    let horizontal = matches!(dir, Nav::Left | Nav::Right);
    let overlaps = |r: &[f32; 4]| if horizontal { r[1] < c[1] + c[3] && c[1] < r[1] + r[3] } else { r[0] < c[0] + c[2] && c[0] < r[0] + r[2] };
    let ahead = |r: &[f32; 4]| { let (ox, oy) = (r[0] + r[2] / 2.0, r[1] + r[3] / 2.0); match dir { Nav::Right => ox > cx, Nav::Left => ox < cx, Nav::Down => oy > cy, Nav::Up => oy < cy, _ => false } };
    let dist = |r: &[f32; 4]| if horizontal { ((r[0] + r[2] / 2.0) - cx).abs() } else { ((r[1] + r[3] / 2.0) - cy).abs() };
    let same_line = cards.iter().filter(|o| o.0 != cur && overlaps(&o.1) && ahead(&o.1))
        .min_by(|a, b| dist(&a.1).partial_cmp(&dist(&b.1)).unwrap()).map(|x| x.0);
    if same_line.is_some() { return same_line; }
    cards.iter().filter(|o| o.0 != cur).filter_map(|&(id, r)| {
        let (ox, oy) = (r[0] + r[2] / 2.0, r[1] + r[3] / 2.0);
        let (along, side) = match dir {
            Nav::Right => (ox - cx, (oy - cy).abs()), Nav::Left => (cx - ox, (oy - cy).abs()),
            Nav::Down => (oy - cy, (ox - cx).abs()), Nav::Up => (cy - oy, (ox - cx).abs()),
            _ => return None,
        };
        // beyond the edge on that side (centres compared against half sizes keeps cards of different shapes honest)
        let half = if matches!(dir, Nav::Left | Nav::Right) { c[2] / 2.0 } else { c[3] / 2.0 };
        if along < half * 0.5 { return None; }
        Some((id, along + 2.0 * side))
    }).min_by(|a, b| a.1.partial_cmp(&b.1).unwrap()).map(|x| x.0)
}

/// A dialog with a column of its own on the right (the Edit dialog's artwork): the rows of the two sides do not line up, so moving by
/// rows jumped out of the column going down and found nothing going sideways. Returns the control (an index into `others`) the press
/// goes to, or `None` to leave it to the usual rules. Rects are (x, y, w, h); `column` is the area the column's controls lie in.
pub fn column_step(cur: [f32; 4], others: &[[f32; 4]], column: [f32; 4], dir: Nav) -> Option<usize> {
    let mid = |r: &[f32; 4]| (r[0] + r[2] / 2.0, r[1] + r[3] / 2.0);
    let inside = |r: &[f32; 4]| { let (x, y) = mid(r); x >= column[0] && x <= column[0] + column[2] && y >= column[1] && y <= column[1] + column[3] };
    let (cx, cy) = mid(&cur);
    let same_row = |r: &[f32; 4]| (mid(r).1 - cy).abs() < (r[3].min(cur[3])) / 2.0;
    // the closest by height, then across
    let by_height = |keep: &dyn Fn(&[f32; 4]) -> bool| others.iter().enumerate().filter(|(_, r)| keep(r))
        .min_by(|a, b| { let k = |r: &[f32; 4]| ((mid(r).1 - cy).abs(), (mid(r).0 - cx).abs()); k(a.1).partial_cmp(&k(b.1)).unwrap_or(std::cmp::Ordering::Equal) }).map(|x| x.0);
    let level_with_column = cy >= column[1] && cy <= column[1] + column[3];
    match (inside(&cur), dir) {
        (true, Nav::Down) => by_height(&|r| inside(r) && mid(r).1 > cy && !same_row(r)),
        (true, Nav::Up) => by_height(&|r| inside(r) && mid(r).1 < cy && !same_row(r)),
        (true, Nav::Left) if !others.iter().any(|r| inside(r) && same_row(r) && mid(r).0 < cx) => by_height(&|r| r[0] + r[2] <= column[0] && mid(r).1 >= column[1] && mid(r).1 <= column[1] + column[3]),
        (false, Nav::Right) if level_with_column && cx < column[0] && !others.iter().any(|r| !inside(r) && same_row(r) && mid(r).0 > cx) => by_height(&|r| inside(r)),
        _ => None,
    }
}

/// Where a press inside a page goes: to a control (an index into the controls given), nowhere, or wherever the usual rules say.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step { To(usize), Stay, Usual }

/// A page of controls (Settings), some of them in side-by-side columns (`lanes`: the Theme Editor's colors and its preview side). Up / Down go to the next row of the column the
/// control is in, and in that row to the control under (over) it: a hex box to the next hex box, a reset to the next reset. Only past the end of its column does a press reach controls
/// outside every column, and it never falls into the column beside it; Left / Right go there. Past the page's end it goes round (the usual rules went to a group in the list). `back` is the page's BACK button (an index into `items`): it lies over
/// the scrolled page, so it is the last choice. Rects are (x, y, w, h); controls scrolled out of view count too.
///
/// `head`: this control stands over the scrolled page (BACK, the dialog's close cross). Down from it goes to the page's very first row, scrolled out of view or not (from the cross to BACK
/// first, when there is one); by position it was the first row on screen.
pub fn page_step(cur: [f32; 4], head: bool, items: &[[f32; 4]], back: Option<usize>, lanes: &[[f32; 4]], dir: Nav) -> Step {
    let mid = |r: &[f32; 4]| (r[0] + r[2] / 2.0, r[1] + r[3] / 2.0);
    let lane_of = |r: &[f32; 4]| { let (x, y) = mid(r); lanes.iter().position(|l| x >= l[0] && x <= l[0] + l[2] && y >= l[1] && y <= l[1] + l[3]) };
    let same_row = |a: &[f32; 4], b: &[f32; 4]| (mid(a).1 - mid(b).1).abs() < a[3].min(b[3]) / 2.0;
    let gap = |r: &[f32; 4]| (r[0] - (cur[0] + cur[2])).max(cur[0] - (r[0] + r[2])).max(0.0);
    let (cx, mut cy) = mid(&cur);
    if head {
        match (dir, back) {
            (Nav::Up, _) => cy = items.iter().map(|r| mid(r).1).fold(cy, f32::max) + 1.0e5,   // round to the page's last row
            (Nav::Down, Some(b)) => return Step::To(b),
            (Nav::Down, None) => cy = items.iter().map(|r| mid(r).1).fold(cy, f32::min) - 1.0e5,   // as if it stood over the whole page
            _ => {}
        }
    }
    let less = |a: (f32, f32), b: (f32, f32)| a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal);
    let here = if head { None } else { lane_of(&cur) };
    let lane = |i: usize| if Some(i) == back { None } else { lane_of(&items[i]) };
    match dir {
        Nav::Up | Nav::Down => {
            let beyond: Vec<usize> = (0..items.len()).filter(|&i| Some(i) != back && (head || !same_row(&items[i], &cur)) && if dir == Nav::Down { mid(&items[i]).1 > cy } else { mid(&items[i]).1 < cy }).collect();
            let dy = |i: usize| (mid(&items[i]).1 - cy).abs();
            // the nearest row, and in it the control nearest sideways; several as near (a wide control over a row of small ones): the one starting closest to where this one starts
            let pick = |among: &[usize]| -> Option<usize> {
                let near = *among.iter().min_by(|&&a, &&b| dy(a).total_cmp(&dy(b)))?;
                among.iter().copied().filter(|&i| i == near || same_row(&items[i], &items[near])).min_by(|&a, &b| less((gap(&items[a]), (items[a][0] - cur[0]).abs()), (gap(&items[b]), (items[b][0] - cur[0]).abs())))
            };
            let found = match here {
                Some(l) => pick(&beyond.iter().copied().filter(|&i| lane(i) == Some(l)).collect::<Vec<_>>()).or_else(|| pick(&beyond.iter().copied().filter(|&i| lane(i).is_none()).collect::<Vec<_>>())),
                // from outside the columns into them: the column under this control, not the one whose first control happens to be higher
                None => match beyond.iter().copied().min_by(|&a, &b| dy(a).total_cmp(&dy(b))) {
                    Some(n) if lane(n).is_some() => {
                        let side = |l: &[f32; 4]| (gap(l), (l[0] - cur[0]).abs());
                        let l = (0..lanes.len()).filter(|&l| beyond.iter().any(|&i| lane(i) == Some(l))).min_by(|&a, &b| less(side(&lanes[a]), side(&lanes[b])));
                        pick(&beyond.iter().copied().filter(|&i| lane(i) == l).collect::<Vec<_>>())
                    }
                    _ => pick(&beyond),
                },
            };
            match (found, back) { (Some(i), _) => Step::To(i),
                // past the page's end: round to its top (BACK, or the first row) or, from the first row of a page without BACK, to its last
                (None, Some(b)) => Step::To(b),
                (None, None) if head || items.iter().all(|r| same_row(r, &cur)) => Step::Stay,
                (None, None) => page_step(cur, true, items, None, lanes, dir) }
        }
        Nav::Left | Nav::Right => {
            let ahead = |r: &[f32; 4]| if dir == Nav::Right { mid(r).0 > cx } else { mid(r).0 < cx };
            let Some(l) = here else { return Step::Usual };
            if (0..items.len()).any(|i| lane(i) == Some(l) && same_row(&items[i], &cur) && ahead(&items[i])) { return Step::Usual; }
            (0..items.len()).filter(|&i| lane(i).map_or(false, |o| o != l) && ahead(&items[i])).min_by(|&a, &b| less((dy_of(&items[a], cy), gap(&items[a])), (dy_of(&items[b], cy), gap(&items[b])))).map_or(Step::Usual, Step::To)
        }
        _ => Step::Usual,
    }
}
/// A drop-down list or a small grid of swatches: the next entry that way. Up / Down past the end go round to the other end (the entry in line with this one), Left / Right stay in the row.
/// `None`: nowhere to go.
pub fn list_step(cur: [f32; 4], items: &[[f32; 4]], dir: Nav) -> Option<usize> {
    let mid = |r: &[f32; 4]| (r[0] + r[2] / 2.0, r[1] + r[3] / 2.0);
    let (cx, cy) = mid(&cur);
    match dir {
        Nav::Up | Nav::Down => match page_step(cur, false, items, None, &[], dir) {
            Step::To(i) => Some(i),
            _ => {
                // as if the press came from just outside the other end
                let ys = || items.iter().map(|r| mid(r).1).chain([cy]);
                let y = if dir == Nav::Down { ys().fold(f32::INFINITY, f32::min) } else { ys().fold(f32::NEG_INFINITY, f32::max) };
                if y == cy { return None; }
                let from = [cur[0], y - cur[3] / 2.0 + if dir == Nav::Down { -2.0 * cur[3] } else { 2.0 * cur[3] }, cur[2], cur[3]];
                match page_step(from, false, items, None, &[], dir) { Step::To(i) => Some(i), _ => None }
            }
        },
        Nav::Left | Nav::Right => items.iter().enumerate().filter(|(_, r)| (mid(r).1 - cy).abs() < r[3].min(cur[3]) / 2.0 && if dir == Nav::Right { mid(r).0 > cx } else { mid(r).0 < cx })
            .min_by(|a, b| (mid(a.1).0 - cx).abs().total_cmp(&(mid(b.1).0 - cx).abs())).map(|x| x.0),
        _ => None,
    }
}
fn dy_of(r: &[f32; 4], y: f32) -> f32 { (r[1] + r[3] / 2.0 - y).abs() }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_page_with_two_columns_is_walked_one_column_at_a_time() {
        // BACK on top; left: two rows of swatch, hex box, reset, then a lone header; right: a pill level with the first row and a button between the rows; a wide button under both
        let items = [[10.0, 0.0, 60.0, 20.0],
            [10.0, 50.0, 40.0, 18.0], [150.0, 48.0, 60.0, 22.0], [230.0, 50.0, 12.0, 18.0],
            [10.0, 90.0, 40.0, 18.0], [150.0, 88.0, 60.0, 22.0], [230.0, 90.0, 12.0, 18.0],
            [10.0, 130.0, 70.0, 12.0], [300.0, 40.0, 50.0, 18.0], [300.0, 75.0, 80.0, 20.0], [10.0, 200.0, 400.0, 20.0]];
        let lanes = [[10.0, 40.0, 240.0, 110.0], [290.0, 35.0, 200.0, 110.0]];
        let go = |i: usize, dir| { let others: Vec<usize> = (0..items.len()).filter(|&o| o != i).collect(); let rects: Vec<[f32; 4]> = others.iter().map(|&o| items[o]).collect();
            match page_step(items[i], i == 0, &rects, others.iter().position(|&o| o == 0), &lanes, dir) { Step::To(n) => Some(others[n]), Step::Stay => Some(i), Step::Usual => None } };
        assert_eq!(go(10, Nav::Down), Some(0));   // round to BACK
        assert_eq!(go(0, Nav::Up), Some(10));
        // scrolled down: BACK and the close cross still lead to the first row, now above them
        let scrolled: Vec<[f32; 4]> = items[1..].iter().map(|r| [r[0], r[1] - 120.0, r[2], r[3]]).collect();
        let up: Vec<[f32; 4]> = lanes.iter().map(|r| [r[0], r[1] - 120.0, r[2], r[3]]).collect();
        assert_eq!(page_step(items[0], true, &scrolled, None, &up, Nav::Down), Step::To(0));
        let cross = [480.0, -40.0, 20.0, 20.0];
        assert_eq!(page_step(cross, true, &[scrolled[0], items[0]], Some(1), &up, Nav::Down), Step::To(1));
        assert_eq!(go(0, Nav::Down), Some(1));   // BACK -> the first swatch, not the pill that is higher up on the right
        assert_eq!(go(1, Nav::Up), Some(0));
        for i in 1..4 { assert_eq!(go(i, Nav::Down), Some(i + 3)); assert_eq!(go(i + 3, Nav::Up), Some(i)); }   // swatch to swatch, hex to hex, reset to reset
        assert_eq!(go(5, Nav::Down), Some(7));
        assert_eq!(go(7, Nav::Down), Some(10));   // past the column: what lies under both
        assert_eq!(go(9, Nav::Down), Some(10));
        assert_eq!(go(8, Nav::Down), Some(9));
        assert_eq!(go(2, Nav::Right), None);   // the reset beside it: the usual rules
        assert_eq!(go(3, Nav::Right), Some(8));   // into the other column
        assert_eq!(go(9, Nav::Left), Some(6));
        assert_eq!(go(1, Nav::Left), None);   // out to the list
    }
    #[test]
    fn a_drop_down_list_is_walked_to_its_end_and_round() {
        let items: Vec<[f32; 4]> = (0..12).map(|i| [0.0, 20.0 * i as f32, 100.0, 18.0]).collect();
        let go = |i: usize, dir| { let mut rest = items.clone(); let cur = rest.remove(i); list_step(cur, &rest, dir).map(|n| if n >= i { n + 1 } else { n }) };
        for i in 0..12 { assert_eq!(go(i, Nav::Down), Some((i + 1) % 12)); assert_eq!(go(i, Nav::Up), Some((i + 11) % 12)); assert_eq!(go(i, Nav::Left), None); }
        assert_eq!(list_step(items[0], &[], Nav::Down), None);
    }
    #[test]
    fn down_from_a_wide_control_takes_the_first_of_the_row() {
        // Appearance: Theme Editor over the UI scale slider and its RESET
        let (wide, slider, reset) = ([0.0, 0.0, 500.0, 30.0], [0.0, 60.0, 90.0, 18.0], [130.0, 60.0, 40.0, 18.0]);
        assert_eq!(page_step(wide, false, &[reset, slider], None, &[], Nav::Down), Step::To(1));
        assert_eq!(page_step(slider, false, &[reset, wide], None, &[], Nav::Down), Step::To(1));   // the end of the page: round to its first control
        assert_eq!(page_step(wide, false, &[reset, slider], None, &[], Nav::Up), Step::To(1));
        assert_eq!(page_step(slider, false, &[reset], None, &[], Nav::Down), Step::Stay);
    }
    #[test]
    fn a_side_column_is_entered_walked_and_left() {
        // left: two rows of fields; right: a tab, then two buttons far below it
        let (left_a, left_b) = ([0.0, 10.0, 100.0, 20.0], [0.0, 100.0, 100.0, 20.0]);
        let (tab, one, two) = ([210.0, 10.0, 60.0, 20.0], [210.0, 300.0, 80.0, 30.0], [210.0, 340.0, 80.0, 30.0]);
        let column = [200.0, 0.0, 200.0, 400.0];
        assert_eq!(column_step(tab, &[left_a, left_b, one, two], column, Nav::Down), Some(2));   // down stays in the column
        assert_eq!(column_step(one, &[left_a, left_b, tab, two], column, Nav::Up), Some(2));
        assert_eq!(column_step(two, &[left_a, left_b, tab, one], column, Nav::Down), None);   // past the end: the usual rules
        assert_eq!(column_step(left_b, &[left_a, tab, one, two], column, Nav::Right), Some(1));   // the nearest in height
        assert_eq!(column_step(one, &[left_a, left_b, tab, two], column, Nav::Left), Some(1));
    }
    #[test]
    fn grid_moves() {
        let rows = [(0, 4), (4, 4), (8, 2)];
        assert_eq!(grid_move(&rows, 5, Nav::Right, 3), 6);
        assert_eq!(grid_move(&rows, 7, Nav::Right, 3), 8);   // wraps to the next row
        assert_eq!(grid_move(&rows, 4, Nav::Left, 3), 3);
        assert_eq!(grid_move(&rows, 0, Nav::Left, 3), 0);
        assert_eq!(grid_move(&rows, 7, Nav::Down, 3), 9);    // column 3 clamped to the short row
        assert_eq!(grid_move(&rows, 9, Nav::Up, 3), 5);
        assert_eq!(grid_move(&rows, 9, Nav::Down, 3), 9);
        assert_eq!(grid_move(&rows, 9, Nav::PagePrev, 2), 1);
        assert_eq!(grid_move(&rows, 1, Nav::PageNext, 5), 9);
    }
    #[test]
    fn scrolling_is_minimal() {
        assert_eq!(scroll_into_view(100.0, 500.0, 150.0, 200.0, 10.0), 100.0);
        assert_eq!(scroll_into_view(100.0, 500.0, 50.0, 200.0, 10.0), 40.0);
        assert_eq!(scroll_into_view(100.0, 500.0, 500.0, 200.0, 10.0), 210.0);
        assert_eq!(scroll_into_view(100.0, 500.0, 0.0, 200.0, 10.0), 0.0);
    }
    #[test]
    fn free_form_neighbours() {
        let cards = [(1, [0.0, 0.0, 100.0, 150.0]), (2, [110.0, 0.0, 100.0, 150.0]), (3, [220.0, 0.0, 100.0, 150.0]), (4, [0.0, 200.0, 100.0, 150.0])];
        assert_eq!(nearest(&cards, 1, Nav::Right), Some(2));
        assert_eq!(nearest(&cards, 2, Nav::Left), Some(1));
        assert_eq!(nearest(&cards, 1, Nav::Down), Some(4));
        assert_eq!(nearest(&cards, 4, Nav::Up), Some(1));
        assert_eq!(nearest(&cards, 3, Nav::Right), None);
        assert_eq!(nearest(&cards, 3, Nav::Down), Some(4));   // nothing below: the only card lower down still counts
    }
    #[test]
    fn a_wide_control_above_does_not_beat_the_neighbour_in_the_row() {
        // Pick 6: a wide toggle (centre between the two pills) sits above the status pills
        let cards = [(1, [0.0, 0.0, 200.0, 20.0]), (2, [0.0, 30.0, 80.0, 20.0]), (3, [90.0, 30.0, 70.0, 20.0])];
        assert_eq!(nearest(&cards, 3, Nav::Left), Some(2));
        assert_eq!(nearest(&cards, 2, Nav::Right), Some(3));
        assert_eq!(nearest(&cards, 3, Nav::Up), Some(1));
        assert_eq!(nearest(&cards, 1, Nav::Down), Some(2));
    }
}
