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

// paths, commands and replies, which are only worth showing whole
fn long_val(line: &str, key: &str) -> String {
    field(line, key)
        .map(|v| clean(&unescape(v), 4096))
        .unwrap_or_default()
}

fn row(out: &Out, label: &str, value: String) -> Line {
    let mut r = kv(label, 9, vec![seg(value, out.theme.text)], &out.theme);
    r.0.insert(0, seg(spaces(INDENT), ratatui::style::Style::new()));
    r
}

// a value on as many rows as it needs, so what is being approved is never cut off
fn wrapped(out: &Out, label: &str, value: &str) -> Vec<Line> {
    let room = out.width.saturating_sub(INDENT + 12).max(16);
    let mut parts = vec![String::new()];
    let mut used = 0;
    for c in value.chars() {
        let w = str_width(c.encode_utf8(&mut [0; 4]));
        if used + w > room {
            parts.push(String::new());
            used = 0;
        }
        used += w;
        if let Some(p) = parts.last_mut() {
            p.push(c);
        }
    }
    parts
        .into_iter()
        .enumerate()
        .map(|(i, p)| row(out, if i == 0 { label } else { "" }, p))
        .collect()
}

// the styled form of `proj pending`, one block per request
pub fn pending(out: &Out, records: &str) -> String {
    let t = &out.theme;
    let mut lines = Vec::new();
    for (i, line) in records.lines().enumerate() {
        if i > 0 {
            lines.push(Line::new());
        }
        let kind = val(line, "kind");
        let who = val(line, if kind == "exec" { "caller" } else { "name" });
        let mut head = vec![seg(format!("{kind} request from {who}"), t.bold)];
        let code = val(line, "sas");
        if !code.is_empty() {
            head.push(seg(format!("  code {code}"), t.accent));
        }
        lines.push(out.status_line(Mark::Warn, head));
        for (label, value) in approved(line) {
            if !value.is_empty() {
                lines.extend(wrapped(out, label, &value));
            }
        }
        // the commands are joined by a bar, which their own `[viewer|editor]` also holds
        for (i, reply) in long_val(line, "reply").split("|proj ").enumerate() {
            let command = if i == 0 {
                reply.to_owned()
            } else {
                format!("proj {reply}")
            };
            lines.extend(wrapped(out, "Answer", &command));
        }
    }
    out.lines(&lines)
}

