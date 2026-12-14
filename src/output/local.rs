// output of the commands that work on this machine: config, skills, links, trust, key, update
use super::layout::{Col, INDENT, kv, table};
use super::style::{Line, Seg, seg};
use super::{Mark, Out};
use crate::tui::view::clean;
use ratatui::style::Style;

fn one(out: &Out, m: Mark, body: Vec<Seg>) -> String {
    out.lines(&[out.status_line(m, body)])
}

pub fn config_path(out: &Out, path: &str) -> String {
    if !out.styled() {
        return format!("{path}\n");
    }
    let mut l = kv(
        "config file",
        11,
        vec![seg(path, out.theme.text)],
        &out.theme,
    );
    l.0.insert(0, seg("  ", Style::new()));
    out.lines(&[l])
}

pub fn config_get(out: &Out, key: &str, value: &str) -> String {
    if !out.styled() {
        return format!("{value}\n");
    }
    let t = &out.theme;
    out.lines(&[Line::new()
        .plain("  ")
        .s(key, t.dim)
        .plain("  ")
        .s(clean(value, 300), t.bold)])
}

pub fn config_set(out: &Out, key: &str, value: &str) -> String {
    if !out.styled() {
        return format!("{key} = {value}\n");
    }
    let t = &out.theme;
    one(
        out,
        Mark::Ok,
        vec![
            seg(key, t.bold),
            seg(" = ", t.dim),
            seg(clean(value, 300), t.accent),
        ],
    )
}

pub fn config_unset(out: &Out, key: &str, had: bool) -> String {
    if !out.styled() {
        return if had {
            format!("unset {key}\n")
        } else {
            format!("{key} was not set\n")
        };
    }
    let t = &out.theme;
    if had {
        one(out, Mark::Ok, vec![seg("unset ", t.text), seg(key, t.bold)])
    } else {
        one(
            out,
            Mark::Info,
            vec![seg(key, t.bold), seg(" was not set", t.text)],
        )
    }
}

pub fn config_valid(out: &Out, path: &str) -> String {
    if !out.styled() {
        return format!("{path} is valid\n");
    }
    one(
        out,
        Mark::Ok,
        vec![
            seg(clean(path, 300), out.theme.text),
            seg(" is valid", out.theme.dim),
        ],
    )
}

// rows are (key, value, source); a blank line separates sections such as ui. and cache.
pub fn config_list(out: &Out, rows: &[(String, String, String)]) -> String {
    if !out.styled() {
        let w = rows.iter().map(|r| r.0.len()).max().unwrap_or(0);
        return rows
            .iter()
            .map(|(k, v, s)| format!("{k:<w$}  {v}  ({s})\n"))
            .collect();
    }
    let t = &out.theme;
    let mut cells: Vec<Vec<Seg>> = Vec::with_capacity(rows.len() + 4);
    let mut last: Option<&str> = None;
    for (k, v, s) in rows {
        let section = k.split_once('.').map_or("", |(a, _)| a);
        if last.is_some_and(|l| l != section) {
            cells.push(Vec::new());
        }
        last = Some(section);
        let set = s != "default";
        cells.push(vec![
            seg(k.clone(), t.text),
            seg(clean(v, 200), if set { t.bold } else { t.dim }),
            seg(s.clone(), t.dim),
        ]);
    }
    let cols = [
        Col::new("KEY"),
        Col::new("VALUE").shrink(12),
        Col::new("SOURCE"),
    ];
    out.lines(&table(&cols, &cells, out.width, INDENT, t, &out.glyphs))
}

#[derive(Clone, Debug)]
pub struct SkillRow {
    pub label: String,
    pub path: String,
    pub via: Option<String>,
    pub state: &'static str,
}

