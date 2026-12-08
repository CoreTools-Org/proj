// how the git view tiles its body: the rail and the remote strip around the sub view's own boxes
use super::Pane;
use crate::tui::ds::{
    Breakpoint,
    panel::{BORDER_ROWS, cols, rows},
};
use ratatui::layout::Rect;

// the Git box's width beside the sub view
const RAIL_W: u16 = 20;
const RAIL_W_FULL: u16 = 22;
// the list's width beside its detail
const LIST_W: u16 = 46;
const LIST_W_FULL: u16 = 56;
// the remote box along the bottom, and the shorter one a compact screen gets
const REMOTE_H: u16 = 4;
const REMOTE_H_COMPACT: u16 = 3;
// the screen needs this many rows to show the remote box
const REMOTE_MIN_H: u16 = 12;
// the commit box under the changes list, and the height of the body from which it shows
const COMMIT_H: u16 = 7;
const COMMIT_MIN_H: u16 = 18;
// a stacked box never gets less than this
const STACK_MIN_H: u16 = BORDER_ROWS + 3;
// the weight of the focused one of two stacked boxes against the other's 1
const FOCUS_GROW: u16 = 3;

pub(super) struct Shell {
    // compact screens: the one row of sub view names, in place of the rail
    pub strip: Option<Rect>,
    // wider screens: the Git box
    pub rail: Option<Rect>,
    // what the sub view fills
    pub body: Rect,
    pub remote: Option<Rect>,
}

pub(super) fn shell(area: Rect, bp: Breakpoint) -> Shell {
    let compact = bp == Breakpoint::Compact;
    let strip_h = u16::from(compact);
    let remote_h = match (area.height >= REMOTE_MIN_H, compact) {
        (false, _) => 0,
        (true, true) => REMOTE_H_COMPACT,
        (true, false) => REMOTE_H,
    };
    let parts = rows(area, &[(strip_h, 0), (0, 1), (remote_h, 0)]);
    let (rail, body) = if compact {
        (None, parts[1])
    } else {
        let w = if bp == Breakpoint::Full {
            RAIL_W_FULL
        } else {
            RAIL_W
        };
        let c = cols(parts[1], &[(w, 0), (0, 1)]);
        (Some(c[0]), c[1])
    };
    Shell {
        strip: (strip_h > 0).then_some(parts[0]),
        rail,
        body,
        remote: (remote_h > 0).then_some(parts[2]),
    }
}

fn list_w(bp: Breakpoint, body: u16) -> u16 {
    let w = if bp == Breakpoint::Full {
        LIST_W_FULL
    } else {
        LIST_W
    };
    w.min(body / 5 * 3)
}

// growth weights of two stacked boxes: the focused one takes the spare height
fn grow(pane: Pane) -> (u16, u16) {
    if pane == Pane::Detail {
        (1, FOCUS_GROW)
    } else {
        (FOCUS_GROW, 1)
    }
}

// the list and its detail: side by side, or stacked on a compact screen
pub(super) fn pair(body: Rect, bp: Breakpoint, pane: Pane) -> (Rect, Rect) {
    if bp == Breakpoint::Compact {
        let (a, b) = grow(pane);
        let r = rows(body, &[(STACK_MIN_H, a), (STACK_MIN_H, b)]);
        (r[0], r[1])
    } else {
        let c = cols(body, &[(list_w(bp, body.width), 0), (0, 1)]);
        (c[0], c[1])
    }
}

// the changes list, the commit box under it when the body is tall enough, and the diff
pub(super) fn status(body: Rect, bp: Breakpoint, pane: Pane) -> (Rect, Option<Rect>, Rect) {
    let commit_h = if body.height >= COMMIT_MIN_H {
        COMMIT_H
    } else {
        0
    };
    if bp == Breakpoint::Compact {
        let (a, b) = grow(pane);
        let r = rows(body, &[(STACK_MIN_H, a), (commit_h, 0), (STACK_MIN_H, b)]);
        return (r[0], (commit_h > 0).then_some(r[1]), r[2]);
    }
    let c = cols(body, &[(list_w(bp, body.width), 0), (0, 1)]);
    let left = rows(c[0], &[(STACK_MIN_H, 1), (commit_h, 0)]);
    (left[0], (commit_h > 0).then_some(left[1]), c[1])
}

#[cfg(test)]
mod tests {
    use super::*;

    // the parts cover `outer` exactly: inside it, no overlap, no gap
    fn tiles(outer: Rect, parts: &[Rect]) -> bool {
        let total: u32 = parts.iter().map(|r| r.area()).sum();
        total == outer.area()
            && parts
                .iter()
                .all(|r| r.area() == 0 || outer.intersection(*r) == *r)
            && parts.iter().enumerate().all(|(i, a)| {
                parts[i + 1..]
                    .iter()
                    .all(|b| a.area() == 0 || b.area() == 0 || a.intersection(*b).area() == 0)
            })
    }

