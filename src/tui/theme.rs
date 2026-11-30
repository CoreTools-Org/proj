use ratatui::style::{Color, Modifier, Style};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    Mono,
    Ansi16,
    Ansi256,
    True,
}

impl Depth {
    pub fn detect() -> Self {
        let var = |k: &str| std::env::var(k).ok();
        Self::from_env(
            var("NO_COLOR").as_deref(),
            var("COLORTERM").as_deref(),
            var("TERM").as_deref(),
        )
    }

    pub fn from_env(no_color: Option<&str>, colorterm: Option<&str>, term: Option<&str>) -> Self {
        if no_color.is_some_and(|v| !v.is_empty()) || term == Some("dumb") {
            return Self::Mono;
        }
        let ct = colorterm.unwrap_or("").to_ascii_lowercase();
        if ct == "truecolor" || ct == "24bit" {
            return Self::True;
        }
        let term = term.unwrap_or("");
        const RICH: [&str; 5] = ["kitty", "alacritty", "foot", "wezterm", "ghostty"];
        if term.contains("256") || term.contains("direct") || RICH.iter().any(|n| term.contains(n))
        {
            Self::Ansi256
        } else {
            Self::Ansi16
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub fn mix(self, o: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        let l = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8;
        Self(l(self.0, o.0), l(self.1, o.1), l(self.2, o.2))
    }

    fn dist(self, o: Self) -> u32 {
        let d = |a: u8, b: u8| (i32::from(a) - i32::from(b)).unsigned_abs();
        let (r, g, b) = (d(self.0, o.0), d(self.1, o.1), d(self.2, o.2));
        2 * r * r + 4 * g * g + 3 * b * b
    }
}

// the dark values are the constants, the light partners live in LIGHT
pub const ACCENT: Rgb = Rgb(255, 107, 44);
// the far end of the accent gradient: a lighter ember of the same hue
pub const EMBER: Rgb = Rgb(255, 163, 102);
pub const VIOLET: Rgb = Rgb(167, 139, 250);
// live #3ddc84
pub const OK: Rgb = Rgb(61, 220, 132);
pub const WARN: Rgb = Rgb(251, 191, 36);
pub const ERR: Rgb = Rgb(248, 113, 113);
// progress states (connecting, syncing) take a soft tint of the accent; the site has no blue
pub const INFO: Rgb = Rgb(255, 140, 84);
// text #f1f0ed, text-2 #b4b4b8, muted #8a8a90
pub const TEXT: Rgb = Rgb(241, 240, 237);
pub const TEXT2: Rgb = Rgb(180, 180, 184);
pub const DIM: Rgb = Rgb(138, 138, 144);
// line-2 lifted far enough to read as a hairline and as faint text
pub const FAINT: Rgb = Rgb(58, 59, 64);
// surface-3 #1e1f23: selection and bar tracks
pub const TRACK: Rgb = Rgb(30, 31, 35);
pub const WHITE: Rgb = Rgb(255, 255, 255);
// the terminal background is unknown; the site backgrounds stand in for it while a colour fades toward it
pub const BG_DARK: Rgb = Rgb(8, 9, 10);
pub const BG_LIGHT: Rgb = Rgb(246, 245, 242);

// the palette for light backgrounds: each dark-mode constant has a darker partner of at least 4.5:1 against white
const LIGHT: [(Rgb, Rgb); 13] = [
    // accent ink #c2410c
    (ACCENT, Rgb(194, 65, 12)),
    (EMBER, Rgb(154, 52, 18)),
    (VIOLET, Rgb(100, 52, 200)),
    // live #15803d
    (OK, Rgb(21, 128, 61)),
    (WARN, Rgb(146, 84, 4)),
    (ERR, Rgb(176, 32, 32)),
    (INFO, Rgb(180, 66, 20)),
    // text #111113, text-2 #3d3d42, muted #6b6b72
    (TEXT, Rgb(17, 17, 19)),
    (TEXT2, Rgb(61, 61, 66)),
    (DIM, Rgb(107, 107, 114)),
    (FAINT, Rgb(140, 140, 146)),
    // surface-2 #efeee9
    (TRACK, Rgb(239, 238, 233)),
    (WHITE, Rgb(17, 17, 19)),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    #[default]
    Dark,
    Light,
}

impl Tone {
    // COLORFGBG is "fg;bg" (sometimes "fg;default;bg"); background 7 or 15 means a light terminal
    pub fn from_colorfgbg(v: Option<&str>) -> Self {
        let bg = v
            .and_then(|s| s.rsplit(';').next())
            .and_then(|b| b.trim().parse::<u8>().ok());
        match bg {
            Some(7 | 15) => Self::Light,
            _ => Self::Dark,
        }
    }

    pub fn detect() -> Self {
        Self::from_colorfgbg(std::env::var("COLORFGBG").ok().as_deref())
    }
}

const ANSI16: [(Color, Rgb); 14] = [
    (Color::Red, Rgb(205, 49, 49)),
    (Color::Green, Rgb(13, 188, 121)),
    (Color::Yellow, Rgb(229, 229, 16)),
    (Color::Blue, Rgb(36, 114, 200)),
    (Color::Magenta, Rgb(188, 63, 188)),
    (Color::Cyan, Rgb(17, 168, 205)),
    (Color::Gray, Rgb(204, 204, 204)),
    (Color::DarkGray, Rgb(102, 102, 102)),
    (Color::LightRed, Rgb(241, 76, 76)),
    (Color::LightGreen, Rgb(35, 209, 139)),
    (Color::LightYellow, Rgb(245, 245, 67)),
    (Color::LightBlue, Rgb(59, 142, 234)),
    (Color::LightMagenta, Rgb(214, 112, 214)),
    (Color::LightCyan, Rgb(41, 184, 219)),
];

fn cube(v: u8) -> (u8, u8) {
    const STEPS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let i = STEPS
        .iter()
        .enumerate()
        .min_by_key(|(_, s)| (i32::from(**s) - i32::from(v)).unsigned_abs())
        .map_or(0, |(i, _)| i);
    (i as u8, STEPS[i])
}

fn xterm256(c: Rgb) -> u8 {
    let ((ri, rv), (gi, gv), (bi, bv)) = (cube(c.0), cube(c.1), cube(c.2));
    let cube_idx = 16 + 36 * ri + 6 * gi + bi;
    let avg = ((u16::from(c.0) + u16::from(c.1) + u16::from(c.2)) / 3) as u8;
    let gi = (avg.saturating_sub(3) / 10).min(23);
    let gray = 8 + 10 * gi;
    if Rgb(gray, gray, gray).dist(c) < Rgb(rv, gv, bv).dist(c) {
        232 + gi
    } else {
        cube_idx
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub depth: Depth,
    pub tone: Tone,
    pub text: Style,
    pub bold: Style,
    // the site's text-2: secondary copy that still reads as text
    pub soft: Style,
    pub dim: Style,
    pub faint: Style,
    pub border: Style,
    pub ok: Style,
    pub warn: Style,
    pub err: Style,
    pub info: Style,
    pub accent: Style,
    pub sel: Style,
    pub key: Style,
    // the terminal cannot show box drawing or block glyphs; draw plain ascii instead
    pub ascii: bool,
}

// true when the locale says the terminal speaks utf-8
pub fn utf8_locale(lc_all: Option<&str>, lc_ctype: Option<&str>, lang: Option<&str>) -> bool {
    let v = [lc_all, lc_ctype, lang]
        .into_iter()
        .flatten()
        .find(|s| !s.is_empty());
    match v {
        Some(s) => {
            let s = s.to_ascii_lowercase();
            s.contains("utf-8") || s.contains("utf8")
        }
        // no locale at all: modern terminals default to utf-8
        None => true,
    }
}

impl Theme {
    pub fn new(depth: Depth) -> Self {
        Self::with_tone(depth, Tone::Dark)
    }

    pub fn with_ascii(mut self, on: bool) -> Self {
        self.ascii = on;
        self
    }

    // the assumed background and foreground of this tone, for fades
    pub fn bg_rgb(&self) -> Rgb {
        if self.tone == Tone::Light {
            BG_LIGHT
        } else {
            BG_DARK
        }
    }

    pub fn fg_rgb(&self) -> Rgb {
        self.tone_rgb(TEXT)
    }

    // a background `level` of the way from the terminal background toward `c`; None where colour depth cannot show it
    pub fn wash(&self, c: Rgb, level: f32) -> Option<Color> {
        match self.depth {
            Depth::True | Depth::Ansi256 => {
                Some(self.color_raw(self.bg_rgb().mix(self.tone_rgb(c), level)))
            }
            _ => None,
        }
    }

    // a colour as is, without the tone swap
    pub fn color_raw(&self, c: Rgb) -> Color {
        match self.depth {
            Depth::Mono => Color::Reset,
            Depth::True => Color::Rgb(c.0, c.1, c.2),
            Depth::Ansi256 => Color::Indexed(xterm256(c)),
            Depth::Ansi16 => ANSI16
                .iter()
                .min_by_key(|(_, rgb)| rgb.dist(c))
                .map_or(Color::Reset, |(col, _)| *col),
        }
    }

    pub fn with_tone(depth: Depth, tone: Tone) -> Self {
        let mut t = Self {
            ascii: false,
            depth,
            tone,
            text: Style::new(),
            bold: Style::new().add_modifier(Modifier::BOLD),
            soft: Style::new(),
            dim: Style::new(),
            faint: Style::new(),
            border: Style::new(),
            ok: Style::new(),
            warn: Style::new(),
            err: Style::new(),
            info: Style::new(),
            accent: Style::new(),
            sel: Style::new(),
            key: Style::new(),
        };
        if depth == Depth::Mono {
            t.dim = Style::new().add_modifier(Modifier::DIM);
            t.faint = t.dim;
            t.ok = t.bold;
            t.warn = t.bold;
            t.err = t.bold.add_modifier(Modifier::UNDERLINED);
            t.info = Style::new();
            t.accent = t.bold;
            t.sel = Style::new().add_modifier(Modifier::REVERSED);
            t.key = t.bold;
            return t;
        }
        t.soft = Style::new().fg(t.color(TEXT2));
        t.dim = Style::new().fg(t.color(DIM));
        t.faint = Style::new().fg(t.color(FAINT));
        t.border = Style::new().fg(t.color(FAINT));
        t.ok = Style::new().fg(t.color(OK));
        t.warn = Style::new().fg(t.color(WARN));
        t.err = Style::new().fg(t.color(ERR));
        t.info = Style::new().fg(t.color(INFO));
        t.accent = Style::new().fg(t.color(ACCENT));
        t.key = Style::new()
            .fg(t.color(ACCENT))
            .add_modifier(Modifier::BOLD);
        t.sel = if depth == Depth::Ansi16 {
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            Style::new().bg(t.color(TRACK))
        };
        if depth == Depth::Ansi16 {
            // bright black can equal the background, so dim text and borders avoid it
            t.dim = Style::new().add_modifier(Modifier::DIM);
            t.faint = Style::new().fg(Color::Gray).add_modifier(Modifier::DIM);
            t.border = Style::new().fg(Color::Gray);
        }
        t
    }

    pub fn mono(&self) -> bool {
        self.depth == Depth::Mono
    }

    // the tone's version of a palette constant; any other colour passes through
    pub fn tone_rgb(&self, c: Rgb) -> Rgb {
        if self.tone == Tone::Dark {
            return c;
        }
        LIGHT.iter().find(|(d, _)| *d == c).map_or(c, |(_, l)| *l)
    }

    pub fn color(&self, c: Rgb) -> Color {
        let orig = c;
        let c = self.tone_rgb(c);
        match self.depth {
            Depth::Mono => Color::Reset,
            Depth::True => Color::Rgb(c.0, c.1, c.2),
            Depth::Ansi256 => Color::Indexed(xterm256(c)),
            // sixteen colours have no orange: the accent family takes bright red, errors keep the standard red
            Depth::Ansi16 => match orig {
                ACCENT | INFO => Color::LightRed,
                EMBER => Color::Yellow,
                WARN => Color::Yellow,
                ERR => Color::Red,
                OK => Color::Green,
                TEXT2 | DIM | FAINT => Color::Gray,
                _ => ANSI16
                    .iter()
                    .min_by_key(|(_, rgb)| rgb.dist(c))
                    .map_or(Color::Reset, |(col, _)| *col),
            },
        }
    }

    pub fn fg(&self, c: Rgb) -> Style {
        if self.mono() {
            self.bold
        } else if self.depth == Depth::Ansi16 && c == DIM {
            self.dim
        } else if self.depth == Depth::Ansi16 && c == FAINT {
            self.faint
        } else {
            Style::new().fg(self.color(c))
        }
    }

    pub fn grad_rgb(t: f32) -> Rgb {
        ACCENT.mix(EMBER, t)
    }

    // the gradient in this tone's endpoints
    pub fn grad_at(&self, t: f32) -> Rgb {
        self.tone_rgb(ACCENT).mix(self.tone_rgb(EMBER), t)
    }

    // signature accent gradient, 0 is the accent and 1 its lighter ember
    pub fn grad(&self, t: f32) -> Style {
        self.fg(self.grad_at(t))
    }

    // border colour between idle and focused, p in 0..1
    pub fn ring(&self, p: f32) -> Style {
        if self.mono() {
            return if p >= 0.5 { self.bold } else { self.border };
        }
        if p <= 0.0 {
            self.border
        } else if p >= 1.0 {
            self.accent
        } else {
            Style::new().fg(self.color(self.tone_rgb(FAINT).mix(self.tone_rgb(ACCENT), p)))
        }
    }

    // track colour for bars: a background in rich modes, a glyph in poor ones
    pub fn track(&self) -> Option<Color> {
        matches!(self.depth, Depth::True | Depth::Ansi256).then(|| self.color(TRACK))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_detection_honours_no_color_and_dumb() {
        assert_eq!(
            Depth::from_env(Some("1"), Some("truecolor"), Some("xterm-256color")),
            Depth::Mono
        );
        assert_eq!(
            Depth::from_env(Some(""), Some("truecolor"), None),
            Depth::True
        );
        assert_eq!(Depth::from_env(None, None, Some("dumb")), Depth::Mono);
        assert_eq!(
            Depth::from_env(None, Some("24bit"), Some("xterm")),
            Depth::True
        );
        assert_eq!(
            Depth::from_env(None, None, Some("xterm-256color")),
            Depth::Ansi256
        );
        assert_eq!(Depth::from_env(None, None, Some("xterm")), Depth::Ansi16);
    }

    #[test]
    fn modern_terminals_without_colorterm_get_at_least_256_colours() {
        for term in [
            "xterm-kitty",
            "alacritty",
            "foot",
            "wezterm",
            "xterm-ghostty",
            "screen-256color",
        ] {
            assert_eq!(
                Depth::from_env(None, None, Some(term)),
                Depth::Ansi256,
                "{term}"
            );
        }
        assert_eq!(
            Depth::from_env(Some("1"), None, Some("xterm-kitty")),
            Depth::Mono
        );
        assert_eq!(Depth::from_env(None, None, Some("linux")), Depth::Ansi16);
        assert_eq!(Depth::from_env(None, None, None), Depth::Ansi16);
    }

    #[test]
    fn sixteen_colour_accents_use_fixed_roles_and_never_bright_black() {
        let t = Theme::new(Depth::Ansi16);
        assert_eq!(t.color(ACCENT), Color::LightRed);
        assert_eq!(t.color(WARN), Color::Yellow);
        assert_eq!(t.color(ERR), Color::Red);
        assert_eq!(t.color(OK), Color::Green);
        assert_eq!(t.accent.fg, Some(Color::LightRed));
        assert_ne!(t.accent.fg, t.err.fg, "the accent never reads as an error");
        assert_eq!(t.warn.fg, Some(Color::Yellow));
        assert_eq!(t.err.fg, Some(Color::Red));
        assert_eq!(t.ok.fg, Some(Color::Green));
        assert!(t.dim.add_modifier.contains(Modifier::DIM));
        assert!(t.faint.add_modifier.contains(Modifier::DIM));
        assert_ne!(t.border, t.dim);
        assert_ne!(t.border, t.faint);
        assert_ne!(t.dim, t.faint);
        for s in [t.dim, t.faint, t.border] {
            assert_ne!(s.fg, Some(Color::DarkGray));
            assert_ne!(s.fg, Some(Color::Black));
        }
        assert_eq!(t.fg(DIM), t.dim);
        assert_eq!(t.fg(FAINT), t.faint);
    }

    fn luminance(c: Rgb) -> f64 {
        let lin = |v: u8| {
            let s = f64::from(v) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c.0) + 0.7152 * lin(c.1) + 0.0722 * lin(c.2)
    }

    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn text_colours_keep_wcag_contrast_in_both_tones() {
        let words = [ACCENT, EMBER, VIOLET, OK, WARN, ERR, INFO, TEXT2, DIM];
        let dark = Theme::with_tone(Depth::True, Tone::Dark);
        let light = Theme::with_tone(Depth::True, Tone::Light);
        for c in words {
            assert!(
                contrast(dark.tone_rgb(c), Rgb(16, 18, 26)) >= 4.5,
                "dark {c:?}"
            );
            assert!(
                contrast(light.tone_rgb(c), Rgb(255, 255, 255)) >= 4.5,
                "light {c:?}"
            );
        }
        assert!(contrast(light.tone_rgb(FAINT), Rgb(255, 255, 255)) >= 3.0);
    }

    #[test]
    fn the_light_tone_only_changes_colours_and_dark_is_the_default() {
        assert_eq!(Theme::new(Depth::True).tone, Tone::Dark);
        let dark = Theme::new(Depth::True);
        let light = Theme::with_tone(Depth::True, Tone::Light);
        assert_ne!(dark.dim, light.dim);
        assert_eq!(dark.bold, light.bold);
        let mono_d = Theme::new(Depth::Mono);
        let mono_l = Theme::with_tone(Depth::Mono, Tone::Light);
        assert_eq!(
            (mono_d.dim, mono_d.sel, mono_d.accent),
            (mono_l.dim, mono_l.sel, mono_l.accent)
        );
    }

    #[test]
    fn tone_follows_colorfgbg_and_the_ring_runs_from_border_to_accent() {
        assert_eq!(Tone::from_colorfgbg(Some("0;15")), Tone::Light);
        assert_eq!(Tone::from_colorfgbg(Some("15;0")), Tone::Dark);
        assert_eq!(Tone::from_colorfgbg(Some("0;default;7")), Tone::Light);
        assert_eq!(Tone::from_colorfgbg(Some("garbage")), Tone::Dark);
        assert_eq!(Tone::from_colorfgbg(None), Tone::Dark);
        let t = Theme::new(Depth::True);
        assert_eq!(t.ring(0.0), t.border);
        assert_eq!(t.ring(1.0), t.accent);
        assert_ne!(t.ring(0.5), t.border);
        let m = Theme::new(Depth::Mono);
        assert_eq!(m.ring(0.0), m.border);
        assert_eq!(m.ring(1.0), m.bold);
    }

    #[test]
    fn true_and_256_colour_styles_follow_the_site_palette() {
        let t = Theme::new(Depth::True);
        assert_eq!(t.dim, Style::new().fg(Color::Rgb(138, 138, 144)));
        assert_eq!(t.border, Style::new().fg(Color::Rgb(58, 59, 64)));
        assert_eq!(t.err.fg, Some(Color::Rgb(248, 113, 113)));
        let t = Theme::new(Depth::Ansi256);
        assert_eq!(t.dim, Style::new().fg(t.color(DIM)));
        assert_eq!(t.border, t.faint);
        assert_eq!(
            t.accent.fg,
            Some(Color::Indexed(202)),
            "the 256-colour accent is the cube's orange"
        );
    }

    #[test]
    fn palette_roles_map_to_the_site_colours_in_every_depth_and_tone() {
        let rgb = |c: Option<Color>| match c {
            Some(Color::Rgb(r, g, b)) => Rgb(r, g, b),
            other => panic!("not a true colour: {other:?}"),
        };
        let dark = Theme::with_tone(Depth::True, Tone::Dark);
        assert_eq!(rgb(dark.accent.fg), Rgb(0xff, 0x6b, 0x2c));
        assert_eq!(rgb(dark.key.fg), Rgb(0xff, 0x6b, 0x2c));
        assert_eq!(rgb(dark.ok.fg), Rgb(0x3d, 0xdc, 0x84));
        assert_eq!(rgb(dark.soft.fg), Rgb(0xb4, 0xb4, 0xb8));
        assert_eq!(rgb(dark.dim.fg), Rgb(0x8a, 0x8a, 0x90));
        assert_eq!(dark.fg_rgb(), Rgb(0xf1, 0xf0, 0xed));
        assert_eq!(dark.bg_rgb(), Rgb(0x08, 0x09, 0x0a));
        assert_eq!(
            dark.ring(1.0),
            dark.accent,
            "the focus ring ends on the accent"
        );
        let light = Theme::with_tone(Depth::True, Tone::Light);
        assert_eq!(rgb(light.accent.fg), Rgb(0xc2, 0x41, 0x0c));
        assert_eq!(rgb(light.ok.fg), Rgb(0x15, 0x80, 0x3d));
        assert_eq!(rgb(light.soft.fg), Rgb(0x3d, 0x3d, 0x42));
        assert_eq!(rgb(light.dim.fg), Rgb(0x6b, 0x6b, 0x72));
        assert_eq!(light.fg_rgb(), Rgb(0x11, 0x11, 0x13));
        assert_eq!(light.bg_rgb(), Rgb(0xf6, 0xf5, 0xf2));
        // the hero gradient stays in the accent family: red well above green and blue at both ends
        for th in [&dark, &light] {
            for x in [0.0, 0.5, 1.0] {
                let c = th.grad_at(x);
                assert!(c.0 > c.1 && c.1 > c.2, "{c:?} at {x}");
            }
        }
        for tone in [Tone::Dark, Tone::Light] {
            let t16 = Theme::with_tone(Depth::Ansi16, tone);
            assert_eq!(t16.accent.fg, Some(Color::LightRed));
            assert_eq!(t16.ok.fg, Some(Color::Green));
            assert_ne!(
                t16.info.fg,
                Some(Color::LightBlue),
                "no blue is left in sixteen colours"
            );
            let mono = Theme::with_tone(Depth::Mono, tone);
            assert_eq!(mono.accent, mono.bold);
            assert_eq!(mono.accent.fg, None);
        }
    }

    #[test]
    fn the_locale_decides_utf8_and_backgrounds_follow_the_tone() {
        assert!(utf8_locale(None, None, Some("en_GB.UTF-8")));
        assert!(utf8_locale(Some("C.utf8"), None, Some("POSIX")));
        assert!(
            !utf8_locale(Some("C"), None, Some("en_GB.UTF-8")),
            "LC_ALL wins"
        );
        assert!(!utf8_locale(None, Some("POSIX"), None));
        assert!(utf8_locale(None, None, None));
        assert!(
            utf8_locale(Some(""), None, Some("en_US.UTF-8")),
            "an empty variable is skipped"
        );
        assert_eq!(Theme::new(Depth::True).bg_rgb(), BG_DARK);
        assert_eq!(
            Theme::with_tone(Depth::True, Tone::Light).bg_rgb(),
            BG_LIGHT
        );
        assert!(Theme::new(Depth::Ansi16).wash(ACCENT, 0.5).is_none());
        assert_eq!(
            Theme::new(Depth::True).wash(ACCENT, 1.0),
            Some(Color::Rgb(255, 107, 44))
        );
        assert!(!Theme::new(Depth::True).ascii && Theme::new(Depth::True).with_ascii(true).ascii);
    }

    #[test]
    fn colours_degrade_per_depth() {
        assert_eq!(Theme::new(Depth::Mono).color(ACCENT), Color::Reset);
        assert_eq!(
            Theme::new(Depth::True).color(ACCENT),
            Color::Rgb(255, 107, 44)
        );
        assert_eq!(
            Theme::new(Depth::Ansi256).color(Rgb(0, 0, 0)),
            Color::Indexed(16)
        );
        assert_eq!(
            Theme::new(Depth::Ansi256).color(Rgb(255, 255, 255)),
            Color::Indexed(231)
        );
        assert_eq!(
            Theme::new(Depth::Ansi256).color(Rgb(128, 128, 128)),
            Color::Indexed(244)
        );
        assert_eq!(Theme::new(Depth::Ansi16).color(ERR), Color::Red);
        assert_eq!(Theme::new(Depth::Ansi16).color(INFO), Color::LightRed);
        assert_eq!(Rgb(0, 0, 0).mix(Rgb(200, 100, 50), 0.5), Rgb(100, 50, 25));
        assert_eq!(Rgb(0, 0, 0).mix(Rgb(200, 100, 50), 7.0), Rgb(200, 100, 50));
    }
}