pub fn skills_path(out: &Out, rows: &[SkillRow]) -> String {
    if !out.styled() {
        return rows
            .iter()
            .map(|r| {
                let via = r
                    .via
                    .as_ref()
                    .map(|v| format!(" -> {v}"))
                    .unwrap_or_default();
                format!("{}\t{}{via}\t{}\n", r.label, r.path, r.state)
            })
            .collect();
    }
    let t = &out.theme;
    let cells: Vec<Vec<Seg>> = rows
        .iter()
        .map(|r| {
            let state = match r.state {
                "installed" => t.ok,
                "not installed" => t.dim,
                _ => t.warn,
            };
            let path = match &r.via {
                Some(v) => format!("{} {} {v}", r.path, out.glyphs.arrow),
                None => r.path.clone(),
            };
            vec![
                seg(r.label.clone(), t.bold),
                seg(r.state, state),
                seg(path, t.dim),
            ]
        })
        .collect();
    let cols = [
        Col::new("AGENT"),
        Col::new("STATE"),
        Col::new("PATH").shrink(16).mid(),
    ];
    out.lines(&table(&cols, &cells, out.width, INDENT, t, &out.glyphs))
}

pub fn skill_installed(out: &Out, who: &str, at: &str, written: usize, unchanged: usize) -> String {
    if !out.styled() {
        return format!("{who}: {at} ({written} written, {unchanged} unchanged)\n");
    }
    let t = &out.theme;
    one(
        out,
        Mark::Ok,
        vec![
            seg(who, t.bold),
            seg(format!("  {at}"), t.dim),
            seg(
                format!("  ({written} written, {unchanged} unchanged)"),
                t.dim,
            ),
        ],
    )
}

pub fn skill_link_kept(out: &Out, who: &str, link: &str) -> String {
    if !out.styled() {
        return format!("{who}: kept the link {link}\n");
    }
    let t = &out.theme;
    one(
        out,
        Mark::Info,
        vec![
            seg(who, t.bold),
            seg(format!("  kept the link {link}"), t.dim),
        ],
    )
}

pub fn skill_removed(out: &Out, who: &str, at: &str, files: usize) -> String {
    if !out.styled() {
        return format!("{who}: removed {files} file(s) from {at}\n");
    }
    let t = &out.theme;
    one(
        out,
        Mark::Ok,
        vec![
            seg(who, t.bold),
            seg(format!("  removed {files} file(s) from {at}"), t.dim),
        ],
    )
}

pub fn skill_absent(out: &Out, who: &str, at: &str) -> String {
    if !out.styled() {
        return format!("{who}: not installed at {at}\n");
    }
    let t = &out.theme;
    one(
        out,
        Mark::Info,
        vec![
            seg(who, t.bold),
            seg(format!("  not installed at {at}"), t.dim),
        ],
    )
}

pub fn link_made(out: &Out, path: &str, name: &str, id: &str) -> String {
    if !out.styled() {
        return format!("linked {path} to {} ({id})\n", clean(name, 64));
    }
    let t = &out.theme;
    one(
        out,
        Mark::Ok,
        vec![
            seg("linked ", t.text),
            seg(path, t.bold),
            seg(format!(" {} ", out.glyphs.arrow), t.dim),
            seg(clean(name, 64), t.bold),
            seg(format!("  {id}"), t.dim),
        ],
    )
}

pub fn link_removed(out: &Out, path: &str, project: &str) -> String {
    if !out.styled() {
        return format!("unlinked {path} from {}\n", clean(project, 64));
    }
    let t = &out.theme;
    one(
        out,
        Mark::Ok,
        vec![
            seg("unlinked ", t.text),
            seg(path, t.bold),
            seg(" from ", t.text),
            seg(clean(project, 64), t.bold),
        ],
    )
}

#[derive(Clone, Debug)]
pub struct LinkRow {
    pub path: String,
    pub project: String,
    pub project_id: String,
    pub server: String,
    pub exists: bool,
}

