// size-tiered "proj" wordmark art with several looks per tier, drawn cell by cell so a caller can animate each glyph
use super::logo::{Size as LogoSize, mark_size};
use crate::tui::widgets::{put, str_width};
use ratatui::{buffer::Buffer, style::Style};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    Xl,
    L,
    M,
    S,
}

pub const TIERS: [Tier; 4] = [Tier::Xl, Tier::L, Tier::M, Tier::S];

// rows kept free under the band: a blank row, the version and the status
pub const BELOW: u16 = 3;

const XL_FRONT: &[&str] = &[
    r"      ___           ___           ___            ___",
    r"     /\  \         /\  \         /\  \          /\  \",
    r"    /::\  \       /::\  \       /::\  \         \:\  \",
    r"   /:/\:\  \     /:/\:\  \     /:/\:\  \    ___ /::\__\",
    r"  /::\~\:\  \   /::\~\:\  \   /:/  \:\  \  /\  /:/\/__/",
    r" /:/\:\ \:\__\ /:/\:\ \:\__\ /:/__/ \:\__\ \:\/:/  /",
    r" \/__\:\/:/  / \/_|::\/:/  / \:\  \ /:/  /  \::/  /",
    r"      \::/  /     |:|::/  /   \:\  /:/  /    \/__/",
    r"       \/__/      |:|\/__/     \:\/:/  /",
    r"                  |:|  |        \::/  /",
    r"                   \|__|         \/__/",
];

const XL_SIDE: &[&str] = &[
    r"      ___         ___           ___",
    r"     /\  \       /\  \         /\  \        ___",
    r"    /::\  \     /::\  \       /::\  \      /\__\",
    r"   /:/\:\__\   /:/\:\__\     /:/\:\  \    /:/__/",
    r"  /:/ /:/  /  /:/ /:/  /    /:/  \:\  \  /::\  \",
    r" /:/_/:/  /  /:/_/:/__/___ /:/__/ \:\__\ \/\:\  \",
    r" \:\/:/  /   \:\/:::::/  / \:\  \ /:/  /  ~~\:\  \",
    r"  \::/__/     \::/~~/~~~~   \:\  /:/  /      \:\__\",
    r"   \:\  \      \:\~~\        \:\/:/  /       /:/  /",
    r"    \:\__\      \:\__\        \::/  /       /:/  /",
    r"     \/__/       \/__/         \/__/        \/__/",
];

const XL_OPEN: &[&str] = &[
    r"      ___         ___           ___         ___",
    r"     /  /\       /  /\         /  /\       /  /\",
    r"    /  /::\     /  /::\       /  /::\     /  /:/",
    r"   /  /:/\:\   /  /:/\:\     /  /:/\:\   /__/::\",
    r"  /  /:/~/:/  /  /:/~/:/    /  /:/  \:\  \__\/\:\",
    r" /__/:/ /:/  /__/:/ /:/___ /__/:/ \__\:\    \  \:\",
    r" \  \:\/:/   \  \:\/:::::/ \  \:\ /  /:/     \__\:\",
    r"  \  \::/     \  \::/~~~~   \  \:\  /:/      /  /:/",
    r"   \  \:\      \  \:\        \  \:\/:/      /__/:/",
    r"    \  \:\      \  \:\        \  \::/       \__\/",
    r"     \__\/       \__\/         \__\/",
];

const XL_TILT: &[&str] = &[
    r"                    ___           ___",
    r"      ___          /  /\         /  /\           ___",
    r"     /  /\        /  /::\       /  /::\         /__/\",
    r"    /  /::\      /  /:/\:\     /  /:/\:\        \__\:\",
    r"   /  /:/\:\    /  /::\ \:\   /  /:/  \:\   ___ /  /::\",
    r"  /  /::\ \:\  /__/:/\:\_\:\ /__/:/ \__\:\ /__/\  /:/\/",
    r" /__/:/\:\_\:\ \__\/~|::\/:/ \  \:\ /  /:/ \  \:\/:/~~",
    r" \__\/  \:\/:/    |  |:|::/   \  \:\  /:/   \  \::/",
    r"      \  \::/     |  |:|\/     \  \:\/:/     \__\/",
    r"       \__\/      |__|:|~       \  \::/",
    r"                   \__\|         \__\/",
];

