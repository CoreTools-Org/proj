// what `proj exec`, `proj jobs`, `proj shared` and `proj machines live|show` print: the ndjson events of the
// streaming commands, the json shapes of the listings, plain tables, and target output made safe for a terminal
use super::Out;
use crate::tui::view::{clean, fmt_bytes, is_hidden_char};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

// one line of a streaming command's --json output; `t` comes first
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Event {
    Job {
        machine: String,
        job: String,
        state: String,
    },
    Out {
        stream: String,
        off: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        b64: Option<String>,
    },
    Dropped {
        bytes: u64,
    },
    Exit {
        code: Option<i32>,
        signal: Option<i32>,
        reason: String,
        elapsed_ms: u64,
    },
    Error {
        code: String,
        message: String,
    },
}

impl Event {
    // utf-8 output travels as text, anything else as base64
    pub fn out(stream: &str, off: u64, data: &[u8]) -> Self {
        match std::str::from_utf8(data) {
            Ok(s) => Self::Out {
                stream: stream.to_owned(),
                off,
                text: Some(s.to_owned()),
                b64: None,
            },
            Err(_) => Self::Out {
                stream: stream.to_owned(),
                off,
                text: None,
                b64: Some(STANDARD.encode(data)),
            },
        }
    }

    pub fn error(code: &str, message: impl Into<String>) -> Self {
        Self::Error {
            code: code.to_owned(),
            message: message.into(),
        }
    }

    pub fn line(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

// the bytes of an out event
pub fn out_bytes(text: Option<&str>, b64: Option<&str>) -> Vec<u8> {
    match (text, b64) {
        (Some(t), _) => t.as_bytes().to_vec(),
        (None, Some(b)) => STANDARD.decode(b).unwrap_or_default(),
        (None, None) => Vec::new(),
    }
}

pub fn stream_word(s: crate::proto::peer::Stream) -> &'static str {
    use crate::proto::peer::Stream;
    match s {
        Stream::Out => "out",
        Stream::Err => "err",
        Stream::Pty => "pty",
    }
}

pub fn reason_word(r: crate::proto::peer::ExitReason) -> &'static str {
    use crate::proto::peer::ExitReason as R;
    match r {
        R::Normal => "normal",
        R::Killed => "killed",
        R::Wall => "wall",
        R::Cpu => "cpu",
        R::Mem => "mem",
        R::NodeQuit => "node-quit",
        R::SpawnFailed => "spawn-failed",
        R::CallerRevoked => "caller-revoked",
    }
}

pub fn exit_event(x: &crate::proto::peer::ExitInfo) -> Event {
    Event::Exit {
        code: x.code,
        signal: x.signal,
        reason: reason_word(x.reason).to_owned(),
        elapsed_ms: x.ended_ms.saturating_sub(x.started_ms),
    }
}

// proj itself failed, not the command: ssh's convention
pub const EXIT_PROJ: u8 = 255;

// what `exec` and `jobs wait` exit with: the remote code, 128 + a signal, 127 when the program never started
pub fn exit_code(code: Option<i32>, signal: Option<i32>, reason: &str) -> u8 {
    if let Some(s) = signal {
        return u8::try_from(128 + i64::from(s.clamp(0, 127))).unwrap_or(EXIT_PROJ);
    }
    match code {
        Some(c) if (0..=255).contains(&c) => c as u8,
        Some(c) => match (c & 0xff) as u8 {
            0 => 1,
            t => t,
        },
        None if reason == "spawn-failed" => 127,
        None => EXIT_PROJ,
    }
}