pub fn links(out: &Out, rows: &[LinkRow]) -> String {
    if !out.styled() {
        return rows
            .iter()
            .map(|l| {
                let gone = if l.exists {
                    ""
                } else {
                    "  (directory missing)"
                };
                format!(
                    "{}  {} ({}) on {}{gone}\n",
                    l.path,
                    clean(&l.project, 64),
                    l.project_id,
                    l.server
                )
            })
            .collect();
    }
    let t = &out.theme;
    let cells: Vec<Vec<Seg>> = rows
        .iter()
        .map(|l| {
            vec![
                seg(l.path.clone(), if l.exists { t.text } else { t.dim }),
                seg(clean(&l.project, 64), t.bold),
                seg(l.project_id.clone(), t.dim),
                seg(l.server.clone(), t.dim),
                if l.exists {
                    seg("", Style::new())
                } else {
                    seg(format!("{} missing", out.glyphs.warn), t.warn)
                },
            ]
        })
        .collect();
    let cols = [
        Col::new("PATH").shrink(16).mid(),
        Col::new("PROJECT").shrink(10),
        Col::new("ID").optional(2),
        Col::new("SERVER").optional(1),
        Col::new(""),
    ];
    out.lines(&table(&cols, &cells, out.width, INDENT, t, &out.glyphs))
}

// rows are (role, fingerprint, name)
pub fn trust_list(out: &Out, rows: &[(String, String, String)]) -> String {
    if !out.styled() {
        return rows
            .iter()
            .map(|(r, f, n)| format!("{r:<5}  {f}  {n}\n"))
            .collect();
    }
    let t = &out.theme;
    let cells: Vec<Vec<Seg>> = rows
        .iter()
        .map(|(r, f, n)| {
            vec![
                seg(r.clone(), if r == "host" { t.accent } else { t.info }),
                seg(f.clone(), t.dim),
                seg(n.clone(), t.bold),
            ]
        })
        .collect();
    let cols = [
        Col::new("ROLE"),
        Col::new("FINGERPRINT"),
        Col::new("NAME").shrink(10),
    ];
    out.lines(&table(&cols, &cells, out.width, INDENT, t, &out.glyphs))
}

// relay approvals and denies: state is the ceiling or "denied", via how the key was approved
pub fn relay_list(out: &Out, rows: &[(String, String, String, String)]) -> String {
    if !out.styled() {
        return rows
            .iter()
            .map(|(st, f, n, v)| format!("{st:<6}  {f}  {n}  {v}\n"))
            .collect();
    }
    let t = &out.theme;
    let cells: Vec<Vec<Seg>> = rows
        .iter()
        .map(|(st, f, n, v)| {
            vec![
                seg(st.clone(), if st == "denied" { t.warn } else { t.info }),
                seg(f.clone(), t.dim),
                seg(n.clone(), t.bold),
                seg(v.clone(), t.dim),
            ]
        })
        .collect();
    let cols = [
        Col::new("RELAY"),
        Col::new("FINGERPRINT"),
        Col::new("NAME").shrink(10),
        Col::new("VIA"),
    ];
    out.lines(&table(&cols, &cells, out.width, INDENT, t, &out.glyphs))
}

pub fn trusted(out: &Out, verb: &str, role: &str, name: &str, fpr: &str) -> String {
    if !out.styled() {
        return format!("{verb} {role} {name} {fpr}\n");
    }
    let t = &out.theme;
    one(
        out,
        Mark::Ok,
        vec![
            seg(format!("{verb} {role} "), t.text),
            seg(name, t.bold),
            seg(format!("  {fpr}"), t.dim),
        ],
    )
}

pub fn forgot_live(out: &Out, n: usize) -> String {
    if !out.styled() {
        return format!("forgot {n} peer(s) in running sessions\n");
    }
    one(
        out,
        Mark::Ok,
        vec![seg(
            format!("forgot {n} peer(s) in running sessions"),
            out.theme.text,
        )],
    )
}

pub fn pin_reset(out: &Out, shown: &str) -> String {
    if !out.styled() {
        return format!(
            "forgot the pinned host key of {shown}; the next connect pins the key the server reports\n"
        );
    }
    let t = &out.theme;
    let l = out.status_line(
        Mark::Ok,
        vec![
            seg("forgot the pinned host key of ", t.text),
            seg(shown, t.bold),
        ],
    );
    out.lines(&[
        l,
        out.hint_line("the next connect pins the key the server reports"),
    ])
}

