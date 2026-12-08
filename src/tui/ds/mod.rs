// shared lower-level pieces are re-exported here so views import from one module
pub mod deck;
pub mod font;
pub mod grid;
pub mod keycap;
pub mod logo;
pub mod motion;
pub mod parts;
pub mod scroll;
pub mod tokens;
pub mod wordmark;

pub use super::{
    anim::{FOCUS, FRAME, GLIDE, Glide, SLIDE, TRANSITION, TWEEN, Tween},
    app::chrome::{Modals, TabBar, Toasts},
    compose::{Dir, Part, enter_parts, parts as find_parts, plan},
    dither::{Blend, blend_with as cross_fade},
    theme::{Depth, Rgb, Theme, Tone},
    widgets::{
        Col, Fill, KvRow, TableView, Txt, bar, card, col_layout, ellipsize, gauge, kv, mid_trunc,
        pad_to, panel_block as panel, put, put_right, right_pad, spark, str_width, sweep, table,
    },
};
pub use deck::{
    INSET, ITEM_GAP, METER_ROWS, Meter, blocks, caps_rule, caps_section, meter4, metric, rows_table,
};
pub use font::{HERO_ROWS, hero_text, hero_width};
pub use grid::{Placed, Row, Viewport, columns, heights, place, span, stack};
pub use logo::{Size as LogoSize, logo, logo_size, mark_only, mark_size, word_style};
pub use motion::{ENTER, Enter, Reveal, STAGGER, appear};
pub use parts::{
    FocusLine, Section, badge, bars, button, dot, empty, gauge2, meter, rule_of, section, stat,
    vrule,
};
pub use scroll::{Page, list_edges, scrollbar};
pub use tokens::{
    GUTTER, Level, MARGIN, MEASURE, PAD, ROW_GAP, Role, State, columns_for, fit, glyphs,
    state_style, style, surface,
};

