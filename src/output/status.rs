// the styled form of `proj status`: one block per running session, built from the session's line report
use super::layout::{Col, INDENT, kv, spaces, table};
use super::style::{Line, Seg, seg};
use super::{Mark, Out};
use crate::tui::{
    unescape,
    view::{clean, fmt_bytes, fmt_count, fmt_rtt, fmt_utc},
    widgets::str_width,
};

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split(' ')
        .skip(1)
        .find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
}

fn val(line: &str, key: &str) -> String {
    field(line, key)
        .map(|v| clean(&unescape(v), 120))
        .unwrap_or_default()
}

fn num(line: &str, key: &str) -> u64 {
    field(line, key).and_then(|v| v.parse().ok()).unwrap_or(0)
}

fn session(out: &Out, report: &str) -> Vec<Line> {
    let t = &out.theme;
    let mut lines = Vec::new();
    let mut peers: Vec<Vec<Seg>> = Vec::new();
    let mut notices: Vec<Line> = Vec::new();
    let mut after: Vec<Line> = Vec::new();
    let mut rows: Vec<Line> = Vec::new();
    for line in report.lines() {
        match line.split(' ').next().unwrap_or("") {
            "session" => {
                let host = val(line, "role") == "host";
                lines.push(
                    Line::new()
                        .plain(spaces(INDENT))
                        .s(val(line, "role"), t.accent)
                        .plain("  ")
                        .s(val(line, "project"), t.bold)
                        .plain("  ")
                        .s(format!("pid {}", val(line, "pid")), t.dim),
                );
                lines.push(Line::new());
                let place = if host {
                    val(line, "root")
                } else {
                    val(line, "mount")
                };
                let (label, addr) = if host {
                    ("Listening", val(line, "listen"))
                } else {
                    ("Host", val(line, "host"))
                };
                let place_label = if host { "Root" } else { "Mount" };
                for (l, v) in [(place_label, place), (label, addr)] {
                    let mut r = kv(l, 9, vec![seg(v, t.text)], t);
                    r.0.insert(0, seg(spaces(INDENT), ratatui::style::Style::new()));
                    rows.push(r);
                }
            }
            "peer" => {
                let state = val(line, "state");
                let style = if state == "live" { t.ok } else { t.dim };
                let rtt = u32::try_from(num(line, "rtt_us")).unwrap_or(u32::MAX);
                peers.push(vec![
                    seg(val(line, "name"), t.bold),
                    seg(val(line, "fpr"), t.dim),
                    seg(state, style),
                    seg(fmt_rtt(rtt), t.dim),
                ]);
            }
            "pairing" => after.push(out.status_line(
                Mark::Warn,
                vec![
                    seg(
                        format!("pairing request from {}", val(line, "name")),
                        t.bold,
                    ),
                    seg(format!("  code {}", val(line, "sas")), t.accent),
                ],
            )),
            "stats" => {
                let sep = format!("  {}  ", out.glyphs.sep);
                let parts = [
                    format!("{} files", fmt_count(num(line, "files"))),
                    format!("{} commits", fmt_count(num(line, "commits"))),
                    format!("{} merged", fmt_count(num(line, "merged"))),
                    format!("{} refused", fmt_count(num(line, "refused"))),
                    format!(
                        "cache {} / {}",
                        fmt_bytes(num(line, "cached_bytes")),
                        fmt_bytes(num(line, "cache_cap"))
                    ),
                    format!("skew {} ms", val(line, "skew_ms")),
                ];
                let room = out.width.saturating_sub(INDENT);
                let mut cur = String::new();
                for part in parts {
                    if !cur.is_empty()
                        && str_width(&cur) + str_width(&sep) + str_width(&part) > room
                    {
                        after.push(
                            Line::new()
                                .plain(spaces(INDENT))
                                .s(std::mem::take(&mut cur), t.dim),
                        );
                    }
                    if !cur.is_empty() {
                        cur.push_str(&sep);
                    }
                    cur.push_str(&part);
                }
                after.push(Line::new().plain(spaces(INDENT)).s(cur, t.dim));
            }
            "guest" => after.push(Line::new().plain(spaces(INDENT)).s(
                format!(
                    "cache hits {}  misses {}  fetching {}",
                    fmt_count(num(line, "hits")),
                    fmt_count(num(line, "misses")),
                    num(line, "inflight")
                ),
                t.dim,
            )),
            "notice" => notices.push(
                Line::new()
                    .plain(spaces(INDENT + 2))
                    .s(format!("{} UTC", fmt_utc(num(line, "ts"))), t.dim)
                    .plain("  ")
                    .s(format!("{:<9}", val(line, "kind")), t.text)
                    .plain(" ")
                    .s(val(line, "path"), t.dim),
            ),
            "hint" => after.push(out.hint_line(&val(line, "text").replace('`', ""))),
            _ => {}
        }
    }
    lines.extend(rows);
    if !peers.is_empty() {
        lines.push(Line::new());
        let cols = [
            Col::new("PEER").shrink(10),
            Col::new("FINGERPRINT"),
            Col::new("STATE"),
            Col::new("RTT").right(),
        ];
        lines.extend(table(&cols, &peers, out.width, INDENT, t, &out.glyphs));
    }
    if !after.is_empty() {
        lines.push(Line::new());
        lines.extend(after);
    }
    if !notices.is_empty() {
        let skip = notices.len().saturating_sub(5);
        lines.push(Line::new());
        lines.push(Line::new().plain(spaces(INDENT)).s("recent", t.dim));
        lines.extend(notices.into_iter().skip(skip));
    }
    lines
}