pub fn key_show(out: &Out, value: &str, fingerprint: bool) -> String {
    if !out.styled() {
        return format!("{value}\n");
    }
    let t = &out.theme;
    let label = if fingerprint {
        "fingerprint"
    } else {
        "public key"
    };
    let mut lines = vec![
        Line::new()
            .plain("  ")
            .s(format!("{label:<13}"), t.dim)
            .keep(value, t.key),
    ];
    if !fingerprint {
        lines.push(out.hint_line(
            "run `proj trust add KEY --role host` or `--role guest` on the other machine",
        ));
    }
    out.lines(&lines)
}

pub fn update_check(out: &Out, current: &str, latest: &str, newer: bool) -> String {
    if !out.styled() {
        let tail = if newer {
            "update available; run `proj update`".to_owned()
        } else {
            format!("proj {current} is up to date")
        };
        return format!("current: {current}\nlatest: {latest}\n{tail}\n");
    }
    let t = &out.theme;
    let mut lines = vec![
        kv("current", 8, vec![seg(current, t.text)], t),
        kv(
            "latest",
            8,
            vec![seg(latest, if newer { t.warn } else { t.ok })],
            t,
        ),
    ];
    for l in &mut lines {
        l.0.insert(0, seg("  ", Style::new()));
    }
    lines.push(Line::new());
    if newer {
        lines.push(out.status_line(Mark::Warn, vec![seg("an update is available", t.bold)]));
        lines.push(out.hint_line("run `proj update`"));
    } else {
        lines.push(out.status_line(
            Mark::Ok,
            vec![seg(format!("proj {current} is up to date"), t.text)],
        ));
    }
    out.lines(&lines)
}

