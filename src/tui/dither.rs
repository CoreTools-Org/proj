// cross-fades between two frames: per-cell colour interpolation on truecolor, a noise dither through shade glyphs elsewhere
use super::theme::{BG_DARK, BG_LIGHT, Depth, Rgb, TEXT, Theme};
use ratatui::{
    buffer::{Buffer, Cell},
    style::{Color, Modifier},
    text::Span,
};

// width of the shade band each cell passes through, in units of t
const BAND: f32 = 0.3;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Blend {
    // colours glide cell by cell; `bg` and `fg` stand in for the terminal defaults
    Colour { bg: Rgb, fg: Rgb },
    // cells switch in a noise order through shade glyphs, for 256 and 16 colours and mono
    Dither,
}

impl Blend {
    pub fn for_theme(t: &Theme) -> Self {
        if t.depth == Depth::True {
            Blend::Colour {
                bg: t.bg_rgb(),
                fg: t.fg_rgb(),
            }
        } else {
            Blend::Dither
        }
    }

    // reads the mode off the frames: truecolor cells mean colour, and light text means a dark background
    pub fn infer(a: &Buffer, b: &Buffer) -> Self {
        let (mut n, mut light) = (0u32, 0u32);
        for c in a.content.iter().chain(&b.content) {
            if let Color::Rgb(r, g, bl) = c.fg {
                n += 1;
                if u32::from(r) + u32::from(g) + u32::from(bl) > 384 {
                    light += 1;
                }
            }
        }
        if n == 0 {
            return Blend::Dither;
        }
        if light * 2 >= n {
            Blend::Colour {
                bg: BG_DARK,
                fg: TEXT,
            }
        } else {
            Blend::Colour {
                bg: BG_LIGHT,
                fg: Rgb(31, 36, 48),
            }
        }
    }
}

// interleaved gradient noise: blue-noise-like, cheap, and the same for the same cell every time
pub fn noise(x: u16, y: u16) -> f32 {
    let f = 0.067_110_56 * f32::from(x) + 0.005_837_15 * f32::from(y);
    (52.982_918 * f.fract()).fract()
}

// 0 shows the previous cell, 1 the next one, anything between is a shade step
pub fn stage(x: u16, y: u16, t: f32) -> f32 {
    ((t.clamp(0.0, 1.0) * (1.0 + BAND) - noise(x, y)) / BAND).clamp(0.0, 1.0)
}

fn mix(a: Color, b: Color, u: f32) -> Color {
    match (a, b) {
        (Color::Rgb(r0, g0, b0), Color::Rgb(r1, g1, b1)) => {
            let c = Rgb(r0, g0, b0).mix(Rgb(r1, g1, b1), u);
            Color::Rgb(c.0, c.1, c.2)
        }
        _ if u < 0.5 => a,
        _ => b,
    }
}

fn blank(c: &Cell) -> bool {
    c.symbol().trim().is_empty()
}

fn wide(c: &Cell) -> u16 {
    Span::raw(c.symbol()).width().clamp(1, 2) as u16
}

fn rgb_or(c: Color, d: Rgb) -> Rgb {
    match c {
        Color::Rgb(r, g, b) => Rgb(r, g, b),
        _ => d,
    }
}

fn rgb(c: Rgb) -> Color {
    Color::Rgb(c.0, c.1, c.2)
}

fn shade(cell: &mut Cell, prev: &Cell, next: &Cell, u: f32) {
    let fg = match (blank(prev), blank(next)) {
        (false, true) => prev.fg,
        (true, false) => next.fg,
        _ => mix(prev.fg, next.fg, u),
    };
    let bg = mix(prev.bg, next.bg, u);
    cell.reset();
    cell.set_symbol(if u < 0.5 { "▒" } else { "░" });
    cell.fg = fg;
    cell.bg = bg;
    if fg == Color::Reset {
        cell.modifier = Modifier::DIM;
    }
}

fn colour_cell(out: &mut Cell, a: &Cell, b: &Cell, u: f32, bg: Rgb, fg: Rgb) {
    let (ba, bb) = (rgb_or(a.bg, bg), rgb_or(b.bg, bg));
    let under = ba.mix(bb, u);
    let bg_out = if a.bg == Color::Reset && b.bg == Color::Reset {
        Color::Reset
    } else {
        rgb(under)
    };
    let same = a.symbol() == b.symbol();
    if same {
        out.clone_from(b);
        if !(a.fg == Color::Reset && b.fg == Color::Reset) {
            out.fg = rgb(rgb_or(a.fg, fg).mix(rgb_or(b.fg, fg), u));
        }
    } else if u < 0.5 {
        out.clone_from(a);
        out.fg = rgb(rgb_or(a.fg, fg).mix(under, u * 2.0));
    } else {
        out.clone_from(b);
        out.fg = rgb(under.mix(rgb_or(b.fg, fg), (u - 0.5) * 2.0));
    }
    out.bg = bg_out;
}

