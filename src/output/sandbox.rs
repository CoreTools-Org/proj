// output of the sandbox commands: plain lines, styled lines and tables, JSON
use super::layout::{Col, INDENT, card, kv, spaces, table};
use super::style::{Line, seg};
use super::{Mark, Out, pretty};
use crate::cloud::instabox::{Options, Size};
use crate::tui::view::clean;
use serde_json::json;

pub fn line(out: &Out, m: Mark, text: &str) -> String {
    // the command prints one object of its own instead
    if out.json() {
        return String::new();
    }
    if !out.styled() {
        return format!("{text}\n");
    }
    out.lines(&[out.status_line(m, vec![seg(clean(text, 200), out.theme.text)])])
}

pub fn line_with_hint(out: &Out, m: Mark, text: &str, hint: &str) -> String {
    if out.json() {
        return String::new();
    }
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

struct Section {
    title: &'static str,
    cols: &'static [&'static str],
    rows: Vec<Vec<String>>,
}

fn options_sections(o: &Options) -> Vec<Section> {
    let size = |vcpus, mem_mib| {
        Size {
            vcpus,
            mem_mib,
            disk_gib: 0,
        }
        .describe()
    };
    let note = |parts: &[(bool, &str)]| {
        parts
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, text)| *text)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let sizes = o
        .sizes
        .iter()
        .enumerate()
        .map(|(n, s)| {
            vec![
                s.vcpus.to_string(),
                format!("{} MiB", s.mem_mib),
                if s.disk_gib > 0 {
                    format!("{} GiB", s.disk_gib)
                } else {
                    "-".to_owned()
                },
                note(&[(n == 0, "default")]),
            ]
        })
        .collect();
    let templates = o
        .templates
        .iter()
        .map(|t| {
            vec![
                clean(&t.id, 48),
                clean(&t.version, 32),
                size(t.vcpus, t.mem_mib),
                note(&[(t.is_default, "default"), (t.fixed_size, "fixed size")]),
                clean(&t.description, 120),
            ]
        })
        .collect();
    let snapshots = o
        .snapshots
        .iter()
        .map(|s| {
            vec![
                clean(if s.name.is_empty() { &s.id } else { &s.name }, 48),
                clean(&s.id, 48),
                clean(&s.template, 48),
                size(s.vcpus, s.mem_mib),
                note(&[(s.fixed_size, "fixed size")]),
            ]
        })
        .collect();
    vec![
        Section {
            title: "Sizes",
            cols: &["VCPUS", "MEMORY", "DISK", "NOTE"],
            rows: sizes,
        },
        Section {
            title: "Templates",
            cols: &["TEMPLATE", "VERSION", "SIZE", "NOTE", "DESCRIPTION"],
            rows: templates,
        },
        Section {
            title: "Snapshots",
            cols: &["SNAPSHOT", "ID", "TEMPLATE", "SIZE", "NOTE"],
            rows: snapshots,
        },
    ]
}

