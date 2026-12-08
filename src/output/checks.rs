// the doctor report: checks grouped under headings, each with a glyph, long details wrapped under their column
use super::layout::{GAP, INDENT, cut, spaces, wrap_words};
use super::style::Line;
use super::{Mark, Out};
use crate::doctor::{self, Check, GROUPS, Level};
use crate::tui::{view::clean, widgets::str_width};

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

pub fn doctor(out: &Out, checks: &[Check]) -> String {
    if !out.styled() {
        return doctor::render(checks);
    }
    let t = &out.theme;
    let name_w = checks
        .iter()
        .map(|c| str_width(c.name))
        .max()
        .unwrap_or(0)
        .min(18);
    let detail_col = INDENT + 2 + 1 + GAP + name_w + GAP;
    let wrap_w = out.width.saturating_sub(detail_col).clamp(30, 90);
    let mut lines: Vec<Line> = Vec::new();
    for group in GROUPS {
        let members: Vec<&Check> = checks
            .iter()
            .filter(|c| doctor::group(c.name) == group)
            .collect();
        if members.is_empty() {
            continue;
        }
        if !lines.is_empty() {
            lines.push(Line::new());
        }
        lines.push(Line::new().plain(spaces(INDENT)).s(group, t.bold));
        for c in members {
            let (mark, name_style, detail_style) = match c.level {
                Level::Pass => (Mark::Ok, t.text, t.dim),
                Level::Info => (Mark::Info, t.dim, t.dim),
                Level::Warn => (Mark::Warn, t.bold, t.text),
                Level::Fail => (Mark::Fail, t.bold, t.text),
            };
            let name = cut(c.name, name_w, out.glyphs.ell);
            let pad = spaces(name_w.saturating_sub(str_width(&name)));
            let detail = wrap_words(&clean(&c.detail, 600), wrap_w);
            for (i, text) in detail.into_iter().enumerate() {
                let l = if i == 0 {
                    Line::new()
                        .plain(spaces(INDENT + 2))
                        .segs([out.mark(mark)])
                        .plain(spaces(GAP))
                        .s(format!("{name}{pad}"), name_style)
                        .plain(spaces(GAP))
                } else {
                    Line::new().plain(spaces(detail_col))
                };
                lines.push(l.s(text, detail_style));
            }
            if let Some(fix) = &c.fix {
                for (i, text) in
                    wrap_words(&clean(&fix.replace('`', ""), 600), wrap_w.saturating_sub(2))
                        .into_iter()
                        .enumerate()
                {
                    let lead = if i == 0 { out.glyphs.pointer } else { " " };
                    lines.push(
                        Line::new()
                            .plain(spaces(detail_col))
                            .s(lead, t.dim)
                            .plain(" ")
                            .s(text, t.accent),
                    );
                }
            }
        }
    }
    let n = |l: Level| checks.iter().filter(|c| c.level == l).count();
    lines.push(Line::new());
    let mut sum = Line::new().plain(spaces(INDENT));
    let parts = [
        (Mark::Ok, count(n(Level::Pass), "passed", "passed")),
        (Mark::Warn, count(n(Level::Warn), "warning", "warnings")),
        (Mark::Fail, count(n(Level::Fail), "failed", "failed")),
    ];
    for (i, (m, text)) in parts.into_iter().enumerate() {
        if i > 0 {
            sum = sum.plain("   ");
        }
        sum = sum.segs([out.mark(m)]).plain(" ").s(text, t.text);
    }
    if n(Level::Info) > 0 {
        sum = sum
            .plain("   ")
            .segs([out.mark(Mark::Info)])
            .plain(" ")
            .s(count(n(Level::Info), "note", "notes"), t.dim);
    }
    lines.push(sum);
    out.lines(&lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::style::strip_ansi;
    use crate::settings::Motion;
    use crate::tui::theme::{Depth, Tone};

    fn c(name: &'static str, level: Level, detail: &str, fix: Option<&str>) -> Check {
        Check {
            name,
            level,
            detail: detail.into(),
            fix: fix.map(Into::into),
            run: None,
        }
    }

    fn sample() -> Vec<Check> {
        vec![
            c("/dev/fuse", Level::Pass, "readable and writable", None),
            c(
                "fusermount3",
                Level::Fail,
                "not found",
                Some("install fuse3"),
            ),
            c("git", Level::Pass, "git version 2", None),
            c("frust", Level::Info, "not installed: proj uses cargo", None),
        ]
    }

    #[test]
    fn plain_doctor_is_the_existing_text() {
        let o = Out::plain(false);
        assert_eq!(doctor(&o, &sample()), doctor::render(&sample()));
        assert!(doctor(&o, &sample()).ends_with("\n2 passed, 0 warnings, 1 failed\n"));
    }

    #[test]
    fn styled_doctor_groups_checks_and_indents_fixes() {
        let o = Out::fixed(80, Depth::True, Tone::Dark, true, Motion::Full);
        let s = doctor(&o, &sample());
        let p = strip_ansi(&s);
        let row = |g: &str, n: &str, d: &str| format!("    {g}  {n:<11}  {d}\n");
        let want = format!(
            "  Mounting\n{}{}{}\n  Tools\n{}{}\n  ✓ 2 passed   ▲ 0 warnings   ✗ 1 failed   ● 1 note\n",
            row("✓", "/dev/fuse", "readable and writable"),
            row("✗", "fusermount3", "not found"),
            " ".repeat(20) + "› install fuse3\n",
            row("✓", "git", "git version 2"),
            row("●", "frust", "not installed: proj uses cargo"),
        );
        assert_eq!(p, want);
        assert!(s.contains("\x1b["));
    }

    #[test]
    fn long_details_wrap_under_their_column_at_80_columns() {
        let o = Out::fixed(80, Depth::Ansi256, Tone::Light, true, Motion::Off);
        let long = "word ".repeat(30);
        let p = strip_ansi(&doctor(
            &o,
            &[c(
                "git",
                Level::Warn,
                long.trim(),
                Some("do the `thing` now"),
            )],
        ));
        assert!(p.lines().all(|l| str_width(l) <= 80), "{p}");
        let rows: Vec<&str> = p.lines().filter(|l| l.contains("word")).collect();
        assert!(
            rows.len() >= 2 && rows[1].starts_with(&" ".repeat(12)),
            "{p}"
        );
        assert!(
            p.contains("▲ 1 warning ") && p.contains("› do the thing now"),
            "{p}"
        );
    }

    #[test]
    fn the_ascii_report_uses_ascii_glyphs() {
        let o = Out::fixed(60, Depth::Ansi16, Tone::Dark, false, Motion::Off);
        let p = strip_ansi(&doctor(&o, &sample()));
        assert!(p.is_ascii(), "{p}");
        assert!(
            p.contains("+  /dev/fuse") && p.contains("x  fusermount3"),
            "{p}"
        );
    }

    #[test]
    fn check_details_and_fixes_carry_no_escapes() {
        let o = Out::fixed(80, Depth::True, Tone::Dark, true, Motion::Off);
        let p = strip_ansi(&doctor(
            &o,
            &[c(
                "git",
                Level::Warn,
                "bad \x1b[2J\u{202e}ref",
                Some("run \x1b[31m`x`\x07"),
            )],
        ));
        assert!(
            !p.chars()
                .any(|ch| ch != '\n' && crate::tui::view::is_hidden_char(ch)),
            "{p:?}"
        );
        assert!(p.contains("bad [2Jref"), "{p}");
    }
}
