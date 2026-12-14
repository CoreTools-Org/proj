// output of the sandbox commands: plain lines, styled lines and tables, JSON
use super::layout::{Col, INDENT, card, kv, spaces, table};
use super::style::{Line, seg};
use super::{Mark, Out, pretty};
use crate::tui::view::clean;
use serde_json::json;

pub fn line(out: &Out, m: Mark, text: &str) -> String {
    if !out.styled() {
        return format!("{text}\n");
    }
    out.lines(&[out.status_line(m, vec![seg(clean(text, 200), out.theme.text)])])
}

pub fn line_with_hint(out: &Out, m: Mark, text: &str, hint: &str) -> String {
    if !out.styled() {
        return format!("{text}\n{hint}\n");
    }
    out.lines(&[
        out.status_line(m, vec![seg(clean(text, 200), out.theme.text)]),
        out.hint_line(hint),
    ])
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyStatus {
    // where the key came from: the file path or the environment variable
    pub source: String,
    pub login: String,
    pub email: String,
    pub sizes: Vec<String>,
}

pub fn key_status(out: &Out, s: &KeyStatus) -> String {
    let sizes = if s.sizes.is_empty() {
        "none listed".to_owned()
    } else {
        s.sizes.join("; ")
    };
    if !out.styled() {
        return format!(
            "key: valid, from {}\naccount: {} ({})\nallowed sizes: {}\n",
            s.source, s.login, s.email, sizes
        );
    }
    let t = &out.theme;
    let who = if s.email.is_empty() {
        clean(&s.login, 64)
    } else {
        format!("{} ({})", clean(&s.login, 64), clean(&s.email, 64))
    };
    let body = [
        Line::new()
            .segs([out.mark(Mark::Ok)])
            .plain(" ")
            .s("key is valid", t.bold),
        kv("Account", 7, vec![seg(who, t.text)], t),
        kv("Sizes", 7, vec![seg(clean(&sizes, 160), t.text)], t),
        kv("Source", 7, vec![seg(clean(&s.source, 160), t.dim)], t),
    ];
    out.lines(&card("instabox", t.bold, &body, out.width, t, &out.glyphs))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoxRow {
    pub name: String,
    pub id: String,
    pub state: String,
    pub project_id: String,
    // empty when the project is not known to this account
    pub project: String,
    pub server: String,
}

impl BoxRow {
    fn project_text(&self) -> &str {
        if self.project.is_empty() {
            &self.project_id
        } else {
            &self.project
        }
    }
}

pub fn boxes(out: &Out, rows: &[BoxRow]) -> String {
    if out.json() {
        let v: Vec<serde_json::Value> = rows
            .iter()
            .map(|r| {
                json!({
                    "name": r.name,
                    "id": r.id,
                    "state": r.state,
                    "project_id": r.project_id,
                    "project": r.project,
                    "server": r.server,
                })
            })
            .collect();
        return format!("{}\n", pretty(&serde_json::Value::Array(v)));
    }
    if rows.is_empty() {
        return line_with_hint(
            out,
            Mark::Info,
            "no sandbox boxes",
            "create one with `proj sandbox up`",
        );
    }
    if !out.styled() {
        return rows
            .iter()
            .map(|r| {
                format!(
                    "{:<28} {:<10} {}\n",
                    clean(&r.name, 28),
                    clean(&r.state, 10),
                    clean(r.project_text(), 64)
                )
            })
            .collect();
    }
    let t = &out.theme;
    let cells: Vec<Vec<_>> = rows
        .iter()
        .map(|r| {
            let state = match r.state.as_str() {
                "running" | "ready" | "started" => seg(clean(&r.state, 16), t.ok),
                _ => seg(clean(&r.state, 16), t.dim),
            };
            vec![
                seg(clean(&r.name, 48), t.bold),
                state,
                seg(clean(r.project_text(), 48), t.text),
                seg(clean(&r.server, 48), t.dim),
            ]
        })
        .collect();
    let cols = [
        Col::new("NAME").shrink(12),
        Col::new("STATE"),
        Col::new("PROJECT").shrink(10),
        Col::new("SERVER").optional(1),
    ];
    out.lines(&table(&cols, &cells, out.width, INDENT, t, &out.glyphs))
}

pub fn choice_prompt(out: &Out, name: &str) -> String {
    if !out.styled() {
        return format!(
            "Box '{name}' is no longer needed. [d]elete, [p]ause or [k]eep running? [k] "
        );
    }
    let t = &out.theme;
    let l = out.status_line(
        Mark::Info,
        vec![
            seg("box ", t.text),
            seg(clean(name, 64), t.bold),
            seg(" is no longer needed", t.text),
        ],
    );
    format!(
        "{}{}[d]elete, [p]ause or [k]eep running? {} ",
        out.lines(&[l]),
        spaces(INDENT + 2),
        out.glyphs.pointer
    )
}

// asked when a box is wanted for a host that serves the lan only
pub fn upgrade_prompt(out: &Out, name: &str) -> String {
    if !out.styled() {
        return format!(
            "'{name}' is hosted over the lan only and a box joins through the cloud. Take it online too (its lan guests stay connected)? [y/N] "
        );
    }
    let t = &out.theme;
    let l = out.status_line(
        Mark::Info,
        vec![
            seg(clean(name, 64), t.bold),
            seg(
                " is hosted over the lan only; a box joins through the cloud",
                t.text,
            ),
        ],
    );
    format!(
        "{}{}Take it online too? Its lan guests stay connected. [y/N] {} ",
        out.lines(&[l]),
        spaces(INDENT + 2),
        out.glyphs.pointer
    )
}

pub fn confirm_prompt(out: &Out, name: &str) -> String {
    if !out.styled() {
        return format!(
            "This deletes the box '{name}' and everything on it. Type its name to confirm: "
        );
    }
    let t = &out.theme;
    let l = out.status_line(
        Mark::Warn,
        vec![
            seg("This deletes box ", t.text),
            seg(clean(name, 64), t.bold),
            seg(" and everything on it.", t.text),
        ],
    );
    format!(
        "{}{}Type its name to confirm {} ",
        out.lines(&[l]),
        spaces(INDENT + 2),
        out.glyphs.pointer
    )
}

pub fn ready(out: &Out, name: &str, project: &str, mount: &str, cd: bool) -> String {
    let tail = if cd { "; new shells start there" } else { "" };
    let text = format!("box {name} serves {project} at {mount}{tail}");
    line_with_hint(
        out,
        Mark::Ok,
        &text,
        &format!("end it with `proj sandbox down {name}`"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::style::strip_ansi;
    use crate::settings::Motion;
    use crate::tui::theme::{Depth, Tone};

    fn row(name: &str, state: &str, project: &str) -> BoxRow {
        BoxRow {
            name: name.into(),
            id: format!("id-{name}"),
            state: state.into(),
            project_id: "p1".into(),
            project: project.into(),
            server: "proj.sh".into(),
        }
    }

    #[test]
    fn the_plain_list_has_one_line_per_box_and_falls_back_to_the_project_id() {
        let o = Out::plain(false);
        let s = boxes(
            &o,
            &[
                row("proj-web", "running", "web"),
                row("proj-x", "suspended", ""),
            ],
        );
        let lines: Vec<&str> = s.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0].starts_with("proj-web") && lines[0].ends_with("web"),
            "{s}"
        );
        assert!(
            lines[1].contains("suspended") && lines[1].ends_with("p1"),
            "{s}"
        );
    }

    #[test]
    fn the_json_list_carries_every_field() {
        let o = Out::plain(true);
        let v: serde_json::Value =
            serde_json::from_str(&boxes(&o, &[row("proj-web", "running", "web")])).unwrap();
        assert_eq!(v[0]["name"], "proj-web");
        assert_eq!(v[0]["id"], "id-proj-web");
        assert_eq!(v[0]["project"], "web");
        assert_eq!(v[0]["project_id"], "p1");
        assert_eq!(v[0]["state"], "running");
        assert_eq!(boxes(&o, &[]).trim(), "[]");
    }

    #[test]
    fn an_empty_list_points_at_up() {
        let s = boxes(&Out::plain(false), &[]);
        assert!(
            s.contains("no sandbox boxes") && s.contains("proj sandbox up"),
            "{s}"
        );
    }

    #[test]
    fn the_styled_list_is_a_table_with_a_header() {
        let o = Out::fixed(100, Depth::True, Tone::Dark, true, Motion::Off);
        let s = strip_ansi(&boxes(&o, &[row("proj-web", "running", "web")]));
        assert!(
            s.contains("NAME") && s.contains("STATE") && s.contains("proj-web"),
            "{s}"
        );
    }

    #[test]
    fn key_status_never_needs_the_key_and_lists_sizes() {
        let st = KeyStatus {
            source: "INSTABOX_API_KEY".into(),
            login: "zed".into(),
            email: "z@z.z".into(),
            sizes: vec!["1 vcpu, 1024 MiB".into(), "2 vcpu, 2048 MiB".into()],
        };
        let s = key_status(&Out::plain(false), &st);
        assert!(
            s.contains("zed") && s.contains("z@z.z") && s.contains("1 vcpu, 1024 MiB; 2 vcpu"),
            "{s}"
        );
        assert!(!s.contains("ibk_"));
        let o = Out::fixed(100, Depth::True, Tone::Dark, true, Motion::Off);
        let styled = strip_ansi(&key_status(&o, &st));
        assert!(
            styled.contains("key is valid") && styled.contains("zed"),
            "{styled}"
        );
    }

    #[test]
    fn prompts_name_the_choices_and_the_box() {
        let p = choice_prompt(&Out::plain(false), "proj-web");
        assert!(
            p.contains("proj-web")
                && p.contains("[d]elete")
                && p.contains("[p]ause")
                && p.contains("[k]eep")
        );
        let c = confirm_prompt(&Out::plain(false), "proj-web");
        assert!(c.contains("proj-web") && c.contains("Type its name"));
    }

    #[test]
    fn the_ready_line_says_where_the_project_is_mounted() {
        let s = ready(
            &Out::plain(false),
            "proj-web",
            "web",
            "/data/home/web",
            true,
        );
        assert!(
            s.contains("/data/home/web") && s.contains("new shells start there"),
            "{s}"
        );
        assert!(s.contains("proj sandbox down proj-web"));
    }
}