fn plain_table(cols: &[&str], rows: &[Vec<String>]) -> String {
    let head: Vec<String> = cols.iter().map(|c| (*c).to_owned()).collect();
    let widths: Vec<usize> = (0..cols.len())
        .map(|i| {
            std::iter::once(&head)
                .chain(rows)
                .map(|r| r[i].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut s = String::new();
    for row in std::iter::once(&head).chain(rows) {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(c, &w)| format!("{c:<w$}"))
            .collect();
        s.push_str("  ");
        s.push_str(cells.join("  ").trim_end());
        s.push('\n');
    }
    s
}

// what a new box may start from: the sizes of the plan, the templates and the ready snapshots
pub fn options(out: &Out, o: &Options) -> String {
    if out.json() {
        let v = serde_json::to_value(o).unwrap_or(serde_json::Value::Null);
        return format!("{}\n", pretty(&v));
    }
    let plan = if o.plan.is_empty() {
        "unknown".to_owned()
    } else {
        clean(&o.plan, 32)
    };
    let sections = options_sections(o);
    if !out.styled() {
        let mut s = format!("plan: {plan}\n");
        for sec in &sections {
            s.push_str(&format!("\n{}:\n", sec.title.to_lowercase()));
            if sec.rows.is_empty() {
                s.push_str("  none\n");
            } else {
                s.push_str(&plain_table(sec.cols, &sec.rows));
            }
        }
        return s;
    }
    let t = &out.theme;
    let mut lines = vec![
        Line::new()
            .plain(spaces(INDENT))
            .s("Plan", t.dim)
            .plain("  ")
            .s(plan, t.bold),
    ];
    for sec in &sections {
        lines.push(Line::new());
        lines.push(Line::new().plain(spaces(INDENT)).s(sec.title, t.bold));
        if sec.rows.is_empty() {
            lines.push(Line::new().plain(spaces(INDENT * 2)).s("none", t.dim));
            continue;
        }
        let last = sec.cols.len() - 1;
        let cols: Vec<Col> = sec
            .cols
            .iter()
            .enumerate()
            .map(|(i, &c)| {
                if i == last {
                    Col::new(c).shrink(8)
                } else {
                    Col::new(c)
                }
            })
            .collect();
        let cells: Vec<Vec<_>> = sec
            .rows
            .iter()
            .map(|r| {
                r.iter()
                    .enumerate()
                    .map(|(i, c)| seg(c.clone(), if i == 0 { t.bold } else { t.text }))
                    .collect()
            })
            .collect();
        lines.extend(table(&cols, &cells, out.width, INDENT * 2, t, &out.glyphs));
    }
    out.lines(&lines)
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
    // the proj the box was set up with, empty for a box that did not record it
    pub version: String,
    // set up with a proj older than this one
    pub outdated: bool,
}

impl BoxRow {
    fn version_text(&self) -> &str {
        if self.version.is_empty() {
            "unknown"
        } else {
            &self.version
        }
    }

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
                    "proj_version": (!r.version.is_empty()).then_some(&r.version),
                    "outdated": r.outdated,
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
        let table: String = rows
            .iter()
            .map(|r| {
                format!(
                    "{:<28} {:<10} {}  proj {}\n",
                    clean(&r.name, 28),
                    clean(&r.state, 10),
                    clean(r.project_text(), 64),
                    clean(r.version_text(), 16)
                )
            })
            .collect();
        let updates: String = rows
            .iter()
            .filter(|r| r.outdated)
            .map(|r| format!("{}\n", update_hint(r)))
            .collect();
        return table + &updates;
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
                seg(
                    clean(r.version_text(), 16),
                    if r.outdated { t.text } else { t.dim },
                ),
            ]
        })
        .collect();
    let cols = [
        Col::new("NAME").shrink(12),
        Col::new("STATE"),
        Col::new("PROJECT").shrink(10),
        Col::new("SERVER").optional(1),
        Col::new("PROJ"),
    ];
    let mut text = out.lines(&table(&cols, &cells, out.width, INDENT, t, &out.glyphs));
    for r in rows.iter().filter(|r| r.outdated) {
        text.push_str(&line(out, Mark::Info, &update_hint(r)));
    }
    text
}