pub fn status(out: &Out, reports: &[String]) -> String {
    let mut lines = Vec::new();
    for (i, r) in reports.iter().enumerate() {
        if i > 0 {
            lines.push(Line::new());
        }
        lines.extend(session(out, r));
    }
    out.lines(&lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::style::strip_ansi;
    use crate::settings::Motion;
    use crate::tui::theme::{Depth, Tone};

    const REPORT: &str = "session role=host pid=77 project=demo root=/r listen=0.0.0.0:47474\n\
        peer id=1 name=mac%1B%5B2J fpr=ab12 state=live rtt_us=2000\n\
        stats files=1234 commits=5 merged=0 refused=0 cached_bytes=1024 cache_cap=2048 skew_ms=3\n\
        notice ts=3661000 kind=created path=a.txt\n\
        hint text=hello%20world\n";

    #[test]
    fn a_host_session_renders_as_labelled_blocks() {
        let o = Out::fixed(80, Depth::True, Tone::Dark, true, Motion::Full);
        let s = status(&o, &[REPORT.to_owned()]);
        let p = strip_ansi(&s);
        assert!(
            p.starts_with("  host  demo  pid 77\n\n  Root       /r\n  Listening  0.0.0.0:47474\n"),
            "{p}"
        );
        assert!(
            p.contains("PEER")
                && p.contains("FINGERPRINT")
                && p.contains("live")
                && p.contains("2.0 ms"),
            "{p}"
        );
        assert!(
            p.contains("1,234 files  ·  5 commits") && p.contains("skew 3 ms"),
            "{p}"
        );
        assert!(
            p.contains("01:01:01 UTC  created   a.txt") && p.contains("› hello world"),
            "{p}"
        );
        assert!(
            !p.contains('\u{1b}'),
            "peer-supplied escape bytes are cleaned: {p:?}"
        );
        assert!(s.contains("\x1b["));
        assert!(p.lines().all(|l| crate::tui::widgets::str_width(l) <= 80));
    }

    #[test]
    fn several_sessions_are_separated_by_a_blank_line() {
        let o = Out::fixed(80, Depth::True, Tone::Dark, true, Motion::Full);
        let p = strip_ansi(&status(
            &o,
            &[
                REPORT.to_owned(),
                "session role=guest pid=9 project=g mount=/m host=1.2.3.4:5\n".to_owned(),
            ],
        ));
        assert!(
            p.contains("\n\n  guest  g  pid 9\n\n  Mount      /m\n  Host       1.2.3.4:5\n"),
            "{p}"
        );
    }

    #[test]
    fn every_peer_supplied_field_is_cleaned() {
        let o = Out::fixed(80, Depth::True, Tone::Dark, true, Motion::Full);
        let r = "session role=guest pid=9 project=g%1B%5B2J mount=/m%1B%5B2J host=1.2.3.4:5%07\n\
            pairing name=a%1B%5B2J%E2%80%AEb sas=1%1B%5B2J\n\
            notice ts=1 kind=k%1B%5B2J path=p%E2%80%AE%1B%5B2J\n\
            hint text=h%1B%5B2J\n";
        let p = strip_ansi(&status(&o, &[r.to_owned()]));
        assert!(
            !p.chars()
                .any(|c| c != '\n' && crate::tui::view::is_hidden_char(c)),
            "{p:?}"
        );
    }
}