const L_SHADOW: &[&str] = &[
    r"██████╗ ██████╗  ██████╗      ██╗",
    r"██╔══██╗██╔══██╗██╔═══██╗     ██║",
    r"██████╔╝██████╔╝██║   ██║     ██║",
    r"██╔═══╝ ██╔══██╗██║   ██║██   ██║",
    r"██║     ██║  ██║╚██████╔╝╚█████╔╝",
    r"╚═╝     ╚═╝  ╚═╝ ╚═════╝  ╚════╝",
];

const L_LIGHT: &[&str] = &[
    r"                                 ░██",
    r"",
    r"░████████  ░██░████  ░███████    ░██",
    r"░██    ░██ ░███     ░██    ░██   ░██",
    r"░██    ░██ ░██      ░██    ░██   ░██",
    r"░███   ░██ ░██      ░██    ░██   ░██",
    r"░██░█████  ░██       ░███████    ░██",
    r"░██                              ░██",
    r"░██                            ░███",
];

const L_DARK: &[&str] = &[
    r"                                   ███",
    r"                                  ▒▒▒",
    r" ████████  ████████   ██████      █████",
    r"▒▒███▒▒███▒▒███▒▒███ ███▒▒███    ▒▒███",
    r" ▒███ ▒███ ▒███ ▒▒▒ ▒███ ▒███     ▒███",
    r" ▒███ ▒███ ▒███     ▒███ ▒███     ▒███",
    r" ▒███████  █████    ▒▒██████      ▒███",
    r" ▒███▒▒▒  ▒▒▒▒▒      ▒▒▒▒▒▒       ▒███",
    r" ▒███                         ███ ▒███",
    r" █████                       ▒▒██████",
    r"▒▒▒▒▒                         ▒▒▒▒▒▒",
];

const L_DOLLAR: &[&str] = &[
    r" $$$$$$\   $$$$$$\   $$$$$$\  $$\",
    r"$$  __$$\ $$  __$$\ $$  __$$\ \__|",
    r"$$ /  $$ |$$ |  \__|$$ /  $$ |$$\",
    r"$$ |  $$ |$$ |      $$ |  $$ |$$ |",
    r"$$$$$$$  |$$ |      \$$$$$$  |$$ |",
    r"$$  ____/ \__|       \______/ $$ |",
    r"$$ |                    $$\   $$ |",
    r"$$ |                    \$$$$$$  |",
    r"\__|                     \______/",
];

const M_LINE: &[&str] = &[r"┏━┓┏━┓┏━┓ ┏┓", r"┣━┛┣┳┛┃ ┃  ┃", r"╹  ╹┗╸┗━┛┗━┛"];

const M_BLOCK: &[&str] = &[
    r"                   ▀▀",
    r"████▄ ████▄ ▄███▄  ██",
    r"██ ██ ██ ▀▀ ██ ██ ▀██",
    r"████▀ ██    ▀███▀  ██",
    r"██                 ██",
    r"▀▀               ▀▀▀",
];

const S_QUAD: &[&str] = &[r"       ▘", r"▛▌▛▘▛▌ ▌", r"▙▌▌ ▙▌ ▌", r"▌     ▙▌"];

const S_THIN: &[&str] = &[r"      •", r"┏┓┏┓┏┓┓", r"┣┛┛ ┗┛┃", r"┛     ┛"];

const WORD: &[&str] = &["proj"];

// each tier's looks; a launch shows one of them, chosen by its seed
const XL: &[&[&str]] = &[XL_FRONT, XL_SIDE, XL_OPEN, XL_TILT];
const L: &[&[&str]] = &[L_SHADOW, L_LIGHT, L_DARK];
const L_ASCII: &[&[&str]] = &[L_DOLLAR];
const M: &[&[&str]] = &[M_LINE, M_BLOCK];
const S: &[&[&str]] = &[S_QUAD, S_THIN];

pub fn variants(tier: Tier, ascii: bool) -> &'static [&'static [&'static str]] {
    match (tier, ascii) {
        (Tier::Xl, _) => XL,
        (Tier::L, false) => L,
        (Tier::L, true) => L_ASCII,
        (Tier::M, false) => M,
        (Tier::S, false) => S,
        (Tier::M | Tier::S, true) => &[WORD],
    }
}