#[cfg(test)]
mod gallery {
    use super::*;
    use crate::{settings::Motion, tui::app::route::Route};
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer, layout::Rect};
    use std::time::Instant;

    const SENTINEL: &str = "¤";

    fn themes() -> Vec<(&'static str, Theme)> {
        vec![
            ("true", Theme::new(Depth::True)),
            ("ansi16", Theme::new(Depth::Ansi16)),
            ("mono", Theme::new(Depth::Mono)),
            ("ascii", Theme::new(Depth::Mono).with_ascii(true)),
        ]
    }

    // a frame with a one-cell sentinel margin around `inner`, so a component that spills is caught
    fn framed(w: u16, h: u16) -> (Buffer, Rect) {
        let mut b = Buffer::empty(Rect::new(0, 0, w + 2, h + 2));
        for c in b.content.iter_mut() {
            c.set_symbol(SENTINEL);
        }
        let inner = Rect::new(1, 1, w, h);
        for y in inner.top()..inner.bottom() {
            for x in inner.left()..inner.right() {
                b[(x, y)].set_symbol(" ");
            }
        }
        (b, inner)
    }

    fn check(name: &str, theme: &str, b: &Buffer, inner: Rect) {
        for y in 0..b.area.height {
            for x in 0..b.area.width {
                let s = b[(x, y)].symbol();
                let outside =
                    !(x >= inner.x && x < inner.right() && y >= inner.y && y < inner.bottom());
                if outside {
                    assert_eq!(s, SENTINEL, "{name} [{theme}] spilled at {x},{y}");
                } else {
                    assert!(
                        !s.chars().any(|c| c.is_control()),
                        "{name} [{theme}] wrote a control character"
                    );
                    // tables, panels, tabs and toasts belong to the shared widget layer, which is unicode only
                    if theme == "ascii" && !matches!(name, "table" | "panel" | "tabs" | "toast") {
                        assert!(s.is_ascii() || s == " ", "{name} [ascii] drew {s:?}");
                    }
                }
            }
        }
    }

    fn text(b: &Buffer, r: Rect) -> String {
        (r.top()..r.bottom())
            .map(|y| {
                (r.left()..r.right())
                    .map(|x| b[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn every_component_renders_inside_its_box_at_every_width_and_depth() {
        let now = Instant::now();
        for (tn, t) in themes() {
            for w in [24u16, 48, 96] {
                let (mut b, r) = framed(w, 6);
                let body = section(&mut b, r, "Projects with a long title", "12 total", &t);
                assert_eq!(body.y, r.y + 2);
                check("section", tn, &b, r);

                let (mut b, r) = framed(w, 1);
                let end = badge(&mut b, r.x, r.y, "PRO", r.right(), &t);
                stat(&mut b, end + 1, r.y, "3", "machines online", r.right(), &t);
                check("badge+stat", tn, &b, r);

                let (mut b, r) = framed(w, 2);
                gauge2(&mut b, r, "storage", 0.42, "2.0 GiB of 10 GiB", &t);
                check("gauge", tn, &b, r);

                let (mut b, r) = framed(w, 3);
                bars(
                    &mut b,
                    r,
                    &[0, 3, 1, 7, 2, 0, 9, 4, 4, 1, 0, 2, 6, 5],
                    1.0,
                    &t,
                );
                check("bars", tn, &b, r);

                let (mut b, r) = framed(w, 1);
                button(
                    &mut b,
                    r.x + 1,
                    r.y,
                    "n",
                    "New project",
                    true,
                    r.right(),
                    &t,
                );
                check("button", tn, &b, r);

                let (mut b, r) = framed(w, 2);
                empty(
                    &mut b,
                    r,
                    "No activity in the last 14 days",
                    "edits on any project show here",
                    &t,
                );
                check("empty", tn, &b, r);

                let (mut b, r) = framed(w, 4);
                let rows = vec![vec![
                    Txt::new("a-project-with-a-very-long-name", t.text),
                    Txt::new("cloud", t.dim),
                ]];
                table(
                    &mut b,
                    r,
                    &[Col::flex("NAME", 6), Col::fixed("MODE", 5, 1)],
                    &rows,
                    TableView {
                        top: 0,
                        bar_row: Some(0.0),
                        focused: true,
                    },
                    &t,
                );
                check("table", tn, &b, r);
                if w == 24 {
                    assert!(
                        text(&b, r).contains('…'),
                        "a long cell ends in an ellipsis: {}",
                        text(&b, r)
                    );
                }

                let (mut b, r) = framed(w, 3);
                let mut f = FocusLine::new(now);
                f.to(
                    rule_of(Rect::new(r.x, r.y, r.width / 2, 3)),
                    now,
                    Motion::Full,
                );
                f.draw(&mut b, r, now, &t);
                check("focus", tn, &b, r);

                let (mut b, r) = framed(w, HERO_ROWS);
                hero_text(&mut b, r.x, r.y, "Welcome Zak", r.right(), &t, 0.3);
                check("hero", tn, &b, r);

                // the whole face, clipped at the box: every letter, digit and mark it draws
                for sample in [
                    "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
                    "abcdefghijklmnopqrstuvwxyz",
                    "0123456789 .,'\"!?-_:;/()&+=#",
                ] {
                    let (mut b, r) = framed(w, HERO_ROWS);
                    assert!(
                        hero_text(&mut b, r.x, r.y, sample, r.right(), &t, -1.0).is_some(),
                        "{sample}"
                    );
                    check("font", tn, &b, r);
                }

                for size in [
                    LogoSize::Large,
                    LogoSize::Medium,
                    LogoSize::Bar,
                    LogoSize::Compact,
                ] {
                    let (lw, lh) = logo_size(size, t.ascii);
                    let (mut b, r) = framed(w.max(lw), lh);
                    let end = logo(&mut b, r.x, r.y, r.right(), size, &t);
                    assert_eq!(end - r.x, lw, "{size:?}");
                    check("logo", tn, &b, r);
                }

                let (mut b, r) = framed(w, 4);
                let block = panel("Panel", &t, 1.0);
                let inner = block.inner(r);
                ratatui::widgets::Widget::render(block, r, &mut b);
                put(&mut b, inner.x, inner.y, "inside", inner.right(), t.text);
                check("panel", tn, &b, r);

                let (mut b, r) = framed(w, 2);
                let labels = ["Home", "Sync", "Git", "Builds", "Account", "Help"];
                let mut tabs = TabBar::new(now);
                tabs.draw(
                    &mut b,
                    Rect::new(r.x, r.y, r.width, 1),
                    Some(Rect::new(r.x, r.y + 1, r.width, 1)),
                    Route::Git,
                    &labels,
                    now,
                    Motion::Off,
                    &t,
                );
                check("tabs", tn, &b, r);

                let (mut b, r) = framed(w, 1);
                let mut toasts = Toasts::default();
                toasts.push(crate::tui::app::msg::Toast::Ok("pushed main".into()), now);
                crate::tui::app::chrome::draw_footer(
                    &mut b,
                    r,
                    &[("r", "refresh"), ("?", "help")],
                    true,
                    &toasts,
                    now,
                    &t,
                );
                check("toast", tn, &b, r);
            }
        }
    }

    #[test]
    fn modal_cards_center_and_stay_on_screen() {
        for (tn, t) in themes() {
            for w in [40u16, 80, 120] {
                let mut term = Terminal::new(TestBackend::new(w, 12)).unwrap();
                let mut inner = Rect::default();
                term.draw(|f| inner = card(f, f.area(), 36, 7, "Revoke machine", &t))
                    .unwrap();
                assert!(inner.right() <= w && inner.bottom() <= 12, "{tn} {w}");
                let b = term.backend().buffer();
                assert!(text(b, b.area).contains("Revoke machine"), "{tn} {w}");
            }
        }
    }
}
