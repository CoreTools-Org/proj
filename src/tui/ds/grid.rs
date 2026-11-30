use super::tokens::{GUTTER, ROW_GAP};
use crate::{
    settings::Motion,
    tui::anim::{GLIDE, Glide},
};
use ratatui::layout::Rect;
use std::time::Instant;

// the remainder goes to the leftmost columns so the last one ends flush with the area
pub fn columns(x: u16, width: u16, cols: usize, gutter: u16) -> Vec<(u16, u16)> {
    let cols = cols.max(1);
    let gaps = gutter.saturating_mul(cols as u16 - 1);
    let room = width.saturating_sub(gaps);
    let base = room / cols as u16;
    let extra = room % cols as u16;
    let mut out = Vec::with_capacity(cols);
    let mut cx = x;
    for i in 0..cols {
        let w = base + u16::from((i as u16) < extra);
        out.push((cx, w));
        cx += w + gutter;
    }
    out
}

pub fn span(cols: &[(u16, u16)], start: usize, span: usize, y: u16, h: u16) -> Rect {
    let start = start.min(cols.len().saturating_sub(1));
    let end = (start + span.max(1)).min(cols.len()) - 1;
    let (x0, _) = cols[start];
    let (x1, w1) = cols[end];
    Rect::new(x0, y, x1 + w1 - x0, h)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row<T> {
    pub cells: Vec<(T, usize)>,
    pub min: u16,
    pub grow: u16,
}

pub fn heights(rows: &[(u16, u16)], avail: u16, gap: u16) -> Vec<u16> {
    let gaps = gap.saturating_mul(rows.len().saturating_sub(1) as u16);
    let need: u16 = rows.iter().map(|(m, _)| *m).sum::<u16>() + gaps;
    let mut out: Vec<u16> = rows.iter().map(|(m, _)| *m).collect();
    let weight: u16 = rows.iter().map(|(_, g)| *g).sum();
    if avail > need && weight > 0 {
        let spare = avail - need;
        let mut given = 0;
        let last = rows.iter().rposition(|(_, g)| *g > 0).unwrap_or(0);
        for (i, (_, g)) in rows.iter().enumerate() {
            if *g == 0 {
                continue;
            }
            let add = if i == last {
                spare - given
            } else {
                spare * g / weight
            };
            out[i] += add;
            given += add;
        }
    }
    out
}

pub struct Placed<T> {
    pub tile: T,
    pub rect: Rect,
    pub row: usize,
}

pub fn place<T: Copy>(
    x: u16,
    y: u16,
    width: u16,
    cols: usize,
    rows: &[Row<T>],
    avail: u16,
) -> (Vec<Placed<T>>, u16) {
    let cols = columns(x, width, cols, GUTTER);
    let hs = heights(
        &rows.iter().map(|r| (r.min, r.grow)).collect::<Vec<_>>(),
        avail,
        ROW_GAP,
    );
    let mut out = Vec::new();
    let mut cy = y;
    for (ri, (row, h)) in rows.iter().zip(&hs).enumerate() {
        let mut c = 0;
        for (tile, sp) in &row.cells {
            let r = span(&cols, c, *sp, cy, *h);
            out.push(Placed {
                tile: *tile,
                rect: r,
                row: ri,
            });
            c += sp;
        }
        cy += h + ROW_GAP;
    }
    let total = cy
        .saturating_sub(y)
        .saturating_sub(if rows.is_empty() { 0 } else { ROW_GAP });
    (out, total)
}

pub fn stack(x: u16, y: u16, w: u16, hs: &[u16], gap: u16) -> Vec<Rect> {
    let mut cy = y;
    hs.iter()
        .map(|h| {
            let r = Rect::new(x, cy, w, *h);
            cy += h + gap;
            r
        })
        .collect()
}

#[derive(Clone, Debug)]
pub struct Viewport {
    off: Glide,
}

impl Viewport {
    pub fn new(now: Instant) -> Self {
        Self {
            off: Glide::new(0.0, now),
        }
    }

    pub fn target(&self) -> u16 {
        self.off.target().max(0.0) as u16
    }

    pub fn follow(
        &mut self,
        top: u16,
        bottom: u16,
        view: u16,
        total: u16,
        now: Instant,
        motion: Motion,
    ) {
        let cur = self.target();
        let max = total.saturating_sub(view);
        let want = if top < cur {
            top
        } else if bottom > cur + view {
            bottom.saturating_sub(view).min(top)
        } else {
            cur
        };
        self.off
            .set_for(f32::from(want.min(max)), now, GLIDE * 2, motion);
    }

    pub fn clamp(&mut self, view: u16, total: u16, now: Instant) {
        let max = total.saturating_sub(view);
        if self.target() > max {
            self.off.jump(f32::from(max), now);
        }
    }

    // scrolls to `want`, clamped to the canvas; a longer way takes a little longer
    pub fn to(&mut self, want: u16, view: u16, total: u16, now: Instant, motion: Motion) {
        let want = want.min(total.saturating_sub(view));
        let rows = (f32::from(want) - self.off.target()).abs();
        self.off.set_for(
            f32::from(want),
            now,
            GLIDE.mul_f32((2.0 + rows.sqrt() * 0.5).min(4.0)),
            motion,
        );
    }

    pub fn value(&self, now: Instant) -> u16 {
        self.off.value(now).round().max(0.0) as u16
    }

    pub fn exact(&self, now: Instant) -> f32 {
        self.off.value(now).max(0.0)
    }

    pub fn moving(&self, now: Instant) -> bool {
        self.off.moving(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::ds::tokens::columns_for;

    #[test]
    fn columns_fill_the_width_exactly_with_even_gutters() {
        for (w, n) in [(80u16, 1usize), (120, 2), (160, 3), (221, 4)] {
            let c = columns(0, w, n, GUTTER);
            assert_eq!(c.len(), n);
            let (lx, lw) = *c.last().unwrap();
            assert_eq!(lx + lw, w, "{w}: the last column ends at the edge");
            assert!(c.windows(2).all(|p| p[1].0 == p[0].0 + p[0].1 + GUTTER));
            let ws: Vec<u16> = c.iter().map(|(_, w)| *w).collect();
            assert!(ws.iter().max().unwrap() - ws.iter().min().unwrap() <= 1);
        }
        let c = columns(10, 100, 2, GUTTER);
        assert_eq!(span(&c, 0, 2, 3, 4), Rect::new(10, 3, 100, 4));
    }

    #[test]
    fn spare_height_goes_to_growing_rows_by_weight() {
        assert_eq!(heights(&[(5, 0), (4, 1), (4, 1)], 20, 1), vec![5, 6, 7]);
        assert_eq!(heights(&[(5, 0), (4, 0)], 20, 1), vec![5, 4]);
        assert_eq!(
            heights(&[(8, 1), (8, 1)], 10, 1),
            vec![8, 8],
            "too little room keeps the least heights"
        );
    }

    #[test]
    fn placed_rows_share_their_top_and_height() {
        let rows = vec![
            Row {
                cells: vec![(0u8, 1), (1, 1)],
                min: 6,
                grow: 0,
            },
            Row {
                cells: vec![(2u8, 2)],
                min: 5,
                grow: 1,
            },
        ];
        let (p, total) = place(0, 2, 120, columns_for(120), &rows, 30);
        assert_eq!(p.len(), 3);
        assert_eq!(
            (p[0].rect.y, p[0].rect.height),
            (p[1].rect.y, p[1].rect.height)
        );
        assert_eq!(p[2].rect.y, 2 + 6 + ROW_GAP);
        assert_eq!(p[2].rect.width, 120);
        assert_eq!(total, 30);
    }

    #[test]
    fn the_viewport_follows_down_and_back_up() {
        let t = Instant::now();
        let mut v = Viewport::new(t);
        v.follow(30, 40, 20, 60, t, Motion::Off);
        assert_eq!(v.value(t), 20);
        v.follow(5, 10, 20, 60, t, Motion::Off);
        assert_eq!(v.value(t), 5);
        v.follow(50, 70, 20, 60, t, Motion::Off);
        assert_eq!(v.value(t), 40, "never past the end");
        let mut g = Viewport::new(t);
        g.follow(30, 40, 20, 60, t, Motion::Full);
        assert!(g.moving(t + std::time::Duration::from_millis(10)));
    }
}