// a fresh seed per process, so each launch can open on a different look
pub fn launch_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let mut z = nanos ^ u64::from(std::process::id()).rotate_left(32);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

// one look of one tier
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Art {
    pub tier: Tier,
    pub rows: &'static [&'static str],
}

impl Art {
    pub fn new(tier: Tier, ascii: bool, seed: u64) -> Self {
        let v = variants(tier, ascii);
        Self {
            tier,
            rows: v[(seed % v.len() as u64) as usize],
        }
    }

    // columns and rows of the art alone
    pub fn size(self) -> (u16, u16) {
        (
            self.rows.iter().map(|l| str_width(l)).max().unwrap_or(0) as u16,
            self.rows.len() as u16,
        )
    }

    // mark, gap and wordmark side by side
    pub fn band(self, ascii: bool) -> (u16, u16) {
        let (mw, mh) = mark_size(mark(self.tier), ascii);
        let (ww, wh) = self.size();
        (mw + gap(self.tier) + ww, mh.max(wh))
    }

    // the distinct glyphs of the art, for scrambling
    pub fn glyphs(self) -> Vec<char> {
        let mut g: Vec<char> = self
            .rows
            .iter()
            .flat_map(|l| l.chars())
            .filter(|c| *c != ' ')
            .collect();
        g.sort_unstable();
        g.dedup();
        g
    }
}

// the mark that sits to the left of this tier
pub fn mark(tier: Tier) -> LogoSize {
    match tier {
        Tier::Xl | Tier::L => LogoSize::Large,
        Tier::M => LogoSize::Medium,
        Tier::S => LogoSize::Bar,
    }
}

pub fn gap(tier: Tier) -> u16 {
    match tier {
        Tier::Xl | Tier::L => 3,
        Tier::M | Tier::S => 2,
    }
}

// the largest tier whose look for this seed fits the width and, with the lines under it, the height
pub fn pick(w: u16, h: u16, ascii: bool, seed: u64) -> Option<Art> {
    let h = h.checked_sub(BELOW)?;
    TIERS
        .into_iter()
        .map(|t| Art::new(t, ascii, seed))
        .find(|a| {
            let (bw, bh) = a.band(ascii);
            bw <= w && bh <= h
        })
}