// everything an answer to the request agrees to, as rows; an empty value is left out
fn approved(line: &str) -> Vec<(&'static str, String)> {
    let v = |key| long_val(line, key);
    let exec = v("kind") == "exec";
    let asks = match v("ask").as_str() {
        "approve" => "approval of a new machine".to_owned(),
        "raise" => format!("more access for a machine approved as {}", v("from")),
        "vouch" => format!("a machine vouched for by {}", v("by")),
        "peer" if v("dir") == "out" => "a code compare this machine opened".to_owned(),
        "peer" => "a code compare the other machine opened".to_owned(),
        other => other.to_owned(),
    };
    let yes = |key, when: &str| match v(key).as_str() {
        "1" => when.to_owned(),
        "0" => "no".to_owned(),
        _ => String::new(),
    };
    let warning = if v("truncated") == "1" {
        "cut on its way here: more may run than is shown"
    } else if v("unverified") == "true" {
        "the machine's account is not verified"
    } else {
        ""
    };
    vec![
        ("Command", v("argv")),
        ("Folder", v("cwd")),
        ("Shell", yes("shell", "yes, run through the shell")),
        ("Terminal", yes("pty", "yes")),
        ("Input", yes("stdin", "the caller may send it input")),
        ("Env", v("env")),
        ("Limits", v("limits")),
        ("Asks", if exec { String::new() } else { asks }),
        ("Role", v("role")),
        ("Key", v("fpr")),
        ("Root", v("root")),
        ("Id", v("id")),
        ("Warning", warning.to_owned()),
    ]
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
                let mut head = Line::new()
                    .plain(spaces(INDENT))
                    .s(val(line, "role"), t.accent)
                    .plain("  ")
                    .s(val(line, "project"), t.bold)
                    .plain("  ")
                    .s(format!("pid {}", val(line, "pid")), t.dim);
                let version = val(line, "version");
                if !version.is_empty() {
                    head = head.plain("  ").s(format!("proj {version}"), t.dim);
                }
                if val(line, "detached") == "true" {
                    head = head.plain("  ").s("detached", t.accent);
                }
                lines.push(head);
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
                    rows.push(row(out, l, v));
                }
                let log = long_val(line, "log");
                if !log.is_empty() {
                    rows.push(row(out, "Log", log));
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
    fn a_waiting_request_shows_all_that_an_answer_agrees_to() {
        let o = Out::fixed(120, Depth::True, Tone::Dark, true, Motion::Off);
        let shown = |record: &str| strip_ansi(&pending(&o, record));
        let vouched = shown(
            "pending id=pair-1-ab kind=pairing name=vm fpr=0a0b ask=vouch role=editor by=laptop reply=proj%20accept%20pair-1-ab%20[viewer|editor]|proj%20reject%20pair-1-ab%20[--forever]\n",
        );
        assert!(vouched.contains("vouched for by laptop") && vouched.contains("0a0b"));
        assert!(
            vouched.contains("proj accept pair-1-ab [viewer|editor]\n")
                && vouched.contains("proj reject pair-1-ab [--forever]\n"),
            "{vouched}"
        );
        let raised = shown("pending id=pair-2-ab kind=pairing name=vm ask=raise from=viewer\n");
        assert!(raised.contains("approved as viewer"), "{raised}");
        let peer = shown(
            "pending id=peer-3-ab kind=peer name=box fpr=0c0d ask=peer dir=in unverified=true reply=proj%20accept%20peer-3-ab%20[viewer|editor]|proj%20reject%20peer-3-ab\n",
        );
        assert!(
            peer.contains("the other machine opened") && peer.contains("not verified"),
            "{peer}"
        );
        assert!(
            peer.contains("proj accept peer-3-ab [viewer|editor]\n"),
            "{peer}"
        );
        let exec = shown(
            "pending id=exec-4-ab kind=exec caller=laptop argv=make shell=1 pty=1 stdin=1 env=PATH,TOKEN limits=mem=1G truncated=1\n",
        );
        for said in [
            "run through the shell",
            "Terminal",
            "send it input",
            "PATH,TOKEN",
            "mem=1G",
            "cut on its way",
        ] {
            assert!(exec.contains(said), "{said}: {exec}");
        }
    }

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
    fn a_detached_session_shows_its_version_and_log() {
        let o = Out::fixed(80, Depth::True, Tone::Dark, true, Motion::Full);
        let r = "session role=host pid=7 version=1.2.3 detached=true log=/s/host.log project=demo root=/r\n";
        let p = strip_ansi(&status(&o, &[r.to_owned()]));
        assert!(
            p.starts_with("  host  demo  pid 7  proj 1.2.3  detached\n")
                && p.contains("/s/host.log"),
            "{p}"
        );
    }

    #[test]
    fn a_pending_request_is_shown_whole_with_how_to_answer_it() {
        let o = Out::fixed(60, Depth::True, Tone::Dark, true, Motion::Full);
        let long = "a".repeat(200);
        let r = format!(
            "pending id=exec-1-abc kind=exec caller=laptop argv={long} reply=proj%20accept%20exec-1-abc|proj%20reject%20exec-1-abc\n"
        );
        let p = strip_ansi(&pending(&o, &r));
        assert!(p.matches('a').count() >= 200 && !p.contains('…'), "{p}");
        assert!(
            p.contains("exec request from laptop")
                && p.contains("proj accept exec-1-abc")
                && p.contains("proj reject exec-1-abc"),
            "{p}"
        );
        assert!(p.lines().all(|l| str_width(l) <= 60), "{p}");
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