pub fn up_to_date(out: &Out, current: &str) -> String {
    if !out.styled() {
        return format!("proj {current} is up to date\n");
    }
    one(
        out,
        Mark::Ok,
        vec![seg(format!("proj {current} is up to date"), out.theme.text)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::style::strip_ansi;
    use crate::settings::Motion;
    use crate::tui::theme::{Depth, Tone};

    fn styled(width: usize) -> Out {
        Out::fixed(width, Depth::True, Tone::Dark, true, Motion::Full)
    }

    fn rows() -> Vec<(String, String, String)> {
        [
            ("server", "https://proj.sh", "default"),
            ("cache.ram", "true", "config"),
            ("cache.ram_max", "4G", "config"),
            ("ui.motion", "full", "default"),
        ]
        .iter()
        .map(|(a, b, c)| ((*a).to_owned(), (*b).to_owned(), (*c).to_owned()))
        .collect()
    }

    #[test]
    fn plain_config_lines_are_unchanged() {
        let o = Out::plain(false);
        assert_eq!(config_path(&o, "/h/c.toml"), "/h/c.toml\n");
        assert_eq!(config_get(&o, "ui.motion", "full"), "full\n");
        assert_eq!(config_set(&o, "ui.motion", "off"), "ui.motion = off\n");
        assert_eq!(config_unset(&o, "ui.motion", true), "unset ui.motion\n");
        assert_eq!(
            config_unset(&o, "ui.motion", false),
            "ui.motion was not set\n"
        );
        assert_eq!(config_valid(&o, "/h/c.toml"), "/h/c.toml is valid\n");
        assert_eq!(
            config_list(&o, &rows()),
            "server         https://proj.sh  (default)\ncache.ram      true  (config)\ncache.ram_max  4G  (config)\nui.motion      full  (default)\n"
        );
    }

    #[test]
    fn styled_config_list_aligns_columns_and_groups_sections() {
        let s = config_list(&styled(80), &rows());
        let p = strip_ansi(&s);
        let lines: Vec<&str> = p.lines().collect();
        assert!(
            lines[0].starts_with("  KEY")
                && lines[0].contains("VALUE")
                && lines[0].ends_with("SOURCE"),
            "{p}"
        );
        let col = lines[1].find("https").unwrap();
        assert_eq!(lines[2], "", "a blank line before the cache section: {p}");
        assert_eq!(lines[3].find("true"), Some(col));
        assert_eq!(lines[4].find("4G"), Some(col));
        assert_eq!(lines[5], "", "{p}");
        assert!(s.contains("\x1b["));
    }

    #[test]
    fn styled_config_one_liners() {
        let o = styled(80);
        let p = |s: String| strip_ansi(&s);
        assert_eq!(
            p(config_set(&o, "ui.motion", "off")),
            "  ✓ ui.motion = off\n"
        );
        assert_eq!(
            p(config_unset(&o, "ui.motion", true)),
            "  ✓ unset ui.motion\n"
        );
        assert_eq!(
            p(config_unset(&o, "ui.motion", false)),
            "  ● ui.motion was not set\n"
        );
        assert_eq!(
            p(config_get(&o, "ui.motion", "full")),
            "  ui.motion  full\n"
        );
        assert_eq!(p(config_valid(&o, "/h/c.toml")), "  ✓ /h/c.toml is valid\n");
        assert!(p(config_path(&o, "/h/c.toml")).contains("config file  /h/c.toml"));
    }

    #[test]
    fn skills_lines_plain_and_styled() {
        let o = Out::plain(false);
        let r = [
            SkillRow {
                label: "claude".into(),
                path: "/h/.claude/skills/proj".into(),
                via: None,
                state: "installed",
            },
            SkillRow {
                label: "codex".into(),
                path: "/h/.codex/skills/proj".into(),
                via: Some("/h/.agents/skills/proj".into()),
                state: "not installed",
            },
        ];
        assert_eq!(
            skills_path(&o, &r),
            "claude\t/h/.claude/skills/proj\tinstalled\ncodex\t/h/.codex/skills/proj -> /h/.agents/skills/proj\tnot installed\n"
        );
        assert_eq!(
            skill_installed(&o, "claude", "/a", 2, 3),
            "claude: /a (2 written, 3 unchanged)\n"
        );
        assert_eq!(
            skill_link_kept(&o, "claude", "/l"),
            "claude: kept the link /l\n"
        );
        assert_eq!(
            skill_removed(&o, "claude", "/a", 2),
            "claude: removed 2 file(s) from /a\n"
        );
        assert_eq!(
            skill_absent(&o, "claude", "/a"),
            "claude: not installed at /a\n"
        );
        let s = styled(100);
        let t = strip_ansi(&skills_path(&s, &r));
        assert!(
            t.contains("AGENT") && t.contains("installed") && t.contains("→"),
            "{t}"
        );
        assert_eq!(
            strip_ansi(&skill_installed(&s, "claude", "/a", 2, 3)),
            "  ✓ claude  /a  (2 written, 3 unchanged)\n"
        );
        assert_eq!(
            strip_ansi(&skill_absent(&s, "codex", "/a")),
            "  ● codex  not installed at /a\n"
        );
    }

    #[test]
    fn link_lines_plain_and_styled() {
        let o = Out::plain(false);
        assert_eq!(
            link_made(&o, "/p", "web", "p_1"),
            "linked /p to web (p_1)\n"
        );
        assert_eq!(link_removed(&o, "/p", "web"), "unlinked /p from web\n");
        let r = [
            LinkRow {
                path: "/p/a".into(),
                project: "web".into(),
                project_id: "p_1".into(),
                server: "proj.sh".into(),
                exists: true,
            },
            LinkRow {
                path: "/p/b".into(),
                project: "api".into(),
                project_id: "p_2".into(),
                server: "proj.sh".into(),
                exists: false,
            },
        ];
        assert_eq!(
            links(&o, &r),
            "/p/a  web (p_1) on proj.sh\n/p/b  api (p_2) on proj.sh  (directory missing)\n"
        );
        let s = styled(80);
        let t = strip_ansi(&links(&s, &r));
        assert!(
            t.contains("PATH") && t.contains("PROJECT") && t.contains("▲ missing"),
            "{t}"
        );
        assert_eq!(
            strip_ansi(&link_made(&s, "/p", "web", "p_1")),
            "  ✓ linked /p → web  p_1\n"
        );
        assert_eq!(
            strip_ansi(&link_removed(&s, "/p", "web")),
            "  ✓ unlinked /p from web\n"
        );
    }

    #[test]
    fn trust_and_key_lines() {
        let o = Out::plain(false);
        let r = vec![
            ("host".to_owned(), "ab12".to_owned(), "mac".to_owned()),
            ("guest".to_owned(), "cd34".to_owned(), "vm".to_owned()),
        ];
        assert_eq!(trust_list(&o, &r), "host   ab12  mac\nguest  cd34  vm\n");
        assert_eq!(
            trusted(&o, "trusted", "host", "mac", "ab12"),
            "trusted host mac ab12\n"
        );
        assert_eq!(
            trusted(&o, "forgot", "guest", "vm", "cd34"),
            "forgot guest vm cd34\n"
        );
        assert_eq!(forgot_live(&o, 2), "forgot 2 peer(s) in running sessions\n");
        assert_eq!(
            pin_reset(&o, "o/web"),
            "forgot the pinned host key of o/web; the next connect pins the key the server reports\n"
        );
        assert_eq!(key_show(&o, "KEYDATA", false), "KEYDATA\n");
        let s = styled(80);
        let t = strip_ansi(&trust_list(&s, &r));
        assert!(
            t.contains("ROLE") && t.contains("FINGERPRINT") && t.contains("guest"),
            "{t}"
        );
        assert_eq!(
            strip_ansi(&trusted(&s, "trusted", "host", "mac", "ab12")),
            "  ✓ trusted host mac  ab12\n"
        );
        let k = strip_ansi(&key_show(&s, "KEYDATA", false));
        assert!(
            k.contains("public key   KEYDATA") && k.contains("› run proj trust add KEY"),
            "{k}"
        );
        assert_eq!(
            strip_ansi(&key_show(&s, "ab12", true)),
            "  fingerprint  ab12\n"
        );
        assert!(strip_ansi(&pin_reset(&s, "o/web")).contains("› the next connect pins"));
    }

    #[test]
    fn update_lines_plain_and_styled() {
        let o = Out::plain(false);
        assert_eq!(
            update_check(&o, "0.4.2", "0.5.0", true),
            "current: 0.4.2\nlatest: 0.5.0\nupdate available; run `proj update`\n"
        );
        assert_eq!(
            update_check(&o, "0.4.2", "0.4.2", false),
            "current: 0.4.2\nlatest: 0.4.2\nproj 0.4.2 is up to date\n"
        );
        assert_eq!(up_to_date(&o, "0.4.2"), "proj 0.4.2 is up to date\n");
        let s = styled(80);
        let t = strip_ansi(&update_check(&s, "0.4.2", "0.5.0", true));
        assert_eq!(
            t,
            "  current   0.4.2\n  latest    0.5.0\n\n  ▲ an update is available\n  › run proj update\n"
        );
        assert!(
            strip_ansi(&update_check(&s, "0.4.2", "0.4.2", false))
                .ends_with("  ✓ proj 0.4.2 is up to date\n")
        );
        assert_eq!(
            strip_ansi(&up_to_date(&s, "0.4.2")),
            "  ✓ proj 0.4.2 is up to date\n"
        );
    }

    #[test]
    fn external_strings_in_local_output_carry_no_escapes() {
        let o = styled(100);
        let evil = "x\x1b[2J\u{202e}\x07y";
        let rows = [LinkRow {
            path: evil.into(),
            project: evil.into(),
            project_id: evil.into(),
            server: evil.into(),
            exists: true,
        }];
        let all = [
            config_get(&o, evil, evil),
            config_set(&o, evil, evil),
            config_path(&o, evil),
            config_valid(&o, evil),
            link_made(&o, evil, evil, evil),
            link_removed(&o, evil, evil),
            links(&o, &rows),
            trusted(&o, evil, evil, evil, evil),
            key_show(&o, evil, false),
        ];
        for s in all {
            let p = strip_ansi(&s);
            assert!(
                !p.chars()
                    .any(|c| c != '\n' && crate::tui::view::is_hidden_char(c)),
                "{p:?}"
            );
        }
    }
}