// writes the cell `u` of the way from `a` to `b`; (x, y) picks the dither threshold
pub fn mix_cell(out: &mut Cell, a: &Cell, b: &Cell, u: f32, x: u16, y: u16, mode: Blend) {
    if u <= 0.0 {
        out.clone_from(a);
        return;
    }
    if u >= 1.0 {
        out.clone_from(b);
        return;
    }
    match mode {
        Blend::Colour { bg, fg } => colour_cell(out, a, b, u, bg, fg),
        Blend::Dither => {
            let s = stage(x, y, u);
            let quiet = blank(a) && blank(b) && a.bg == b.bg;
            if s <= 0.0 {
                out.clone_from(a);
            } else if s >= 1.0 || quiet {
                out.clone_from(b);
            } else {
                shade(out, a, b, s);
            }
        }
    }
}

// a cross-fade from prev into next written over next; wide glyphs move as one
pub fn blend_with(prev: &Buffer, next: &mut Buffer, t: f32, mode: Blend) {
    if prev.area != next.area || t >= 1.0 {
        return;
    }
    let area = next.area;
    for y in area.top()..area.bottom() {
        let mut x = area.left();
        while x < area.right() {
            let i = next.index_of(x, y);
            let span = wide(&prev.content[i])
                .max(wide(&next.content[i]))
                .min(area.right() - x);
            let (lx, ly) = (x - area.left(), y - area.top());
            for k in 0..span {
                let j = i + usize::from(k);
                let (p, n) = (prev.content[j].clone(), next.content[j].clone());
                mix_cell(&mut next.content[j], &p, &n, t.max(0.0), lx, ly, mode);
            }
            x += span;
        }
    }
}

// the cross-fade with the mode read off the frames themselves
pub fn blend_into(prev: &Buffer, next: &mut Buffer, t: f32) {
    let mode = Blend::infer(prev, next);
    blend_with(prev, next, t, mode);
}