fn update_hint(r: &BoxRow) -> String {
    format!(
        "{} has proj {}; update it with `proj sandbox up --name {}`",
        clean(&r.name, 48),
        clean(&r.version, 16),
        clean(&r.name, 48)
    )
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
            version: env!("CARGO_PKG_VERSION").into(),
            outdated: false,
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
            lines[0].starts_with("proj-web") && lines[0].contains(" web  proj "),
            "{s}"
        );
        assert!(
            lines[1].contains("suspended") && lines[1].contains(" p1  proj "),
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
    fn an_older_box_is_marked_with_its_update_command_and_an_unrecorded_one_is_unknown() {
        let old = BoxRow {
            version: "0.1.0".into(),
            outdated: true,
            ..row("proj-old", "running", "web")
        };
        let none = BoxRow {
            version: String::new(),
            ..row("proj-new", "running", "web")
        };
        let rows = [old, none];
        for o in [
            Out::plain(false),
            Out::fixed(100, Depth::True, Tone::Dark, true, Motion::Off),
        ] {
            let s = strip_ansi(&boxes(&o, &rows));
            assert!(s.contains("proj sandbox up --name proj-old"), "{s}");
            assert!(!s.contains("up --name proj-new"), "{s}");
            assert!(s.contains("unknown"), "{s}");
        }
        let v: serde_json::Value = serde_json::from_str(&boxes(&Out::plain(true), &rows)).unwrap();
        assert_eq!(v[0]["proj_version"], "0.1.0");
        assert_eq!(v[0]["outdated"], true);
        assert!(v[1]["proj_version"].is_null());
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

    fn sample_options() -> Options {
        use crate::cloud::instabox::{SnapshotOption, TemplateOption};
        Options {
            plan: "builder".into(),
            sizes: vec![
                Size {
                    vcpus: 4,
                    mem_mib: 8192,
                    disk_gib: 20,
                },
                Size {
                    vcpus: 8,
                    mem_mib: 16384,
                    disk_gib: 0,
                },
            ],
            templates: vec![
                TemplateOption {
                    id: "agent-browser".into(),
                    version: "2026-03-01".into(),
                    description: "a browser box".into(),
                    is_default: true,
                    vcpus: 4,
                    mem_mib: 8192,
                    fixed_size: false,
                },
                TemplateOption {
                    id: "android".into(),
                    version: "v2".into(),
                    description: String::new(),
                    is_default: false,
                    vcpus: 8,
                    mem_mib: 16384,
                    fixed_size: true,
                },
            ],
            snapshots: vec![SnapshotOption {
                id: "sn_1".into(),
                name: "my-snap".into(),
                template: "agent-browser".into(),
                vcpus: 4,
                mem_mib: 8192,
                fixed_size: true,
                created_at: "2026-03-02T00:00:00Z".into(),
            }],
        }
    }

    #[test]
    fn the_json_options_are_exactly_the_contract_and_nothing_else() {
        let s = options(&Out::plain(true), &sample_options());
        assert!(s.ends_with("}\n"), "{s}");
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(
            v,
            json!({
                "plan": "builder",
                "sizes": [
                    {"vcpus": 4, "mem_mib": 8192, "disk_gib": 20},
                    {"vcpus": 8, "mem_mib": 16384, "disk_gib": 0}
                ],
                "templates": [
                    {"id": "agent-browser", "version": "2026-03-01", "description": "a browser box",
                     "default": true, "vcpus": 4, "mem_mib": 8192, "fixed_size": false},
                    {"id": "android", "version": "v2", "description": "",
                     "default": false, "vcpus": 8, "mem_mib": 16384, "fixed_size": true}
                ],
                "snapshots": [
                    {"id": "sn_1", "name": "my-snap", "template": "agent-browser", "vcpus": 4,
                     "mem_mib": 8192, "fixed_size": true, "created_at": "2026-03-02T00:00:00Z"}
                ]
            })
        );
    }

    #[test]
    fn the_text_options_mark_the_default_size_and_the_fixed_sizes() {
        let s = options(&Out::plain(false), &sample_options());
        assert!(s.starts_with("plan: builder\n"), "{s}");
        for want in ["sizes:", "templates:", "snapshots:"] {
            assert!(s.contains(want), "{s}");
        }
        let line = |needle: &str| s.lines().find(|l| l.contains(needle)).unwrap_or_default();
        assert!(line("8192 MiB").contains("20 GiB") && line("8192 MiB").contains("default"));
        assert!(line("16384 MiB").contains('-') && !line("16384 MiB").contains("20 GiB"));
        assert!(line("agent-browser  2026").contains("default"), "{s}");
        assert!(line("android").contains("fixed size"), "{s}");
        assert!(line("my-snap").contains("sn_1") && line("my-snap").contains("fixed size"));
        assert!(s.lines().all(|l| l == l.trim_end()));

        let empty = Options {
            plan: String::new(),
            sizes: Vec::new(),
            templates: Vec::new(),
            snapshots: Vec::new(),
        };
        let none = options(&Out::plain(false), &empty);
        assert!(none.starts_with("plan: unknown\n"), "{none}");
        assert_eq!(none.matches("  none\n").count(), 3, "{none}");
    }

    #[test]
    fn the_styled_options_show_each_section() {
        let o = Out::fixed(100, Depth::True, Tone::Dark, true, Motion::Off);
        let s = strip_ansi(&options(&o, &sample_options()));
        for want in [
            "Plan",
            "builder",
            "Sizes",
            "Templates",
            "Snapshots",
            "agent-browser",
            "my-snap",
            "fixed size",
        ] {
            assert!(s.contains(want), "missing {want}\n{s}");
        }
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
