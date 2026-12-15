// output of the cloud account, project and token commands: plain lines, styled cards and tables, JSON
use super::layout::{BarFill, Col, INDENT, bar_segs, card, kv, spaces, table, usage_fill};
use super::live::fmt_dur;
use super::style::{Line, Seg, seg};
use super::{Mark, Out, pretty};
use crate::cloud::{
    api::{CacheToken, MachineInfo, Me, Member, PendingInvite, ProjectSummary},
    login::DeviceCode,
};
use crate::tui::{
    dash::human_bytes,
    view::{clean, fmt_count},
    views::common::{online, seen_text},
};
use ratatui::style::Style;
use serde_json::json;
use std::time::Duration;

fn one(out: &Out, m: Mark, body: Vec<Seg>) -> String {
    out.lines(&[out.status_line(m, body)])
}

fn short_id(id: &str) -> String {
    id.chars().take(12).collect()
}

fn dot(out: &Out) -> Seg {
    seg(format!("  {}  ", out.glyphs.sep), out.theme.dim)
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

pub fn login_card(out: &Out, dc: &DeviceCode) -> String {
    if !out.styled() {
        return format!(
            "To sign in, open\n  {}\nand confirm the code {}\n",
            dc.open_url(),
            dc.user_code
        );
    }
    let t = &out.theme;
    let mins = (dc.expires_in / 60).max(1);
    let body = [
        Line::new(),
        kv(
            "Open",
            4,
            vec![Seg {
                text: clean(dc.open_url(), 300),
                style: t.accent,
                keep: true,
            }],
            t,
        ),
        kv(
            "Code",
            4,
            vec![Seg {
                text: clean(&dc.user_code, 64),
                style: t.key,
                keep: true,
            }],
            t,
        ),
        Line::new(),
        Line::new().s(
            format!("Confirm the code in your browser. It expires in {mins} min."),
            t.dim,
        ),
    ];
    out.lines(&card(
        "Sign in to proj",
        t.bold,
        &body,
        out.width,
        t,
        &out.glyphs,
    ))
}

pub fn login_already(out: &Out, email: &str, host: &str) -> String {
    if !out.styled() {
        return format!(
            "already signed in as {email} on {host}; run `proj logout` first to switch accounts\n"
        );
    }
    let t = &out.theme;
    let l = out.status_line(
        Mark::Info,
        vec![
            seg("already signed in as ", t.text),
            seg(clean(email, 96), t.bold),
            seg(format!(" on {host}"), t.dim),
        ],
    );
    out.lines(&[
        l,
        out.hint_line("run `proj logout` first to switch accounts"),
    ])
}

pub fn login_done(out: &Out, email: &str, host: &str) -> String {
    let who = if email.is_empty() {
        "this account"
    } else {
        email
    };
    if !out.styled() {
        return format!("signed in as {who} on {host}\n");
    }
    let t = &out.theme;
    let body = [
        Line::new()
            .segs([out.mark(Mark::Ok)])
            .plain(" ")
            .s(clean(who, 96), t.bold),
        Line::new()
            .s(format!("connected to {host}"), t.dim)
            .segs([dot(out)])
            .s("this machine is signed in", t.dim),
    ];
    out.lines(&card("Signed in", t.ok, &body, out.width, t, &out.glyphs))
}

pub fn enrolled(out: &Out, machine: &str, host: &str, ephemeral: bool) -> String {
    let note = "it is ephemeral: the cloud removes it shortly after its last connection ends";
    if !out.styled() {
        return if ephemeral {
            format!("enrolled machine {machine} on {host}; {note}\n")
        } else {
            format!("enrolled machine {machine} on {host}\n")
        };
    }
    let t = &out.theme;
    let l = out.status_line(
        Mark::Ok,
        vec![
            seg("enrolled machine ", t.text),
            seg(clean(machine, 64), t.bold),
            seg(format!(" on {host}"), t.dim),
        ],
    );
    if ephemeral {
        out.lines(&[l, out.hint_line(note)])
    } else {
        out.lines(&[l])
    }
}

// `account` is the signed-out account's email, empty when it had none; None when no account was stored
pub fn logout(out: &Out, account: Option<&str>) -> String {
    let Some(email) = account else {
        return if out.styled() {
            one(out, Mark::Info, vec![seg("not signed in", out.theme.text)])
        } else {
            "not signed in\n".to_owned()
        };
    };
    if !out.styled() {
        let tail = if email.is_empty() {
            String::new()
        } else {
            format!(" ({email})")
        };
        return format!("signed out{tail}\n");
    }
    let mut body = vec![seg("signed out", out.theme.text)];
    if !email.is_empty() {
        body.push(seg(format!("  {}", clean(email, 96)), out.theme.dim));
    }
    one(out, Mark::Ok, body)
}

pub fn whoami(out: &Out, me: &Me, host: &str) -> String {
    let plan = me.plan.name.as_deref().unwrap_or("none");
    let u = &me.usage;
    if out.json() {
        let v = json!({
            "name": me.user.name,
            "email": me.user.email,
            "server": host,
            "plan": { "name": me.plan.name, "state": me.plan.state, "read_only_until": me.plan.read_only_until },
            "usage": {
                "storage_bytes": u.storage_bytes,
                "storage_quota": u.storage_quota,
                "cache_bytes": u.cache_bytes,
                "cache_quota": u.cache_quota,
            },
        });
        return format!("{}\n", pretty(&v));
    }
    if !out.styled() {
        let mut s = format!("{} <{}> on {host}\n", me.user.name, me.user.email);
        match me.plan.read_only_until.as_deref() {
            Some(t) => s.push_str(&format!("plan {plan} ({}, until {t})\n", me.plan.state)),
            None => s.push_str(&format!("plan {plan} ({})\n", me.plan.state)),
        }
        s.push_str(&format!(
            "storage {} of {}\n",
            human_bytes(u.storage_bytes),
            human_bytes(u.storage_quota)
        ));
        s.push_str(&format!(
            "build cache {} of {}\n",
            human_bytes(u.cache_bytes),
            human_bytes(u.cache_quota)
        ));
        return s;
    }
    let t = &out.theme;
    let lw = 11;
    let name = clean(&me.user.name, 64);
    let mut body = Vec::new();
    if !name.is_empty() {
        body.push(Line::new().s(name, t.bold));
    }
    body.push(
        Line::new()
            .s(clean(&me.user.email, 96), t.text)
            .segs([dot(out)])
            .s(host, t.dim),
    );
    body.push(Line::new());
    let state_style = match me.plan.state.as_str() {
        "active" => t.ok,
        "read_only" => t.warn,
        _ => t.dim,
    };
    let mut plan_row = vec![
        seg(clean(plan, 40), t.bold),
        seg("  ", Style::new()),
        seg(clean(&me.plan.state, 24), state_style),
    ];
    if let Some(until) = me.plan.read_only_until.as_deref() {
        plan_row.push(seg(format!("  until {}", clean(until, 40)), t.dim));
    }
    body.push(kv("Plan", lw, plan_row, t));
    body.push(usage_row(
        out,
        "Storage",
        lw,
        u.storage_bytes,
        u.storage_quota,
    ));
    body.push(usage_row(
        out,
        "Build cache",
        lw,
        u.cache_bytes,
        u.cache_quota,
    ));
    out.lines(&card("Account", t.bold, &body, out.width, t, &out.glyphs))
}

fn usage_row(out: &Out, label: &str, lw: usize, used: u64, quota: u64) -> Line {
    let t = &out.theme;
    if quota == 0 {
        return kv(
            label,
            lw,
            vec![seg(human_bytes(used), t.text), seg("  no quota", t.dim)],
            t,
        );
    }
    let ratio = (used as f64 / quota as f64).clamp(0.0, 1.0);
    let bw = if out.width >= 72 { 20 } else { 12 };
    let fill: BarFill = usage_fill(ratio, t);
    let mut v = bar_segs(ratio, bw, fill, t, &out.glyphs);
    v.push(seg("  ", Style::new()));
    v.push(seg(
        format!("{} of {}", human_bytes(used), human_bytes(quota)),
        t.text,
    ));
    v.push(seg(format!("  {}%", (ratio * 100.0).round() as u64), t.dim));
    kv(label, lw, v, t)
}

pub fn machines(out: &Out, all: &[MachineInfo], current_id: &str, now: u64) -> String {
    let cur = |m: &MachineInfo| m.current || m.id == current_id;
    if out.json() {
        let v: Vec<serde_json::Value> = all
            .iter()
            .map(|m| {
                json!({
                    "id": m.id,
                    "name": m.name,
                    "os": m.os,
                    "arch": m.arch,
                    "created_at": m.created_at,
                    "last_seen_at": m.last_seen_at,
                    "current": cur(m),
                })
            })
            .collect();
        return format!("{}\n", pretty(&serde_json::Value::Array(v)));
    }
    if !out.styled() {
        let mut s = String::new();
        for m in all {
            s.push_str(&format!(
                "{} {:<14} {:<24} {:<14} {}\n",
                if cur(m) { "*" } else { " " },
                short_id(&m.id),
                clean(&m.name, 24),
                format!("{}/{}", m.os, m.arch),
                m.last_seen_at.as_deref().unwrap_or("never")
            ));
        }
        return s;
    }
    let t = &out.theme;
    if all.is_empty() {
        return one(out, Mark::Info, vec![seg("no machines", t.text)]);
    }
    let rows: Vec<Vec<Seg>> = all
        .iter()
        .map(|m| {
            let c = cur(m);
            let seen = if online(m.last_seen_at.as_deref(), now) {
                seg("online", t.ok)
            } else {
                seg(seen_text(m.last_seen_at.as_deref(), now), t.dim)
            };
            vec![
                if c {
                    seg(out.glyphs.on, t.accent)
                } else {
                    seg(" ", Style::new())
                },
                seg(short_id(&m.id), t.dim),
                seg(clean(&m.name, 64), if c { t.bold } else { t.text }),
                seg(
                    format!("{}/{}", clean(&m.os, 16), clean(&m.arch, 16)),
                    t.dim,
                ),
                seen,
            ]
        })
        .collect();
    let cols = [
        Col::new(""),
        Col::new("ID"),
        Col::new("NAME").shrink(10),
        Col::new("SYSTEM").optional(1),
        Col::new("LAST SEEN"),
    ];
    let mut lines = table(&cols, &rows, out.width, INDENT, t, &out.glyphs);
    if all.iter().any(cur) {
        lines.push(Line::new());
        lines.push(
            Line::new()
                .plain(spaces(INDENT))
                .s(out.glyphs.on, t.accent)
                .plain(" ")
                .s("this machine", t.dim),
        );
    }
    out.lines(&lines)
}

pub fn machine_revoked(out: &Out, name: &str) -> String {
    if !out.styled() {
        return format!("revoked {}\n", clean(name, 64));
    }
    one(
        out,
        Mark::Ok,
        vec![
            seg("revoked ", out.theme.text),
            seg(clean(name, 64), out.theme.bold),
        ],
    )
}

pub fn project_line(p: &ProjectSummary) -> String {
    let host = if p.mode == "relay" {
        if p.host_online {
            "host online"
        } else {
            "host offline"
        }
    } else {
        ""
    };
    let name = if p.role == "owner" {
        p.name.clone()
    } else {
        format!("{}/{}", p.owner_email, p.name)
    };
    format!(
        "{:<32} {:<6} {:<7} {:>10} {}",
        clean(&name, 32),
        p.mode,
        p.role,
        human_bytes(p.storage_bytes),
        host
    )
}

pub fn projects(out: &Out, all: &[ProjectSummary]) -> String {
    if out.json() {
        let v: Vec<serde_json::Value> = all
            .iter()
            .map(|p| {
                json!({
                    "id": p.id,
                    "name": p.name,
                    "mode": p.mode,
                    "role": p.role,
                    "owner_email": p.owner_email,
                    "storage_bytes": p.storage_bytes,
                    "host_online": p.host_online,
                    "created_at": p.created_at,
                })
            })
            .collect();
        return format!("{}\n", pretty(&serde_json::Value::Array(v)));
    }
    if !out.styled() {
        if all.is_empty() {
            return "no projects; create one with `proj cloud create NAME`\n".to_owned();
        }
        return all
            .iter()
            .map(|p| format!("{}\n", project_line(p)))
            .collect();
    }
    let t = &out.theme;
    if all.is_empty() {
        let l = out.status_line(Mark::Info, vec![seg("no projects yet", t.text)]);
        return out.lines(&[l, out.hint_line("create one with `proj cloud create NAME`")]);
    }
    let rows: Vec<Vec<Seg>> = all
        .iter()
        .map(|p| {
            let name = if p.role == "owner" {
                p.name.clone()
            } else {
                format!("{}/{}", p.owner_email, p.name)
            };
            let host = match (p.mode == "relay", p.host_online) {
                (true, true) => seg(format!("{} online", out.glyphs.on), t.ok),
                (true, false) => seg(format!("{} offline", out.glyphs.off), t.dim),
                (false, _) => seg("", Style::new()),
            };
            vec![
                seg(clean(&name, 64), t.bold),
                seg(clean(&p.mode, 12), t.text),
                seg(clean(&p.role, 12), t.dim),
                seg(human_bytes(p.storage_bytes), t.text),
                host,
            ]
        })
        .collect();
    let cols = [
        Col::new("NAME").shrink(12),
        Col::new("MODE"),
        Col::new("ROLE").optional(2),
        Col::new("STORAGE").right(),
        Col::new("HOST").optional(1),
    ];
    out.lines(&table(&cols, &rows, out.width, INDENT, t, &out.glyphs))
}

// `arg` is the name as typed, which the relay hint repeats
pub fn project_created(
    out: &Out,
    mode: &str,
    name: &str,
    id: &str,
    relay: bool,
    arg: &str,
) -> String {
    if !out.styled() {
        let mut s = format!("created {mode} project {} ({id})\n", clean(name, 64));
        if relay {
            s.push_str(&format!(
                "host it from a machine with `proj host --cloud {arg}`\n"
            ));
        }
        return s;
    }
    let t = &out.theme;
    let l = out.status_line(
        Mark::Ok,
        vec![
            seg(format!("created {mode} project "), t.text),
            seg(clean(name, 64), t.bold),
            seg(format!("  {id}"), t.dim),
        ],
    );
    let mut lines = vec![l];
    if relay {
        lines.push(out.hint_line(&format!(
            "host it from a machine with `proj host --cloud {arg}`"
        )));
    }
    out.lines(&lines)
}

pub fn delete_prompt(out: &Out, name: &str) -> String {
    if !out.styled() {
        return format!("This deletes '{name}' and every stored file. Type its name to confirm: ");
    }
    let t = &out.theme;
    let l = out.status_line(
        Mark::Warn,
        vec![
            seg("This deletes ", t.text),
            seg(clean(name, 64), t.bold),
            seg(" and every stored file.", t.text),
        ],
    );
    format!(
        "{}{}Type its name to confirm {} ",
        out.lines(&[l]),
        spaces(INDENT + 2),
        out.glyphs.pointer
    )
}

pub fn project_deleted(out: &Out, name: &str) -> String {
    if !out.styled() {
        return format!("deleted {}\n", clean(name, 64));
    }
    one(
        out,
        Mark::Ok,
        vec![
            seg("deleted ", out.theme.text),
            seg(clean(name, 64), out.theme.bold),
        ],
    )
}

pub fn push_scan(out: &Out, files: usize, dirs: usize, bytes: u64) -> String {
    if !out.styled() {
        return format!(
            "{files} files, {dirs} directories, {} to upload\n",
            human_bytes(bytes)
        );
    }
    let t = &out.theme;
    let body = vec![
        seg(files.to_string(), t.bold),
        seg(" files", t.text),
        dot(out),
        seg(dirs.to_string(), t.bold),
        seg(" directories", t.text),
        dot(out),
        seg(human_bytes(bytes), t.bold),
        seg(" to upload", t.text),
    ];
    one(out, Mark::Info, body)
}

pub fn push_exists(out: &Out, name: &str) -> String {
    if !out.styled() {
        return format!("project '{name}' exists; uploading what is missing\n");
    }
    let t = &out.theme;
    one(
        out,
        Mark::Info,
        vec![
            seg("project ", t.text),
            seg(clean(name, 64), t.bold),
            seg(" exists; uploading what is missing", t.text),
        ],
    )
}

#[derive(Clone, Debug, Default)]
pub struct PushStats {
    pub files: u64,
    pub bytes: u64,
    pub dirs: u64,
    pub links: u64,
    pub unchanged: u64,
    pub hook_samples: u64,
    pub conflicts: u64,
    pub refused: u64,
    // failures other than refusals
    pub failed: u64,
    pub elapsed: Duration,
}

pub fn push_summary(out: &Out, project: &str, s: &PushStats) -> String {
    if !out.styled() {
        let mut text = format!(
            "pushed {} files ({}), {} directories, {} links to '{}'\n",
            s.files,
            human_bytes(s.bytes),
            s.dirs,
            s.links,
            clean(project, 64)
        );
        if s.unchanged > 0 {
            text.push_str(&format!("{} entries were already there\n", s.unchanged));
        }
        if s.hook_samples > 0 {
            text.push_str(&format!(
                "{} git hook samples were left out: git never runs them\n",
                s.hook_samples
            ));
        }
        if s.refused > 0 {
            text.push_str(&format!(
                "{} entries were refused by the project\n",
                s.refused
            ));
        }
        return text;
    }
    let t = &out.theme;
    let lw = 11;
    let problems = s.conflicts > 0 || s.refused > 0 || s.failed > 0;
    let head = out.mark(if problems { Mark::Warn } else { Mark::Ok });
    let mut body = vec![
        Line::new()
            .segs([head])
            .plain(" ")
            .s(clean(project, 64), t.bold),
        Line::new(),
    ];
    let mut row = |label: &str, v: Vec<Seg>| body.push(kv(label, lw, v, t));
    row("Files", vec![seg(fmt_count(s.files), t.bold)]);
    row("Size", vec![seg(human_bytes(s.bytes), t.bold)]);
    row("Directories", vec![seg(fmt_count(s.dirs), t.text)]);
    if s.links > 0 {
        row("Links", vec![seg(fmt_count(s.links), t.text)]);
    }
    if s.unchanged > 0 {
        row(
            "Unchanged",
            vec![
                seg(plural(s.unchanged, "entry was", "entries were"), t.text),
                seg(" already there", t.dim),
            ],
        );
    }
    if s.hook_samples > 0 {
        row(
            "Skipped",
            vec![
                seg(
                    format!("{} hook samples", fmt_count(s.hook_samples)),
                    t.text,
                ),
                seg(" git never runs them", t.dim),
            ],
        );
    }
    if s.conflicts > 0 {
        row(
            "Conflicts",
            vec![
                seg(fmt_count(s.conflicts), t.err),
                seg(" present with different content, not overwritten", t.dim),
            ],
        );
    }
    if s.refused > 0 {
        row(
            "Refused",
            vec![
                seg(fmt_count(s.refused), t.err),
                seg(" not accepted by the project", t.dim),
            ],
        );
    }
    if s.failed > 0 {
        row("Failed", vec![seg(fmt_count(s.failed), t.err)]);
    }
    let took = if s.elapsed.as_secs() == 0 {
        format!("{} ms", s.elapsed.as_millis())
    } else {
        fmt_dur(s.elapsed.as_secs())
    };
    let mut time = vec![seg(took, t.text)];
    let secs = s.elapsed.as_secs_f64();
    if s.bytes > 0 && secs >= 1.0 {
        time.push(seg(
            format!("  {}/s", human_bytes((s.bytes as f64 / secs) as u64)),
            t.dim,
        ));
    }
    row("Time", time);
    let title = if problems {
        "Pushed with problems"
    } else {
        "Pushed"
    };
    out.lines(&card(
        title,
        if problems { t.warn } else { t.ok },
        &body,
        out.width,
        t,
        &out.glyphs,
    ))
}

// one line per path the project refused
pub fn push_refused(out: &Out, paths: &[String]) -> String {
    if !out.styled() {
        return paths
            .iter()
            .map(|p| format!("refused: {}\n", clean(p, 200)))
            .collect();
    }
    let t = &out.theme;
    paths
        .iter()
        .map(|p| {
            one(
                out,
                Mark::Warn,
                vec![seg("refused ", t.text), seg(clean(p, 200), t.bold)],
            )
        })
        .collect()
}

pub fn members(out: &Out, list: &[Member], pending: &[PendingInvite]) -> String {
    let who = |m: &Member| {
        if m.email.is_empty() {
            m.user_id.clone()
        } else {
            m.email.clone()
        }
    };
    if !out.styled() {
        let mut s: String = list
            .iter()
            .map(|m| format!("{:<8} {}\n", m.role, who(m)))
            .collect();
        for i in pending {
            s.push_str(&format!("{:<8} {} (invited)\n", i.role, i.email));
        }
        return s;
    }
    let t = &out.theme;
    if list.is_empty() && pending.is_empty() {
        return one(out, Mark::Info, vec![seg("nobody has access yet", t.text)]);
    }
    let role_color = |role: &str| match role {
        "owner" => t.accent,
        "editor" => t.text,
        _ => t.dim,
    };
    let mut rows: Vec<Vec<Seg>> = list
        .iter()
        .map(|m| {
            vec![
                seg(clean(&m.role, 12), role_color(&m.role)),
                seg(clean(&who(m), 96), t.text),
                seg(clean(&m.name, 48), t.dim),
            ]
        })
        .collect();
    rows.extend(pending.iter().map(|i| {
        vec![
            seg(clean(&i.role, 12), role_color(&i.role)),
            seg(clean(&i.email, 96), t.text),
            seg("invited", t.dim),
        ]
    }));
    let cols = [
        Col::new("ROLE"),
        Col::new("EMAIL").shrink(16),
        Col::new("NAME").optional(1),
    ];
    out.lines(&table(&cols, &rows, out.width, INDENT, t, &out.glyphs))
}

pub fn shared(out: &Out, email: &str, project: &str, role: &str) -> String {
    if !out.styled() {
        return format!(
            "invited {email} to '{project}' as {role}: access starts when they accept, and the invitation expires in 7 days\n"
        );
    }
    let t = &out.theme;
    let l = out.status_line(
        Mark::Ok,
        vec![
            seg("invited ", t.text),
            seg(clean(email, 96), t.bold),
            seg(" to ", t.text),
            seg(clean(project, 64), t.bold),
            seg(" as ", t.text),
            seg(clean(role, 16), t.bold),
        ],
    );
    out.lines(&[
        l,
        out.hint_line("access starts when they accept; the invitation expires in 7 days"),
    ])
}

// an existing member's role changes at once, unlike an invitee's access, which waits for them to accept
pub fn role_set(out: &Out, email: &str, project: &str, role: &str, was: &str) -> String {
    if was == role {
        let text = format!("{email} already has the role {role} on '{project}': nothing changed");
        if !out.styled() {
            return format!("{text}\n");
        }
        let t = &out.theme;
        return one(
            out,
            Mark::Info,
            vec![
                seg(clean(email, 96), t.bold),
                seg(" already has the role ", t.text),
                seg(clean(role, 16), t.bold),
                seg(" on ", t.text),
                seg(clean(project, 64), t.bold),
                seg(": nothing changed", t.text),
            ],
        );
    }
    if !out.styled() {
        return format!(
            "set {email} to {role} on '{project}' (was {was}): the new role applies at once\n"
        );
    }
    let t = &out.theme;
    let l = out.status_line(
        Mark::Ok,
        vec![
            seg("set ", t.text),
            seg(clean(email, 96), t.bold),
            seg(" to ", t.text),
            seg(clean(role, 16), t.bold),
            seg(" on ", t.text),
            seg(clean(project, 64), t.bold),
        ],
    );
    out.lines(&[
        l,
        out.hint_line(&format!(
            "they were {}; the new role applies at once",
            clean(was, 16)
        )),
    ])
}

pub fn unshared(out: &Out, email: &str, project: &str) -> String {
    if !out.styled() {
        return format!("removed {email} from '{project}'\n");
    }
    let t = &out.theme;
    one(
        out,
        Mark::Ok,
        vec![
            seg("removed ", t.text),
            seg(clean(email, 96), t.bold),
            seg(" from ", t.text),
            seg(clean(project, 64), t.bold),
        ],
    )
}

pub fn tokens(out: &Out, list: &[CacheToken], now: u64) -> String {
    if out.json() {
        let v: Vec<serde_json::Value> = list
            .iter()
            .map(|t| json!({ "id": t.id, "name": t.name, "created_at": t.created_at, "last_used_at": t.last_used_at }))
            .collect();
        return format!("{}\n", pretty(&serde_json::Value::Array(v)));
    }
    if !out.styled() {
        if list.is_empty() {
            return "no cache tokens; `proj run` creates one for this machine when needed\n"
                .to_owned();
        }
        return list
            .iter()
            .map(|t| {
                format!(
                    "{:<14} {:<24} last used {}\n",
                    t.id,
                    clean(&t.name, 24),
                    t.last_used_at.as_deref().unwrap_or("never")
                )
            })
            .collect();
    }
    let th = &out.theme;
    if list.is_empty() {
        let l = out.status_line(Mark::Info, vec![seg("no cache tokens", th.text)]);
        return out.lines(&[
            l,
            out.hint_line("`proj run` creates one for this machine when needed"),
        ]);
    }
    let rows: Vec<Vec<Seg>> = list
        .iter()
        .map(|t| {
            vec![
                seg(t.id.clone(), th.dim),
                seg(clean(&t.name, 64), th.bold),
                seg(seen_text(t.last_used_at.as_deref(), now), th.dim),
            ]
        })
        .collect();
    let cols = [
        Col::new("ID"),
        Col::new("NAME").shrink(12),
        Col::new("LAST USED"),
    ];
    out.lines(&table(&cols, &rows, out.width, INDENT, th, &out.glyphs))
}

// the secret sits on one line of its own, highlighted and never cut, so it can be selected whole
pub fn token_created(out: &Out, token: &str) -> String {
    if !out.styled() {
        return format!("{token}\nthis token is shown once; keep it secret\n");
    }
    let t = &out.theme;
    let shown = Seg {
        text: format!(" {} ", clean(token, 400)),
        style: t.sel.patch(t.key),
        keep: true,
    };
    let body = [
        Line::new(),
        Line::new().segs([shown]),
        Line::new(),
        Line::new()
            .segs([out.mark(Mark::Warn)])
            .plain(" ")
            .s("Shown once. Copy it now and keep it secret.", t.bold),
        Line::new()
            .plain("  ")
            .s("Double-click the token to select it whole.", t.dim),
    ];
    out.lines(&card(
        "Build cache token",
        t.bold,
        &body,
        out.width,
        t,
        &out.glyphs,
    ))
}

pub fn token_revoked(out: &Out, name: &str) -> String {
    if !out.styled() {
        return format!("revoked {}\n", clean(name, 64));
    }
    one(
        out,
        Mark::Ok,
        vec![
            seg("revoked ", out.theme.text),
            seg(clean(name, 64), out.theme.bold),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::api::{PlanInfo, Usage, UserInfo};
    use crate::output::style::strip_ansi;
    use crate::settings::Motion;
    use crate::tui::theme::{Depth, Tone};

    fn styled(width: usize) -> Out {
        Out::fixed(width, Depth::True, Tone::Dark, true, Motion::Full)
    }

    fn shown(s: &str) -> String {
        strip_ansi(s)
    }

    fn me(quota: u64) -> Me {
        Me {
            user: UserInfo {
                id: "u1".into(),
                email: "zak@example.com".into(),
                name: "Zak".into(),
            },
            plan: PlanInfo {
                name: Some("pro".into()),
                state: "active".into(),
                read_only_until: None,
            },
            usage: Usage {
                storage_bytes: 3 << 30,
                storage_quota: quota,
                cache_bytes: 512 << 20,
                cache_quota: 10 << 30,
            },
        }
    }

    fn machine(id: &str, name: &str, seen: Option<&str>, current: bool) -> MachineInfo {
        MachineInfo {
            id: id.into(),
            name: name.into(),
            os: "macos".into(),
            arch: "arm64".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            last_seen_at: seen.map(Into::into),
            current,
        }
    }

    fn project(name: &str, mode: &str, role: &str, online: bool) -> ProjectSummary {
        ProjectSummary {
            id: "p1".into(),
            name: name.into(),
            mode: mode.into(),
            role: role.into(),
            owner_email: "o@x.io".into(),
            storage_bytes: 2048,
            host_online: online,
            created_at: String::new(),
        }
    }

    #[test]
    fn an_enrolled_machine_is_reported_as_ephemeral() {
        let plain = enrolled(&Out::plain(false), "proj-web", "proj.sh", true);
        assert!(
            plain.starts_with("enrolled machine proj-web on proj.sh; "),
            "{plain}"
        );
        assert!(plain.contains("ephemeral"), "{plain}");
        let durable = enrolled(&Out::plain(false), "proj-web", "proj.sh", false);
        assert_eq!(durable, "enrolled machine proj-web on proj.sh\n");
        let s = shown(&enrolled(&styled(80), "proj-web", "proj.sh", true));
        assert!(
            s.contains("enrolled machine proj-web on proj.sh") && s.contains("ephemeral"),
            "{s}"
        );
    }

    #[test]
    fn plain_whoami_keeps_its_four_lines() {
        let o = Out::plain(false);
        assert_eq!(
            whoami(&o, &me(10 << 30), "proj.sh"),
            "Zak <zak@example.com> on proj.sh\nplan pro (active)\nstorage 3.0 GiB of 10.0 GiB\nbuild cache 512.0 MiB of 10.0 GiB\n"
        );
        let mut m = me(0);
        m.plan.read_only_until = Some("2026-02-01".into());
        assert!(whoami(&o, &m, "h").contains("plan pro (active, until 2026-02-01)\n"));
    }

    #[test]
    fn whoami_json_has_a_stable_shape() {
        let mut o = Out::plain(true);
        o.width = 80;
        let v: serde_json::Value =
            serde_json::from_str(&whoami(&o, &me(10 << 30), "proj.sh")).unwrap();
        assert_eq!(v["email"], "zak@example.com");
        assert_eq!(v["server"], "proj.sh");
        assert_eq!(v["plan"]["state"], "active");
        assert!(v["plan"]["read_only_until"].is_null());
        assert_eq!(v["usage"]["storage_bytes"], 3u64 << 30);
        assert_eq!(v["usage"]["cache_quota"], 10u64 << 30);
        assert_eq!(v.as_object().unwrap().len(), 5);
    }

    #[test]
    fn the_styled_account_card_shows_plan_and_usage_bars() {
        let s = whoami(&styled(80), &me(10 << 30), "proj.sh");
        let p = shown(&s);
        assert!(p.contains("╭─ Account "), "{p}");
        assert!(p.contains("Zak") && p.contains("zak@example.com  ·  proj.sh"));
        assert!(p.contains(&format!("{:<11}  pro  active", "Plan")), "{p}");
        assert!(
            p.contains(&format!("{:<11}  ", "Storage")) && p.contains("3.0 GiB of 10.0 GiB  30%"),
            "{p}"
        );
        assert!(
            p.contains(&format!("{:<11}  ", "Build cache"))
                && p.contains("512.0 MiB of 10.0 GiB  5%"),
            "{p}"
        );
        assert!(p.contains('█') && p.contains('░'));
        assert!(s.contains("\x1b[") && s.ends_with('\n'));
        assert!(p.lines().all(|l| crate::tui::widgets::str_width(l) <= 80));
        let no_quota = shown(&whoami(&styled(80), &me(0), "h"));
        assert!(no_quota.contains("3.0 GiB  no quota"), "{no_quota}");
    }

    #[test]
    fn the_account_card_has_an_ascii_form_at_narrow_widths() {
        let o = Out::fixed(50, Depth::Ansi16, Tone::Dark, false, Motion::Off);
        let p = shown(&whoami(&o, &me(10 << 30), "proj.sh"));
        assert!(
            p.is_ascii() && p.contains("+- Account ") && p.contains('#'),
            "{p}"
        );
        assert!(p.lines().all(|l| l.len() <= 50), "{p}");
    }

    #[test]
    fn plain_machines_keep_their_columns() {
        let all = [
            machine(
                "abcdef1234567890",
                "laptop",
                Some("2026-01-02T03:04:05Z"),
                true,
            ),
            machine("zz", "vm", None, false),
        ];
        assert_eq!(
            machines(&Out::plain(false), &all, "", 0),
            format!(
                "* {:<14} {:<24} {:<14} 2026-01-02T03:04:05Z\n  {:<14} {:<24} {:<14} never\n",
                "abcdef123456", "laptop", "macos/arm64", "zz", "vm", "macos/arm64"
            )
        );
        assert!(
            machines(&Out::plain(false), &all, "zz", 0)
                .lines()
                .nth(1)
                .unwrap()
                .starts_with("* zz")
        );
        assert_eq!(machines(&Out::plain(false), &[], "", 0), "");
    }

    #[test]
    fn styled_machines_mark_the_current_one_and_show_relative_times() {
        let now = crate::tui::views::common::parse_rfc3339("2026-06-01T12:00:00Z").unwrap();
        let all = [
            machine(
                "abcdef1234567890",
                "laptop",
                Some("2026-06-01T11:59:50Z"),
                true,
            ),
            machine("11112222", "build-box", Some("2026-06-01T09:00:00Z"), false),
            machine("33334444", "old", None, false),
        ];
        let s = machines(&styled(80), &all, "", now);
        let p = shown(&s);
        assert!(
            p.contains("ID") && p.contains("NAME") && p.contains("LAST SEEN"),
            "{p}"
        );
        assert!(p.contains("●  abcdef123456  laptop"), "{p}");
        assert!(
            p.contains("online") && p.contains("3 h ago") && p.contains("never"),
            "{p}"
        );
        assert!(p.trim_end().ends_with("● this machine"), "{p}");
        assert!(s.contains("\x1b["));
        assert!(!p.contains(" \n"), "no trailing spaces: {p:?}");
    }

    #[test]
    fn machines_json_marks_the_current_machine() {
        let all = [
            machine("a1", "laptop", None, false),
            machine("b2", "vm", Some("2026-01-01T00:00:00Z"), false),
        ];
        let v: serde_json::Value =
            serde_json::from_str(&machines(&Out::plain(true), &all, "b2", 0)).unwrap();
        assert_eq!(v[0]["current"], false);
        assert_eq!(v[1]["current"], true);
        assert!(v[0]["last_seen_at"].is_null());
        assert_eq!(v[1]["arch"], "arm64");
        assert_eq!(machines(&Out::plain(true), &[], "", 0), "[]\n");
    }

    // the macos app decodes this exact shape; `machines live` and `machines show` must never change it
    #[test]
    fn machines_json_shape_is_golden() {
        let all = [machine("a1", "laptop", Some("2026-02-03T04:05:06Z"), true)];
        assert_eq!(
            machines(&Out::plain(true), &all, "", 0),
            concat!(
                "[\n",
                "  {\n",
                "    \"arch\": \"arm64\",\n",
                "    \"created_at\": \"2026-01-01T00:00:00Z\",\n",
                "    \"current\": true,\n",
                "    \"id\": \"a1\",\n",
                "    \"last_seen_at\": \"2026-02-03T04:05:06Z\",\n",
                "    \"name\": \"laptop\",\n",
                "    \"os\": \"macos\"\n",
                "  }\n",
                "]\n"
            )
        );
    }

    #[test]
    fn plain_projects_keep_the_fixed_width_line() {
        let o = Out::plain(false);
        let all = [
            project("web", "relay", "owner", true),
            project("lib", "cloud", "editor", false),
        ];
        let text = projects(&o, &all);
        let rows: Vec<&str> = text.lines().collect();
        assert_eq!(
            rows[0],
            format!(
                "{:<32} {:<6} {:<7} {:>10} host online",
                "web", "relay", "owner", "2.0 KiB"
            )
        );
        assert_eq!(
            rows[1],
            format!(
                "{:<32} {:<6} {:<7} {:>10} ",
                "o@x.io/lib", "cloud", "editor", "2.0 KiB"
            )
        );
        assert_eq!(
            projects(&o, &[]),
            "no projects; create one with `proj cloud create NAME`\n"
        );
    }

    #[test]
    fn styled_projects_show_host_state_and_drop_columns_when_narrow() {
        let all = [
            project("web", "relay", "owner", true),
            project("lib", "cloud", "viewer", false),
            project("api", "relay", "owner", false),
        ];
        let wide = shown(&projects(&styled(90), &all));
        assert!(
            wide.contains("NAME")
                && wide.contains("STORAGE")
                && wide.contains("● online")
                && wide.contains("○ offline"),
            "{wide}"
        );
        assert!(wide.contains("o@x.io/lib"));
        let narrow = shown(&projects(&styled(36), &all));
        assert!(
            !narrow.contains("HOST") && narrow.contains("NAME"),
            "{narrow}"
        );
        let empty = shown(&projects(&styled(80), &[]));
        assert_eq!(
            empty,
            "  ● no projects yet\n  › create one with proj cloud create NAME\n"
        );
    }

    #[test]
    fn projects_json_lists_every_field() {
        let v: serde_json::Value = serde_json::from_str(&projects(
            &Out::plain(true),
            &[project("web", "relay", "owner", true)],
        ))
        .unwrap();
        assert_eq!(v[0]["name"], "web");
        assert_eq!(v[0]["host_online"], true);
        assert_eq!(v[0]["storage_bytes"], 2048);
        assert_eq!(v[0].as_object().unwrap().len(), 8);
    }

    #[test]
    fn cloud_create_and_delete_lines() {
        let o = Out::plain(false);
        assert_eq!(
            project_created(&o, "cloud", "test-project", "p_1", false, "test-project"),
            "created cloud project test-project (p_1)\n"
        );
        assert_eq!(
            project_created(&o, "relay", "web", "p_2", true, "web"),
            "created relay project web (p_2)\nhost it from a machine with `proj host --cloud web`\n"
        );
        assert_eq!(project_deleted(&o, "web"), "deleted web\n");
        assert_eq!(
            delete_prompt(&o, "web"),
            "This deletes 'web' and every stored file. Type its name to confirm: "
        );
        let s = styled(80);
        assert_eq!(
            shown(&project_created(
                &s,
                "cloud",
                "test-project",
                "p_1",
                false,
                "x"
            )),
            "  ✓ created cloud project test-project  p_1\n"
        );
        assert_eq!(
            shown(&project_created(&s, "relay", "web", "p_2", true, "web")),
            "  ✓ created relay project web  p_2\n  › host it from a machine with proj host --cloud web\n"
        );
        assert_eq!(shown(&project_deleted(&s, "web")), "  ✓ deleted web\n");
        assert!(shown(&delete_prompt(&s, "web")).ends_with("  Type its name to confirm › "));
    }

    #[test]
    fn push_lines_plain_and_styled() {
        let o = Out::plain(false);
        assert_eq!(
            push_scan(&o, 664, 38, 30_822_604),
            "664 files, 38 directories, 29.4 MiB to upload\n"
        );
        assert_eq!(
            push_exists(&o, "web"),
            "project 'web' exists; uploading what is missing\n"
        );
        let stats = PushStats {
            files: 664,
            bytes: 30_822_604,
            dirs: 38,
            links: 2,
            unchanged: 5,
            hook_samples: 3,
            elapsed: Duration::from_secs(10),
            ..PushStats::default()
        };
        assert_eq!(
            push_summary(&o, "web", &stats),
            "pushed 664 files (29.4 MiB), 38 directories, 2 links to 'web'\n5 entries were already there\n3 git hook samples were left out: git never runs them\n"
        );
        let s = styled(80);
        assert_eq!(
            shown(&push_scan(&s, 664, 38, 30_822_604)),
            "  ● 664 files  ·  38 directories  ·  29.4 MiB to upload\n"
        );
        let card = shown(&push_summary(&s, "web", &stats));
        assert!(
            card.contains("╭─ Pushed ") && card.contains("✓ web"),
            "{card}"
        );
        for (label, value) in [
            ("Files", "664"),
            ("Size", "29.4 MiB"),
            ("Directories", "38"),
            ("Links", "2"),
            ("Skipped", "3 hook samples"),
            ("Time", "10s  2.9 MiB/s"),
        ] {
            let want = format!("{label:<11}  {value}");
            assert!(card.contains(&want), "{want} in {card}");
        }
        let bad = PushStats {
            conflicts: 2,
            failed: 1,
            ..stats.clone()
        };
        let card = shown(&push_summary(&s, "web", &bad));
        assert!(
            card.contains("Pushed with problems")
                && card.contains("▲ web")
                && card.contains("Conflicts")
                && card.contains("Failed"),
            "{card}"
        );
        let refused = PushStats {
            refused: 2,
            ..stats
        };
        let card = shown(&push_summary(&s, "web", &refused));
        assert!(
            card.contains("Pushed with problems")
                && card.contains(&format!("{:<11}  2 not accepted", "Refused")),
            "{card}"
        );
        assert!(
            push_summary(&o, "web", &refused).ends_with("2 entries were refused by the project\n")
        );
        let paths = [".git/config".to_owned(), ".git/hooks/pre-commit".to_owned()];
        assert_eq!(
            push_refused(&o, &paths),
            "refused: .git/config\nrefused: .git/hooks/pre-commit\n"
        );
        let lines = shown(&push_refused(&s, &paths));
        assert!(
            lines.contains("refused .git/config")
                && lines.contains("refused .git/hooks/pre-commit"),
            "{lines}"
        );
    }

    #[test]
    fn share_and_unshare_lines() {
        let o = Out::plain(false);
        let list = [
            Member {
                user_id: "u1".into(),
                email: "a@b.io".into(),
                name: "A".into(),
                role: "owner".into(),
            },
            Member {
                user_id: "u2".into(),
                email: String::new(),
                name: String::new(),
                role: "viewer".into(),
            },
        ];
        assert_eq!(members(&o, &list, &[]), "owner    a@b.io\nviewer   u2\n");
        let waiting = [PendingInvite {
            id: "i1".into(),
            email: "c@d.io".into(),
            role: "editor".into(),
        }];
        assert_eq!(
            members(&o, &list, &waiting),
            "owner    a@b.io\nviewer   u2\neditor   c@d.io (invited)\n"
        );
        assert_eq!(
            shared(&o, "a@b.io", "web", "editor"),
            "invited a@b.io to 'web' as editor: access starts when they accept, and the invitation expires in 7 days\n"
        );
        assert_eq!(unshared(&o, "a@b.io", "web"), "removed a@b.io from 'web'\n");
        let s = styled(80);
        let t = shown(&members(&s, &list, &[]));
        assert!(
            t.contains("ROLE") && t.contains("owner") && t.contains("a@b.io") && t.contains("u2"),
            "{t}"
        );
        let t = shown(&shared(&s, "a@b.io", "web", "editor"));
        assert!(
            t.contains("✓ invited a@b.io to web as editor")
                && t.contains("› access starts when they accept; the invitation expires in 7 days"),
            "{t}"
        );
        assert_eq!(
            shown(&unshared(&s, "a@b.io", "web")),
            "  ✓ removed a@b.io from web\n"
        );
    }

    #[test]
    fn token_listing_plain_json_and_styled() {
        let toks = [CacheToken {
            id: "tok_abcdefghijklmnop".into(),
            name: "ci".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            last_used_at: None,
        }];
        let o = Out::plain(false);
        assert_eq!(
            tokens(&o, &toks, 0),
            format!(
                "{:<14} {:<24} last used never\n",
                "tok_abcdefghijklmnop", "ci"
            )
        );
        assert_eq!(
            tokens(&o, &[], 0),
            "no cache tokens; `proj run` creates one for this machine when needed\n"
        );
        let v: serde_json::Value =
            serde_json::from_str(&tokens(&Out::plain(true), &toks, 0)).unwrap();
        assert_eq!(v[0]["id"], "tok_abcdefghijklmnop");
        assert!(v[0]["last_used_at"].is_null());
        let t = shown(&tokens(&styled(80), &toks, 0));
        assert!(
            t.contains("LAST USED") && t.contains("tok_abcdefghijklmnop") && t.contains("never"),
            "{t}"
        );
    }

    #[test]
    fn a_new_token_is_shown_whole_in_a_highlighted_box() {
        assert_eq!(
            token_created(&Out::plain(false), "sec_123"),
            "sec_123\nthis token is shown once; keep it secret\n"
        );
        let token = format!("proj_{}", "k".repeat(60));
        let s = token_created(&styled(80), &token);
        let p = shown(&s);
        assert!(
            p.contains(&format!(" {token} ")),
            "the whole token on one line: {p}"
        );
        assert!(
            p.contains("Shown once")
                && p.contains("Double-click")
                && p.contains("╭─ Build cache token ")
        );
        assert!(s.contains("\x1b[") && s.contains(&token));
        let narrow = shown(&token_created(&styled(40), &token));
        assert!(narrow.contains(&token), "{narrow}");
        assert_eq!(token_revoked(&Out::plain(false), "ci"), "revoked ci\n");
    }

    #[test]
    fn login_cards_keep_the_url_and_code_whole() {
        let dc = DeviceCode {
            device_code: "d".into(),
            user_code: "ABCD-EFGH".into(),
            verification_uri: "https://proj.sh/device".into(),
            verification_uri_complete: Some("https://proj.sh/device?user_code=ABCD-EFGH".into()),
            expires_in: 900,
            interval: 5,
        };
        assert_eq!(
            login_card(&Out::plain(false), &dc),
            "To sign in, open\n  https://proj.sh/device?user_code=ABCD-EFGH\nand confirm the code ABCD-EFGH\n"
        );
        let p = shown(&login_card(&styled(80), &dc));
        assert!(
            p.contains("╭─ Sign in to proj ")
                && p.contains("Open  ")
                && p.contains("https://proj.sh/device?user_code=ABCD-EFGH"),
            "{p}"
        );
        assert!(
            p.contains("Code  ABCD-EFGH") && p.contains("expires in 15 min"),
            "{p}"
        );
        let tiny = shown(&login_card(&styled(30), &dc));
        assert!(
            tiny.contains("https://proj.sh/device?user_code=ABCD-EFGH"),
            "{tiny}"
        );
    }

    #[test]
    fn sign_in_and_out_lines() {
        let o = Out::plain(false);
        assert_eq!(
            login_done(&o, "a@b.io", "proj.sh"),
            "signed in as a@b.io on proj.sh\n"
        );
        assert_eq!(
            login_done(&o, "", "proj.sh"),
            "signed in as this account on proj.sh\n"
        );
        assert_eq!(
            login_already(&o, "a@b.io", "proj.sh"),
            "already signed in as a@b.io on proj.sh; run `proj logout` first to switch accounts\n"
        );
        assert_eq!(logout(&o, None), "not signed in\n");
        assert_eq!(logout(&o, Some("a@b.io")), "signed out (a@b.io)\n");
        assert_eq!(logout(&o, Some("")), "signed out\n");
        let s = styled(80);
        assert!(shown(&login_done(&s, "a@b.io", "proj.sh")).contains("✓ a@b.io"));
        assert_eq!(
            shown(&logout(&s, Some("a@b.io"))),
            "  ✓ signed out  a@b.io\n"
        );
        assert_eq!(shown(&logout(&s, None)), "  ● not signed in\n");
        assert!(shown(&login_already(&s, "a@b.io", "proj.sh")).contains("› run proj logout first"));
        assert_eq!(machine_revoked(&o, "vm"), "revoked vm\n");
    }

    #[test]
    fn external_strings_in_account_output_carry_no_escapes() {
        let o = styled(100);
        let evil = "x\x1b[2J\u{202e}\x07y";
        let all = [
            machines(&o, &[machine("a\x1b[2J", evil, None, false)], "", 0),
            members(
                &o,
                &[Member {
                    user_id: evil.into(),
                    email: evil.into(),
                    name: evil.into(),
                    role: evil.into(),
                }],
                &[PendingInvite {
                    id: evil.into(),
                    email: evil.into(),
                    role: evil.into(),
                }],
            ),
            shared(&o, evil, evil, evil),
            unshared(&o, evil, evil),
            machine_revoked(&o, evil),
            token_revoked(&o, evil),
            tokens(
                &o,
                &[CacheToken {
                    id: evil.into(),
                    name: evil.into(),
                    created_at: String::new(),
                    last_used_at: Some(evil.into()),
                }],
                0,
            ),
        ];
        for s in all {
            let p = shown(&s);
            assert!(
                !p.chars()
                    .any(|c| c != '\n' && crate::tui::view::is_hidden_char(c)),
                "{p:?}"
            );
        }
    }

    #[test]
    fn sharing_says_whether_access_waits_for_an_accept_or_a_role_changed_at_once() {
        let plain = Out::plain(false);
        let invite = shared(&plain, "a@x.io", "orbit", "editor");
        assert!(
            invite.contains("access starts when they accept"),
            "{invite}"
        );
        let changed = role_set(&plain, "a@x.io", "orbit", "editor", "viewer");
        assert_eq!(
            changed,
            "set a@x.io to editor on 'orbit' (was viewer): the new role applies at once\n"
        );
        assert!(!changed.contains("accept"));
        let same = role_set(&plain, "a@x.io", "orbit", "editor", "editor");
        assert_eq!(
            same,
            "a@x.io already has the role editor on 'orbit': nothing changed\n"
        );
        let out = styled(100);
        let invite = shown(&shared(&out, "a@x.io", "orbit", "editor"));
        assert!(
            invite.contains("access starts when they accept"),
            "{invite}"
        );
        let changed = shown(&role_set(&out, "a@x.io", "orbit", "viewer", "editor"));
        assert!(
            changed.contains("set a@x.io to viewer on orbit"),
            "{changed}"
        );
        assert!(changed.contains("applies at once") && !changed.contains("accept"));
        let same = shown(&role_set(&out, "a@x.io", "orbit", "viewer", "viewer"));
        assert!(same.contains("nothing changed"), "{same}");
    }
}