pub fn dither(prev: &Buffer, next: &Buffer, t: f32) -> Buffer {
    let mut out = next.clone();
    blend_into(prev, &mut out, t);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{layout::Rect, style::Style};

    fn bufs() -> (Buffer, Buffer) {
        let area = Rect::new(0, 0, 37, 11);
        let mut a = Buffer::empty(area);
        let mut b = Buffer::empty(area);
        for y in 0..11 {
            let red = Style::new().fg(Color::Rgb(200, 10, 10));
            let blue = Style::new().fg(Color::Rgb(10, 10, 200));
            a.set_string(0, y, "the quick brown fox jumps over a lazy", red);
            b.set_string(0, y, "PACK MY BOX WITH FIVE DOZEN JUGS  ok!", blue);
        }
        b.set_string(3, 4, "日本語", Style::new());
        (a, b)
    }

    fn matches(out: &Buffer, want: &Buffer) -> usize {
        out.content
            .iter()
            .zip(&want.content)
            .filter(|(x, y)| x == y)
            .count()
    }

    #[test]
    fn endpoints_are_exact_in_both_modes() {
        let (a, b) = bufs();
        assert_eq!(dither(&a, &b, 0.0), a);
        assert_eq!(dither(&a, &b, 1.0), b);
        assert_eq!(dither(&a, &b, -3.0), a);
        for mode in [
            Blend::Dither,
            Blend::Colour {
                bg: BG_DARK,
                fg: TEXT,
            },
        ] {
            let mut n = b.clone();
            blend_with(&a, &mut n, 0.0, mode);
            assert_eq!(n, a, "{mode:?}");
        }
    }

    #[test]
    fn dither_coverage_of_next_grows_monotonically() {
        let (a, b) = bufs();
        let mut last = 0;
        let mut saw_shade = false;
        for i in 0..=100 {
            let mut out = b.clone();
            blend_with(&a, &mut out, i as f32 / 100.0, Blend::Dither);
            let n = matches(&out, &b);
            assert!(n >= last, "step {i}: {n} < {last}");
            last = n;
            for ((o, p), q) in out.content.iter().zip(&a.content).zip(&b.content) {
                let shaded = matches!(o.symbol(), "▒" | "░");
                saw_shade |= shaded;
                assert!(o == p || o == q || shaded, "step {i}: stray cell {o:?}");
            }
        }
        assert!(saw_shade);
        assert_eq!(last, b.content.len());
    }

    #[test]
    fn colour_blend_fades_the_old_glyph_out_then_the_new_one_in() {
        let (a, b) = bufs();
        let mode = Blend::Colour {
            bg: BG_DARK,
            fg: TEXT,
        };
        let mut q = b.clone();
        blend_with(&a, &mut q, 0.25, mode);
        assert_eq!(
            q[(0, 0)].symbol(),
            "t",
            "the first half still shows the old glyph"
        );
        let Color::Rgb(r, _, _) = q[(0, 0)].fg else {
            panic!("truecolor cells blend in rgb")
        };
        assert!(
            r < 200 && r > BG_DARK.0,
            "red faded toward the background: {r}"
        );
        let mut h = b.clone();
        blend_with(&a, &mut h, 0.75, mode);
        assert_eq!(h[(0, 0)].symbol(), "P");
        let Color::Rgb(_, _, bl) = h[(0, 0)].fg else {
            panic!()
        };
        assert!(bl < 200 && bl > BG_DARK.2, "blue on its way in: {bl}");
        let mut late = b.clone();
        blend_with(&a, &mut late, 0.95, mode);
        let Color::Rgb(_, _, bl2) = late[(0, 0)].fg else {
            panic!()
        };
        assert!(bl2 > bl, "the fade only moves forward");
    }

    #[test]
    fn rgb_mix_is_linear_and_clamped() {
        assert_eq!(
            mix(Color::Rgb(0, 0, 0), Color::Rgb(200, 100, 50), 0.5),
            Color::Rgb(100, 50, 25)
        );
        assert_eq!(
            mix(Color::Rgb(0, 0, 0), Color::Rgb(200, 100, 50), 3.0),
            Color::Rgb(200, 100, 50)
        );
        assert_eq!(mix(Color::Red, Color::Blue, 0.4), Color::Red);
        assert_eq!(mix(Color::Red, Color::Blue, 0.6), Color::Blue);
    }

    #[test]
    fn the_noise_is_deterministic_spread_and_in_range() {
        let mut sum = 0.0;
        for y in 0..64u16 {
            for x in 0..64u16 {
                let v = noise(x, y);
                assert!((0.0..1.0).contains(&v), "{v}");
                assert_eq!(v, noise(x, y));
                sum += v;
            }
        }
        let mean = sum / 4096.0;
        assert!((0.4..0.6).contains(&mean), "{mean}");
        assert_ne!(noise(0, 0), noise(1, 0));
        assert_ne!(noise(1, 0), noise(1, 1));
    }

    #[test]
    fn the_mode_follows_the_theme_and_the_frames() {
        use crate::tui::theme::Tone;
        assert_eq!(Blend::for_theme(&Theme::new(Depth::Ansi16)), Blend::Dither);
        assert_eq!(Blend::for_theme(&Theme::new(Depth::Mono)), Blend::Dither);
        assert_eq!(
            Blend::for_theme(&Theme::with_tone(Depth::True, Tone::Light)),
            Blend::Colour {
                bg: BG_LIGHT,
                fg: Rgb(0x11, 0x11, 0x13)
            },
            "the site's light text"
        );
        let (a, b) = bufs();
        assert!(matches!(Blend::infer(&a, &b), Blend::Colour { .. }));
        let plain = Buffer::empty(Rect::new(0, 0, 3, 1));
        assert_eq!(Blend::infer(&plain, &plain), Blend::Dither);
    }

    #[test]
    fn wide_glyphs_stay_paired() {
        let (a, b) = bufs();
        for mode in [
            Blend::Dither,
            Blend::Colour {
                bg: BG_DARK,
                fg: TEXT,
            },
        ] {
            for i in 0..=40 {
                let mut out = b.clone();
                blend_with(&a, &mut out, i as f32 / 40.0, mode);
                for x in [3u16, 5, 7] {
                    let lead = &out[(x, 4)];
                    if ["日", "本", "語"].contains(&lead.symbol()) {
                        assert_eq!(
                            out[(x + 1, 4)].symbol(),
                            b[(x + 1, 4)].symbol(),
                            "t={i} x={x}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn mismatched_areas_show_next() {
        let (a, _) = bufs();
        let b = Buffer::empty(Rect::new(0, 0, 5, 5));
        assert_eq!(dither(&a, &b, 0.3), b);
    }
}