    const SIZES: [(u16, u16); 7] = [
        (80, 24),
        (100, 20),
        (110, 24),
        (135, 30),
        (159, 39),
        (160, 40),
        (200, 50),
    ];

    #[test]
    fn the_shell_and_the_body_tile_the_area_exactly_at_every_breakpoint() {
        for (w, h) in SIZES {
            let area = Rect::new(0, 0, w, h);
            let bp = Breakpoint::of(w, h);
            let s = shell(area, bp);
            let parts: Vec<Rect> = [s.strip, s.rail, Some(s.body), s.remote]
                .into_iter()
                .flatten()
                .collect();
            assert!(tiles(area, &parts), "{w}x{h}: {parts:?}");
            assert_eq!(s.strip.is_some(), bp == Breakpoint::Compact, "{w}x{h}");
            assert_eq!(s.rail.is_some(), bp != Breakpoint::Compact, "{w}x{h}");
            assert!(s.remote.is_some(), "{w}x{h}");
        }
    }

    #[test]
    fn the_remote_box_is_four_rows_beside_the_rail_and_three_when_compact() {
        let two = shell(Rect::new(0, 0, 135, 30), Breakpoint::Two);
        assert_eq!(two.rail, Some(Rect::new(0, 0, 20, 26)));
        assert_eq!(two.remote, Some(Rect::new(0, 26, 135, 4)));
        assert_eq!(two.body, Rect::new(20, 0, 115, 26));
        let compact = shell(Rect::new(0, 0, 80, 24), Breakpoint::Compact);
        assert_eq!(compact.strip, Some(Rect::new(0, 0, 80, 1)));
        assert_eq!(compact.remote.map(|r| r.height), Some(3));
        let low = shell(Rect::new(0, 0, 80, 11), Breakpoint::Compact);
        assert!(low.remote.is_none());
        assert!(tiles(
            Rect::new(0, 0, 80, 11),
            &[low.strip.unwrap(), low.body]
        ));
    }

    #[test]
    fn status_boxes_tile_the_body_with_the_commit_box_under_the_changes() {
        for (w, h) in SIZES {
            for pane in [Pane::Rail, Pane::List, Pane::Detail] {
                let bp = Breakpoint::of(w, h);
                let body = shell(Rect::new(0, 0, w, h), bp).body;
                let (list, commit, diff) = status(body, bp, pane);
                let parts: Vec<Rect> = [Some(list), commit, Some(diff)]
                    .into_iter()
                    .flatten()
                    .collect();
                assert!(tiles(body, &parts), "{w}x{h} {pane:?}: {parts:?}");
                assert_eq!(commit.is_some(), body.height >= COMMIT_MIN_H, "{w}x{h}");
            }
        }
        let body = shell(Rect::new(0, 0, 135, 30), Breakpoint::Two).body;
        let (list, commit, diff) = status(body, Breakpoint::Two, Pane::List);
        assert_eq!(list, Rect::new(20, 0, 46, 19));
        assert_eq!(commit, Some(Rect::new(20, 19, 46, 7)));
        assert_eq!(diff, Rect::new(66, 0, 69, 26));
        let short = Rect::new(0, 0, 100, 14);
        assert_eq!(status(short, Breakpoint::Two, Pane::List).1, None);
    }

    #[test]
    fn a_list_and_its_detail_tile_the_body_and_stack_when_compact() {
        for (w, h) in SIZES {
            for pane in [Pane::Rail, Pane::List, Pane::Detail] {
                let bp = Breakpoint::of(w, h);
                let body = shell(Rect::new(0, 0, w, h), bp).body;
                let (list, detail) = pair(body, bp, pane);
                assert!(tiles(body, &[list, detail]), "{w}x{h} {pane:?}");
                if bp == Breakpoint::Compact {
                    assert_eq!((list.width, detail.width), (w, w));
                } else {
                    assert_eq!((list.height, detail.height), (body.height, body.height));
                }
            }
        }
        let body = Rect::new(0, 0, 80, 19);
        let (list, detail) = pair(body, Breakpoint::Compact, Pane::List);
        assert!(
            list.height > detail.height,
            "the focused box takes the spare"
        );
        let (list, detail) = pair(body, Breakpoint::Compact, Pane::Detail);
        assert!(detail.height > list.height);
    }

    #[test]
    fn full_screens_give_the_detail_more_width() {
        let two = pair(Rect::new(20, 0, 115, 26), Breakpoint::Two, Pane::List);
        let full = pair(Rect::new(22, 0, 138, 40), Breakpoint::Full, Pane::List);
        assert_eq!((two.0.width, two.1.width), (46, 69));
        assert_eq!((full.0.width, full.1.width), (56, 82));
    }
}