// `cell` gets the column and row inside the art and its glyph, and returns what to draw there
pub fn draw(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    right: u16,
    art: Art,
    mut cell: impl FnMut(u16, u16, char) -> Option<(char, Style)>,
) {
    let mut utf = [0u8; 4];
    for (row, line) in art.rows.iter().enumerate() {
        let row = row as u16;
        let mut col = 0u16;
        for ch in line.chars() {
            let w = str_width(ch.encode_utf8(&mut utf)) as u16;
            if ch != ' '
                && let Some((g, st)) = cell(col, row, ch)
            {
                put(buf, x + col, y + row, g.encode_utf8(&mut utf), right, st);
            }
            col += w;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;

    fn plain(buf: &Buffer) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    fn drawn(art: Art) -> Vec<String> {
        let (w, h) = art.size();
        let mut buf = Buffer::empty(Rect::new(0, 0, w + 2, h + 1));
        draw(&mut buf, 0, 0, w + 2, art, |_, _, c| {
            Some((c, Style::new()))
        });
        plain(&buf)
    }

    fn every_art() -> Vec<(Art, bool)> {
        let mut all = Vec::new();
        for ascii in [false, true] {
            for tier in TIERS {
                for seed in 0..variants(tier, ascii).len() as u64 {
                    all.push((Art::new(tier, ascii, seed), ascii));
                }
            }
        }
        all
    }

    #[test]
    fn every_look_has_trimmed_rows_inside_its_stated_size() {
        for (art, _) in every_art() {
            let (w, h) = art.size();
            let r = art.rows;
            assert_eq!(usize::from(h), r.len(), "{art:?}");
            assert!(w > 0 && h > 0, "{art:?}");
            assert!(r.iter().all(|l| l.trim_end() == *l), "{art:?} trailing");
            assert!(r.first().is_some_and(|l| !l.is_empty()), "{art:?} leading");
            assert!(r.last().is_some_and(|l| !l.is_empty()), "{art:?} closing");
            assert!(r.iter().any(|l| str_width(l) == usize::from(w)));
        }
        assert_eq!(Art::new(Tier::Xl, false, 0).size(), (55, 11));
        assert_eq!(Art::new(Tier::L, false, 0).size(), (33, 6));
        assert_eq!(Art::new(Tier::L, true, 0).size(), (34, 9));
        assert_eq!(Art::new(Tier::M, false, 0).size(), (12, 3));
        assert_eq!(Art::new(Tier::S, false, 0).size(), (8, 4));
        assert_eq!(Art::new(Tier::M, true, 0).size(), (4, 1));
    }

    #[test]
    fn size_matches_what_is_drawn() {
        for (art, ascii) in every_art() {
            let (w, h) = art.size();
            let out = drawn(art);
            let widest = out.iter().map(|l| str_width(l)).max().unwrap_or(0);
            assert_eq!(widest, usize::from(w), "{art:?} ascii={ascii}");
            assert!(
                out[usize::from(h)..].iter().all(|l| l.is_empty()),
                "nothing below the art"
            );
            for (got, want) in out.iter().zip(art.rows) {
                assert_eq!(got, want, "{art:?} ascii={ascii}");
            }
        }
    }

    #[test]
    fn ascii_mode_never_draws_non_ascii() {
        for (art, ascii) in every_art() {
            if ascii {
                assert!(drawn(art).iter().all(|l| l.is_ascii()), "{art:?}");
                assert!(art.glyphs().iter().all(char::is_ascii), "{art:?}");
            }
        }
    }

    #[test]
    fn each_seed_opens_on_another_look_and_cycles_through_all_of_them() {
        for ascii in [false, true] {
            for tier in TIERS {
                let n = variants(tier, ascii).len() as u64;
                let seen: Vec<_> = (0..n).map(|s| Art::new(tier, ascii, s).rows).collect();
                for (i, a) in seen.iter().enumerate() {
                    assert!(!seen[i + 1..].contains(a), "{tier:?} repeats a look");
                }
                assert_eq!(Art::new(tier, ascii, n).rows, seen[0], "{tier:?} wraps");
            }
        }
        assert_eq!(variants(Tier::Xl, false).len(), 4, "four orientations");
    }

    #[test]
    fn pick_falls_back_through_the_tiers_as_the_area_shrinks() {
        let tier = |w, h, ascii| pick(w, h, ascii, 0).map(|a| a.tier);
        assert_eq!(tier(120, 40, false), Some(Tier::Xl));
        assert_eq!(tier(60, 14, false), Some(Tier::L));
        assert_eq!(tier(30, 8, false), Some(Tier::M));
        assert_eq!(tier(14, 7, false), Some(Tier::S));
        assert_eq!(tier(10, 3, false), None);
        assert_eq!(tier(120, 40, true), Some(Tier::Xl));
        assert_eq!(tier(60, 14, true), Some(Tier::L));
        assert_eq!(tier(30, 8, true), Some(Tier::M));
        assert_eq!(tier(10, 5, true), Some(Tier::S));
        assert_eq!(tier(200, 2, false), None, "no room under the band");
    }

    #[test]
    fn the_picked_band_and_its_lines_fit_the_area_for_every_seed() {
        for ascii in [false, true] {
            for seed in 0..12 {
                for w in (8..140).step_by(3) {
                    for h in 0..44 {
                        if let Some(a) = pick(w, h, ascii, seed) {
                            let (bw, bh) = a.band(ascii);
                            assert!(bw <= w && bh + BELOW <= h, "{a:?} {w}x{h}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn glyph_sets_come_from_the_art_itself() {
        let g = Art::new(Tier::L, false, 0).glyphs();
        assert!(g.contains(&'█') && g.contains(&'╗') && !g.contains(&' '));
        assert_eq!(
            Art::new(Tier::M, true, 0).glyphs(),
            vec!['j', 'o', 'p', 'r']
        );
    }

    #[test]
    fn launch_seeds_differ_between_calls() {
        let a = launch_seed();
        std::thread::sleep(std::time::Duration::from_millis(1));
        assert_ne!(a, launch_seed());
    }
}
