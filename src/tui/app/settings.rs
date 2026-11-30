// the interface preferences the shell resolves once at start: motion, tone, colour depth
use crate::{
    settings::{self, Motion, Theme as ThemePref, UiPrefs},
    tui::theme::{Depth, Theme, Tone},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub motion: Motion,
    pub tone: Tone,
    pub depth: Depth,
    pub updates_check: bool,
    // the locale is not utf-8, so glyphs fall back to ascii
    pub ascii: bool,
}

impl Settings {
    pub fn load() -> Self {
        let file = settings::load_default().map(|(s, _)| s);
        let check = file.as_ref().map(|s| s.updates_check()).unwrap_or(true);
        let prefs = settings::prefs_of(&file.unwrap_or_default());
        let var = |k: &str| std::env::var(k).ok();
        let utf8 = crate::tui::theme::utf8_locale(
            var("LC_ALL").as_deref(),
            var("LC_CTYPE").as_deref(),
            var("LANG").as_deref(),
        );
        let mut s = Self::resolve(prefs, Depth::detect(), var("COLORFGBG").as_deref(), check);
        s.ascii = !utf8;
        s
    }

    pub fn resolve(
        prefs: UiPrefs,
        depth: Depth,
        colorfgbg: Option<&str>,
        updates_check: bool,
    ) -> Self {
        let tone = match prefs.theme {
            ThemePref::Dark => Tone::Dark,
            ThemePref::Light => Tone::Light,
            ThemePref::Auto => Tone::from_colorfgbg(colorfgbg),
        };
        Self {
            motion: prefs.motion,
            tone,
            depth,
            updates_check,
            ascii: false,
        }
    }

    pub fn theme(&self) -> Theme {
        Theme::with_tone(self.depth, self.tone).with_ascii(self.ascii)
    }

    // slides and glides run only at full motion, and never without colour or shade
    pub fn glides(&self) -> bool {
        self.motion == Motion::Full
    }

    pub fn depth_is_mono(&self) -> bool {
        self.depth == Depth::Mono
    }

    pub fn animated(&self) -> bool {
        self.motion != Motion::Off
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefs(motion: Motion, theme: ThemePref) -> UiPrefs {
        UiPrefs { motion, theme }
    }

    #[test]
    fn auto_theme_follows_the_terminal_and_explicit_themes_win() {
        let s = Settings::resolve(
            prefs(Motion::Full, ThemePref::Auto),
            Depth::True,
            Some("0;15"),
            true,
        );
        assert_eq!(s.tone, Tone::Light);
        let s = Settings::resolve(
            prefs(Motion::Full, ThemePref::Dark),
            Depth::True,
            Some("0;15"),
            true,
        );
        assert_eq!(s.tone, Tone::Dark);
        let s = Settings::resolve(
            prefs(Motion::Full, ThemePref::Light),
            Depth::True,
            None,
            true,
        );
        assert_eq!(s.tone, Tone::Light);
    }

    #[test]
    fn motion_levels_gate_glides_and_animation() {
        let t = |m| Settings::resolve(prefs(m, ThemePref::Auto), Depth::True, None, true);
        assert!(t(Motion::Full).glides() && t(Motion::Full).animated());
        assert!(!t(Motion::Reduced).glides() && t(Motion::Reduced).animated());
        assert!(!t(Motion::Off).glides() && !t(Motion::Off).animated());
    }

    #[test]
    fn the_theme_carries_depth_and_tone() {
        let s = Settings::resolve(
            prefs(Motion::Full, ThemePref::Light),
            Depth::Mono,
            None,
            false,
        );
        let th = s.theme();
        assert!(th.mono());
        assert_eq!(th.tone, Tone::Light);
        assert!(!s.updates_check);
    }
}