// the exit code of a command other than `exec` or `jobs wait` for an error code
pub fn error_exit(code: &str) -> u8 {
    match code {
        "denied" | "viewer" | "plan" => crate::cli::EXIT_AUTH,
        "offline" | "approval" => crate::cli::EXIT_NOT_RUNNING,
        "not_found" => crate::cli::EXIT_NO_MATCH,
        "usage" | "ambiguous" => crate::cli::EXIT_USAGE,
        "unsupported" => crate::cli::EXIT_ENV,
        _ => crate::cli::EXIT_FAIL,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Esc {
    Text,
    Escape,
    Inter,
    Csi,
    // osc, dcs, sos, pm and apc run to a string terminator
    Str,
    StrEscape,
}

// strips escape sequences and control characters from a target's output, across chunk boundaries;
// newlines and tabs stay, carriage returns go so nothing overwrites what was printed
pub struct Sanitizer {
    state: Esc,
    // the start of a utf-8 character the next chunk finishes
    partial: Vec<u8>,
}

impl Default for Sanitizer {
    fn default() -> Self {
        Self::new()
    }
}

impl Sanitizer {
    pub fn new() -> Self {
        Self {
            state: Esc::Text,
            partial: Vec::new(),
        }
    }

    pub fn push(&mut self, data: &[u8]) -> String {
        let mut text = std::mem::take(&mut self.partial);
        for &b in data {
            self.state = match self.state {
                Esc::Text if b == 0x1b => Esc::Escape,
                Esc::Text => {
                    text.push(b);
                    Esc::Text
                }
                Esc::Escape => match b {
                    b'[' => Esc::Csi,
                    b']' | b'P' | b'X' | b'^' | b'_' => Esc::Str,
                    0x20..=0x2f => Esc::Inter,
                    0x1b => Esc::Escape,
                    _ => Esc::Text,
                },
                Esc::Inter => match b {
                    0x20..=0x2f => Esc::Inter,
                    _ => Esc::Text,
                },
                Esc::Csi => match b {
                    0x40..=0x7e => Esc::Text,
                    0x1b => Esc::Escape,
                    _ => Esc::Csi,
                },
                Esc::Str => match b {
                    0x07 => Esc::Text,
                    0x1b => Esc::StrEscape,
                    _ => Esc::Str,
                },
                Esc::StrEscape => match b {
                    b'\\' => Esc::Text,
                    0x1b => Esc::StrEscape,
                    _ => Esc::Str,
                },
            };
        }
        let mut out = String::with_capacity(text.len());
        let mut rest: &[u8] = &text;
        loop {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    keep(&mut out, s);
                    break;
                }
                Err(e) => {
                    let (good, bad) = rest.split_at(e.valid_up_to());
                    keep(&mut out, std::str::from_utf8(good).unwrap_or_default());
                    match e.error_len() {
                        Some(n) => {
                            out.push('\u{fffd}');
                            rest = &bad[n..];
                        }
                        None => {
                            self.partial = bad.to_vec();
                            break;
                        }
                    }
                }
            }
        }
        out
    }
}

