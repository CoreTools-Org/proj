use crate::tui::anim::SPINNER;

// the small set of marks the one-shot commands draw with, in a unicode and an ascii form
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Glyphs {
    pub unicode: bool,
    pub ok: &'static str,
    pub warn: &'static str,
    pub fail: &'static str,
    pub info: &'static str,
    pub on: &'static str,
    pub off: &'static str,
    pub arrow: &'static str,
    pub pointer: &'static str,
    pub sep: &'static str,
    pub ell: &'static str,
    pub tl: &'static str,
    pub tr: &'static str,
    pub bl: &'static str,
    pub br: &'static str,
    pub h: &'static str,
    pub v: &'static str,
    pub fill: &'static str,
    pub part: [&'static str; 7],
    pub track: &'static str,
    pub spin: &'static [&'static str],
}

const ASCII_SPIN: [&str; 4] = ["|", "/", "-", "\\"];

impl Glyphs {
    pub const UNICODE: Glyphs = Glyphs {
        unicode: true,
        ok: "✓",
        warn: "▲",
        fail: "✗",
        info: "●",
        on: "●",
        off: "○",
        arrow: "→",
        pointer: "›",
        sep: "·",
        ell: "…",
        tl: "╭",
        tr: "╮",
        bl: "╰",
        br: "╯",
        h: "─",
        v: "│",
        fill: "█",
        part: ["▏", "▎", "▍", "▌", "▋", "▊", "▉"],
        track: "░",
        spin: &SPINNER,
    };

    pub const ASCII: Glyphs = Glyphs {
        unicode: false,
        ok: "+",
        warn: "!",
        fail: "x",
        info: "*",
        on: "*",
        off: "o",
        arrow: "->",
        pointer: ">",
        sep: "-",
        ell: "...",
        tl: "+",
        tr: "+",
        bl: "+",
        br: "+",
        h: "-",
        v: "|",
        fill: "#",
        part: [""; 7],
        track: ".",
        spin: &ASCII_SPIN,
    };

    pub fn new(unicode: bool) -> Self {
        if unicode { Self::UNICODE } else { Self::ASCII }
    }

    pub fn detect() -> Self {
        let var = |k: &str| std::env::var(k).ok();
        Self::new(utf8_locale(
            var("LC_ALL").as_deref(),
            var("LC_CTYPE").as_deref(),
            var("LANG").as_deref(),
        ))
    }

    // partial bar cells need glyphs that only the unicode set has
    pub fn partial(&self) -> bool {
        self.unicode
    }
}

// the first locale variable that is set decides, like setlocale does
pub fn utf8_locale(lc_all: Option<&str>, lc_ctype: Option<&str>, lang: Option<&str>) -> bool {
    [lc_all, lc_ctype, lang]
        .into_iter()
        .flatten()
        .find(|v| !v.is_empty())
        .is_some_and(|v| {
            let l = v.to_ascii_lowercase();
            l.contains("utf-8") || l.contains("utf8")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_set_locale_variable_decides() {
        assert!(utf8_locale(None, None, Some("en_US.UTF-8")));
        assert!(utf8_locale(Some("C.utf8"), None, Some("C")));
        assert!(!utf8_locale(
            Some("C"),
            Some("en_US.UTF-8"),
            Some("en_US.UTF-8")
        ));
        assert!(utf8_locale(Some(""), None, Some("de_DE.UTF-8")));
        assert!(!utf8_locale(None, None, None));
        assert!(!utf8_locale(None, None, Some("POSIX")));
    }

    #[test]
    fn the_ascii_set_has_no_wide_characters() {
        let g = Glyphs::ASCII;
        for s in [
            g.ok, g.warn, g.fail, g.info, g.on, g.off, g.arrow, g.pointer, g.sep, g.ell, g.tl,
            g.tr, g.bl, g.br, g.h, g.v, g.fill, g.track,
        ] {
            assert!(s.is_ascii(), "{s}");
        }
        assert!(g.spin.iter().all(|s| s.is_ascii()));
        assert!(!g.partial() && Glyphs::UNICODE.partial());
    }
}