fn keep(out: &mut String, s: &str) {
    out.extend(
        s.chars()
            .filter(|&c| c == '\n' || c == '\t' || !is_hidden_char(c)),
    );
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LiveProject {
    pub id: String,
    pub name: Option<String>,
    pub mode: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ExecView {
    // the target's own exec mode from its beacon; null without one
    pub mode: Option<String>,
    // advisory: the target takes exec requests and this machine is not a viewer; the target decides
    pub you: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct NodeRow {
    pub machine_id: String,
    pub name: String,
    pub fpr: String,
    #[serde(rename = "self")]
    pub this: bool,
    pub role: String,
    pub os: String,
    pub arch: String,
    pub cpus: Option<u32>,
    pub load1: Option<f64>,
    pub cpu_free: Option<f64>,
    pub mem_total: Option<u64>,
    pub mem_avail: Option<u64>,
    pub jobs_running: Option<u32>,
    pub jobs_max: Option<u32>,
    pub exec: ExecView,
    pub pty: bool,
    pub ephemeral: bool,
    pub sandbox: bool,
    pub via: String,
    pub seen_ms_ago: Option<u64>,
    pub stale: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LiveView {
    pub project: LiveProject,
    pub nodes: Vec<NodeRow>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CapsView {
    pub exec: bool,
    pub pty: bool,
    pub shared: bool,
    pub mem_limit: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct InvView {
    pub machine_id: String,
    pub name: String,
    pub fpr: String,
    pub os: String,
    pub arch: String,
    pub caps: CapsView,
    pub cpus: u32,
    pub load1: f64,
    pub cpu_free: f64,
    pub mem_total: u64,
    pub mem_avail: u64,
    pub jobs_running: u32,
    pub jobs_max: u32,
    pub exec_mode: String,
    pub version: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct JobRow {
    pub machine: String,
    pub name: String,
    pub job: String,
    pub cmd: String,
    pub label: Option<String>,
    // the fingerprint of the machine that started it
    pub caller: String,
    pub state: String,
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub reason: Option<String>,
    pub elapsed_ms: Option<u64>,
    pub created_ms: u64,
    pub pty: bool,
    pub first: u64,
    pub end: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SharedRow {
    pub id: String,
    pub name: Option<String>,
    pub size: u64,
    pub blake3: Option<String>,
    pub scope: String,
    // the publisher's fingerprint
    pub publisher: Option<String>,
    pub created: Option<u64>,
    pub expires: Option<u64>,
    pub online: bool,
}

// a machine a listing did not get an answer from; `code` is one of unpaired, offline, timeout, denied or error
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Skipped {
    pub machine: String,
    pub name: String,
    pub code: String,
    pub message: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct JobList {
    pub jobs: Vec<JobRow>,
    pub skipped: Vec<Skipped>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct FileList {
    pub files: Vec<SharedRow>,
    pub skipped: Vec<Skipped>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct UsageView {
    // where the files live: "cloud" on the proj server, "node" on the publishing machine
    pub store: String,
    pub objects: u64,
    pub bytes: u64,
    pub temp_objects: u64,
    pub retention: Option<String>,
    pub object_max: Option<u64>,
    pub objects_max: Option<u64>,
    pub writable: Option<bool>,
    pub account_used: Option<u64>,
    pub account_quota: Option<u64>,
}

pub fn json_pretty<T: Serialize>(v: &T) -> String {
    let mut s = serde_json::to_string_pretty(v).unwrap_or_else(|_| "null".into());
    s.push('\n');
    s
}

fn opt<T: ToString>(v: Option<T>) -> String {
    v.map_or_else(|| "-".to_owned(), |x| x.to_string())
}

fn ago(ms: Option<u64>) -> String {
    match ms {
        None => "-".into(),
        Some(m) if m < 1000 => "now".into(),
        Some(m) if m < 120_000 => format!("{}s", m / 1000),
        Some(m) => format!("{}m", m / 60_000),
    }
}

pub fn live(out: &Out, v: &LiveView) -> String {
    if out.json() {
        return json_pretty(v);
    }
    let mut s = format!(
        "project {} ({}, {})\n",
        clean(v.project.name.as_deref().unwrap_or(&v.project.id), 48),
        clean(&v.project.id, 40),
        v.project.mode
    );
    if v.nodes.is_empty() {
        s.push_str("no machines online\n");
        return s;
    }
    s.push_str(&format!(
        "  {:<14} {:<20} {:<16} {:<5} {:>6} {:>10} {:>7} {:<10} {}\n",
        "MACHINE", "NAME", "OS/ARCH", "CPUS", "FREE", "MEM AVAIL", "JOBS", "EXEC", "SEEN"
    ));
    for n in &v.nodes {
        let mark = if n.this { "*" } else { " " };
        let jobs = match (n.jobs_running, n.jobs_max) {
            (Some(r), Some(m)) => format!("{r}/{m}"),
            _ => "-".into(),
        };
        let seen = if n.stale {
            format!("{} stale", ago(n.seen_ms_ago))
        } else {
            ago(n.seen_ms_ago)
        };
        s.push_str(&format!(
            "{mark} {:<14} {:<20} {:<16} {:<5} {:>6} {:>10} {:>7} {:<10} {}\n",
            clean(&n.machine_id, 14),
            clean(&n.name, 20),
            clean(&format!("{}/{}", n.os, n.arch), 16),
            opt(n.cpus),
            n.cpu_free.map_or_else(|| "-".into(), |f| format!("{f:.1}")),
            n.mem_avail.map_or_else(|| "-".into(), fmt_bytes),
            jobs,
            clean(n.exec.mode.as_deref().unwrap_or("-"), 10),
            seen
        ));
    }
    s
}

pub fn inventory(out: &Out, v: &InvView) -> String {
    if out.json() {
        return json_pretty(v);
    }
    let yes = |b: bool| if b { "yes" } else { "no" };
    let rows = [
        ("machine", clean(&v.machine_id, 64)),
        ("name", clean(&v.name, 64)),
        ("fingerprint", v.fpr.clone()),
        ("os/arch", clean(&format!("{}/{}", v.os, v.arch), 40)),
        ("version", clean(&v.version, 32)),
        (
            "exec",
            format!("{} ({})", yes(v.caps.exec), clean(&v.exec_mode, 16)),
        ),
        ("pty", yes(v.caps.pty).into()),
        ("memory limit", yes(v.caps.mem_limit).into()),
        ("shared files", yes(v.caps.shared).into()),
        (
            "cpus",
            format!("{} ({:.1} free, load {:.2})", v.cpus, v.cpu_free, v.load1),
        ),
        (
            "memory",
            format!(
                "{} of {} available",
                fmt_bytes(v.mem_avail),
                fmt_bytes(v.mem_total)
            ),
        ),
        ("jobs", format!("{} of {}", v.jobs_running, v.jobs_max)),
    ];
    rows.iter().map(|(k, v)| format!("{k:<13} {v}\n")).collect()
}

pub fn jobs(out: &Out, list: &JobList) -> String {
    if out.json() {
        return json_pretty(list);
    }
    let rows = &list.jobs;
    if rows.is_empty() {
        return "no jobs\n".into();
    }
    let mut s = format!(
        "{:<26} {:<16} {:<9} {:<6} {}\n",
        "JOB", "MACHINE", "STATE", "EXIT", "COMMAND"
    );
    for r in rows {
        let exit = match (r.code, r.signal) {
            (_, Some(sig)) => format!("sig{sig}"),
            (Some(c), None) => c.to_string(),
            (None, None) => "-".into(),
        };
        s.push_str(&format!(
            "{:<26} {:<16} {:<9} {:<6} {}\n",
            format!("{}:{}", clean(&r.machine, 64), &r.job),
            clean(&r.name, 16),
            r.state,
            exit,
            clean(r.label.as_deref().unwrap_or(&r.cmd), 80)
        ));
    }
    s
}

// the files of `shared ls`, and the machines that could not be asked for theirs
pub fn shared_list(out: &Out, list: &FileList) -> String {
    if out.json() {
        return json_pretty(list);
    }
    shared(out, &list.files)
}

pub fn shared(out: &Out, rows: &[SharedRow]) -> String {
    if out.json() {
        return json_pretty(&rows);
    }
    if rows.is_empty() {
        return "no shared files\n".into();
    }
    let mut s = format!(
        "{:<12} {:<32} {:>10} {:<8} {:<16} {}\n",
        "ID", "NAME", "SIZE", "SCOPE", "PUBLISHER", "STATE"
    );
    for r in rows {
        s.push_str(&format!(
            "{:<12} {:<32} {:>10} {:<8} {:<16} {}\n",
            &r.id[..r.id.len().min(12)],
            clean(r.name.as_deref().unwrap_or("(locked)"), 32),
            fmt_bytes(r.size),
            r.scope,
            r.publisher.as_deref().unwrap_or("-"),
            if r.online { "online" } else { "offline" }
        ));
    }
    s
}

pub fn usage(out: &Out, u: &UsageView) -> String {
    if out.json() {
        return json_pretty(u);
    }
    let mut s = format!(
        "{} shared files, {} ({} temporary), stored {}\n",
        u.objects,
        fmt_bytes(u.bytes),
        u.temp_objects,
        if u.store == "cloud" {
            "on the proj server"
        } else {
            "on this machine while its session runs"
        }
    );
    if let Some(r) = &u.retention {
        s.push_str(&format!("retention {}\n", clean(r, 40)));
    }
    if let (Some(used), Some(quota)) = (u.account_used, u.account_quota) {
        s.push_str(&format!(
            "plan allowance {} of {} used\n",
            fmt_bytes(used),
            fmt_bytes(quota)
        ));
    }
    if u.writable == Some(false) {
        s.push_str("read only: the owner's plan does not allow new shared files\n");
    }
    s
}

// a path a command produced, alone on its line so scripts can take it
pub fn path_line(out: &Out, key: &str, path: &str) -> String {
    if out.json() {
        return json_pretty(&serde_json::json!({ key: path }));
    }
    format!("{path}\n")
}

// the epochs a project's key may have used between the server's and this machine's mark
fn epochs_between(server: Option<u32>, mark: u32) -> String {
    let first = server.map_or(1, |e| e + 1);
    if first >= mark {
        format!("epoch {mark}")
    } else {
        format!("epochs {first} to {mark}")
    }
}

fn epoch_word(epoch: Option<u32>) -> String {
    epoch.map_or_else(|| "no epoch".to_owned(), |e| format!("epoch {e}"))
}

// what `proj shared reset-epoch` shows before it asks
pub fn epoch_reset_plan(project: &str, mark: u32, server: Option<u32>) -> String {
    let name = clean(project, 64);
    let lost = epochs_between(server, mark);
    format!(
        "'{name}': this machine remembers shared key epoch {mark}, the server's latest is {}.\n\
         Lowering the mark lets this machine seal and rotate under the server's epoch again.\n\
         Files sealed under {lost} can no longer be opened by this machine if they were lost with the restore, and the server reuses those epoch numbers for new keys.\n\
         This is a recovery step for a person after the server lost data; scripts and agents must not run it.\n",
        epoch_word(server)
    )
}

pub fn epoch_reset_prompt() -> String {
    "Lower this machine's mark? [y/N] ".to_owned()
}

#[derive(Serialize)]
struct EpochResetDone<'a> {
    project: &'a str,
    from: u32,
    to: Option<u32>,
}

pub fn epoch_reset_done(json: bool, project: &str, from: u32, to: Option<u32>) -> String {
    if json {
        return json_pretty(&EpochResetDone { project, from, to });
    }
    let name = clean(project, 64);
    format!(
        "lowered the shared key mark of '{name}' from epoch {from} to {}\n\
         every other machine of this project that remembers a higher epoch keeps refusing to seal or rotate until `proj shared reset-epoch {name}` has been run on it too\n",
        to.map_or_else(
            || "no epoch, the server holds none".to_owned(),
            |e| format!("epoch {e}")
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_reset_texts_name_the_marks_the_lost_epochs_and_the_other_machines() {
        let plan = epoch_reset_plan("web", 5, Some(2));
        assert!(plan.contains("epoch 5"), "{plan}");
        assert!(plan.contains("latest is epoch 2"), "{plan}");
        assert!(plan.contains("epochs 3 to 5"), "{plan}");
        assert!(
            plan.contains("scripts and agents must not run it"),
            "{plan}"
        );
        assert!(epoch_reset_plan("web", 3, Some(2)).contains("under epoch 3 can"));
        let none = epoch_reset_plan("web", 2, None);
        assert!(none.contains("latest is no epoch"), "{none}");
        assert!(none.contains("epochs 1 to 2"), "{none}");
        let done = epoch_reset_done(false, "web", 5, Some(2));
        assert!(done.contains("from epoch 5 to epoch 2"), "{done}");
        assert!(done.contains("every other machine"), "{done}");
        assert!(done.contains("proj shared reset-epoch web"), "{done}");
        let json: serde_json::Value =
            serde_json::from_str(&epoch_reset_done(true, "web", 5, None)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"project": "web", "from": 5, "to": null})
        );
    }

    #[test]
    fn stream_events_have_fixed_golden_lines() {
        let job = Event::Job {
            machine: "m_1".into(),
            job: "00000000000000ff".into(),
            state: "running".into(),
        };
        assert_eq!(
            job.line(),
            r#"{"t":"job","machine":"m_1","job":"00000000000000ff","state":"running"}"#
        );
        assert_eq!(
            Event::out("out", 0, b"hi\n").line(),
            r#"{"t":"out","stream":"out","off":0,"text":"hi\n"}"#
        );
        assert_eq!(
            Event::out("err", 7, &[0xff, 0x00]).line(),
            r#"{"t":"out","stream":"err","off":7,"b64":"/wA="}"#
        );
        assert_eq!(
            Event::Dropped { bytes: 4096 }.line(),
            r#"{"t":"dropped","bytes":4096}"#
        );
        let x = crate::proto::peer::ExitInfo {
            code: None,
            signal: Some(9),
            reason: crate::proto::peer::ExitReason::Killed,
            started_ms: 1_000,
            ended_ms: 3_500,
            out_bytes: 0,
        };
        assert_eq!(
            exit_event(&x).line(),
            r#"{"t":"exit","code":null,"signal":9,"reason":"killed","elapsed_ms":2500}"#
        );
        assert_eq!(
            Event::error("offline", "target offline: gone").line(),
            r#"{"t":"error","code":"offline","message":"target offline: gone"}"#
        );
        for e in [
            job,
            Event::out("pty", 3, b"\x1b[1m"),
            Event::Dropped { bytes: 1 },
        ] {
            assert_eq!(serde_json::from_str::<Event>(&e.line()).unwrap(), e);
        }
        assert_eq!(out_bytes(None, Some("/wA=")), vec![0xff, 0]);
        assert_eq!(out_bytes(Some("é"), None), "é".as_bytes());
    }

    #[test]
    fn exit_codes_pass_the_remote_code_through_and_map_signals() {
        assert_eq!(exit_code(Some(0), None, "normal"), 0);
        assert_eq!(exit_code(Some(3), None, "normal"), 3);
        assert_eq!(exit_code(Some(255), None, "normal"), 255);
        assert_eq!(exit_code(None, Some(9), "killed"), 137);
        assert_eq!(exit_code(None, Some(15), "wall"), 143);
        assert_eq!(exit_code(Some(1), Some(2), "killed"), 130, "a signal wins");
        assert_eq!(
            exit_code(Some(256), None, "normal"),
            1,
            "a wrapped zero is still a failure"
        );
        assert_eq!(exit_code(Some(-1073741819), None, "normal"), 5);
        assert_eq!(exit_code(None, None, "spawn-failed"), 127);
        assert_eq!(exit_code(None, None, "node-quit"), EXIT_PROJ);
        assert_eq!(error_exit("denied"), 4);
        assert_eq!(error_exit("viewer"), 4);
        assert_eq!(error_exit("plan"), 4);
        assert_eq!(error_exit("offline"), 5);
        assert_eq!(error_exit("approval"), 5);
        assert_eq!(error_exit("not_found"), 6);
        assert_eq!(error_exit("ambiguous"), 2);
        assert_eq!(error_exit("protocol"), 1);
    }

    #[test]
    fn terminal_output_loses_escapes_and_controls_even_across_chunks() {
        let mut s = Sanitizer::new();
        assert_eq!(s.push(b"\x1b[31mred\x1b[0m plain\r\n"), "red plain\n");
        assert_eq!(s.push(b"title\x1b]0;evil\x07 done\n"), "title done\n");
        assert_eq!(
            s.push(b"a\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\b\n"),
            "alinkb\n"
        );
        assert_eq!(s.push(b"x\x1b(By\x08\x07\tz"), "xy\tz");
        assert_eq!(s.push(b"\x1b["), "");
        assert_eq!(s.push(b"2J\x1b"), "");
        assert_eq!(s.push(b"[Hok"), "ok");
        let e = "é".as_bytes();
        assert_eq!(s.push(&e[..1]), "");
        assert_eq!(s.push(&e[1..]), "é");
        assert_eq!(s.push("\u{202e}rtl\u{85}".as_bytes()), "rtl");
        assert_eq!(s.push(b"\xff!"), "\u{fffd}!");
        assert_eq!(s.push(b"\x1bPq#0;2;0;0;0\x1b\\after"), "after");
    }

    fn node(this: bool) -> NodeRow {
        NodeRow {
            machine_id: "m_a".into(),
            name: "laptop".into(),
            fpr: "abcd1234abcd1234".into(),
            this,
            role: "editor".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            cpus: Some(8),
            load1: Some(0.5),
            cpu_free: Some(7.5),
            mem_total: Some(16 << 30),
            mem_avail: Some(8 << 30),
            jobs_running: Some(1),
            jobs_max: Some(4),
            exec: ExecView {
                mode: Some("allow-list".into()),
                you: !this,
            },
            pty: true,
            ephemeral: false,
            sandbox: false,
            via: "server".into(),
            seen_ms_ago: Some(1500),
            stale: false,
        }
    }

    #[test]
    fn machines_live_json_has_the_documented_fields_in_order() {
        let v = LiveView {
            project: LiveProject {
                id: "p_1".into(),
                name: Some("web".into()),
                mode: "relay".into(),
            },
            nodes: vec![node(false)],
        };
        let text = live(&Out::plain(true), &v);
        let compact: String =
            serde_json::to_string(&serde_json::from_str::<LiveView>(&text).unwrap()).unwrap();
        assert_eq!(
            compact,
            concat!(
                r#"{"project":{"id":"p_1","name":"web","mode":"relay"},"nodes":[{"machine_id":"m_a","name":"laptop","#,
                r#""fpr":"abcd1234abcd1234","self":false,"role":"editor","os":"linux","arch":"x86_64","cpus":8,"#,
                r#""load1":0.5,"cpu_free":7.5,"mem_total":17179869184,"mem_avail":8589934592,"jobs_running":1,"#,
                r#""jobs_max":4,"exec":{"mode":"allow-list","you":true},"pty":true,"ephemeral":false,"sandbox":false,"#,
                r#""via":"server","seen_ms_ago":1500,"stale":false}]}"#
            )
        );
        let plain = live(&Out::plain(false), &v);
        assert!(plain.starts_with("project web (p_1, relay)\n"), "{plain}");
        assert!(plain.contains("  m_a "), "{plain}");
        let me = LiveView {
            nodes: vec![node(true)],
            ..v
        };
        assert!(live(&Out::plain(false), &me).contains("\n* m_a"));
    }

    #[test]
    fn shared_ls_has_the_documented_json_object_and_a_plain_table() {
        let rows = vec![
            SharedRow {
                id: "00112233445566778899aabbccddeeff".into(),
                name: Some("notes.txt".into()),
                size: 2048,
                blake3: Some("ab".repeat(32)),
                scope: "temp".into(),
                publisher: Some("abcd1234abcd1234".into()),
                created: Some(1_700_000_000),
                expires: None,
                online: true,
            },
            SharedRow {
                id: "ffeeddccbbaa99887766554433221100".into(),
                name: None,
                size: 10,
                blake3: None,
                scope: "project".into(),
                publisher: None,
                created: None,
                expires: Some(1_800_000_000),
                online: false,
            },
        ];
        let list = FileList {
            files: rows.clone(),
            skipped: vec![Skipped {
                machine: "m_far".into(),
                name: "desk".into(),
                code: "timeout".into(),
                message: "no answer within 8 s".into(),
            }],
        };
        let text = shared_list(&Out::plain(true), &list);
        let back: FileList = serde_json::from_str(&text).unwrap();
        assert_eq!(back, list);
        let top: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&text).unwrap();
        assert_eq!(top.keys().collect::<Vec<_>>(), ["files", "skipped"]);
        assert!(text.find("\"files\"").unwrap() < text.find("\"skipped\"").unwrap());
        let skipped = &top["skipped"][0];
        assert_eq!(
            skipped.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["code", "machine", "message", "name"]
        );
        let (m, n, c, why) = (
            text.find("\"machine\"").unwrap(),
            text.find("\"name\": \"desk\"").unwrap(),
            text.find("\"code\"").unwrap(),
            text.find("\"message\"").unwrap(),
        );
        assert!(m < n && n < c && c < why, "{text}");
        let keys: Vec<String> = top["files"][0]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let mut want = vec![
            "id",
            "name",
            "size",
            "blake3",
            "scope",
            "publisher",
            "created",
            "expires",
            "online",
        ];
        want.sort_unstable();
        assert_eq!(keys, want);
        assert!(text.find("\"id\"").unwrap() < text.find("\"online\"").unwrap());
        let plain = shared(&Out::plain(false), &rows);
        let l: Vec<&str> = plain.lines().collect();
        assert!(l[0].starts_with("ID "));
        assert!(l[1].starts_with("001122334455 notes.txt"), "{plain}");
        assert!(l[1].ends_with("online"));
        assert!(l[2].contains("(locked)") && l[2].ends_with("offline"));
        assert_eq!(shared_list(&Out::plain(false), &list), plain);
        assert_eq!(shared(&Out::plain(false), &[]), "no shared files\n");
        assert_eq!(shared(&Out::plain(true), &[]), "[]\n");
        let empty = FileList::default();
        assert_eq!(
            shared_list(&Out::plain(true), &empty),
            "{\n  \"files\": [],\n  \"skipped\": []\n}\n"
        );
        assert_eq!(shared_list(&Out::plain(false), &empty), "no shared files\n");
    }

    #[test]
    fn job_rows_print_a_reference_that_jobs_commands_take() {
        let r = JobRow {
            machine: "m_abcdef123".into(),
            name: "box".into(),
            job: "0123456789abcdef".into(),
            cmd: "[\"echo\",\"hi\"]".into(),
            label: None,
            caller: "abcd".into(),
            state: "exited".into(),
            code: Some(0),
            signal: None,
            reason: Some("normal".into()),
            elapsed_ms: Some(5),
            created_ms: 1,
            pty: false,
            first: 0,
            end: 3,
        };
        let list = JobList {
            jobs: vec![r],
            skipped: vec![Skipped {
                machine: "m_far".into(),
                name: "desk".into(),
                code: "unpaired".into(),
                message: "not paired".into(),
            }],
        };
        let t = jobs(&Out::plain(false), &list);
        assert!(
            t.lines()
                .nth(1)
                .unwrap()
                .starts_with("m_abcdef123:0123456789abcdef "),
            "{t}"
        );
        let text = jobs(&Out::plain(true), &list);
        assert_eq!(serde_json::from_str::<JobList>(&text).unwrap(), list);
        assert!(text.find("\"jobs\"").unwrap() < text.find("\"skipped\"").unwrap());
        assert_eq!(jobs(&Out::plain(false), &JobList::default()), "no jobs\n");
    }
}
