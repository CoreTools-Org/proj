// the cli side of `proj exec`, `proj jobs`, `proj shared` and `proj machines live|show`: find the project, ask its
// session over the control socket (or the proj server for cloud shared files without one) and print the answer
use super::{OpErr, cloud as cl, ops::sig_of, policy as edit};
use crate::cli::{
    Coded, EXIT_AUTH, EXIT_FAIL, EXIT_NOT_RUNNING, EXIT_OK, EXIT_USAGE, ExecRun, JobsCmd,
    PolicyCmd, SharedCmd, api_coded,
};
use crate::cloud::{
    self as cloudmod,
    shared::{Keeper, Shared},
};
use crate::config::Dirs;
use crate::crypto::{
    approvals::{Approvals, key_selected},
    trust::{Identity, PeerKey},
};
use crate::ctl::{self, JsonCall, Line};
use crate::exec::{
    audit::{self, Audit},
    pattern::ResolvedProgram,
    policy::{self, Decision, Mode, PolicyError, PolicyStore},
};
use crate::output::{
    Out,
    remote::{
        self as view, EXIT_PROJ, Event, FileList, InvView, JobList, LiveView, Sanitizer, SharedRow,
        UsageView, error_exit, exit_code, out_bytes,
    },
};
use crate::project_ctx::{self, ProjectCtx};
use crate::proto::{Name, peer::Scope};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
};

// `proj jobs wait` when its --timeout passed before the job ended, as timeout(1) does
pub const EXIT_TIMEOUT: u8 = 124;
const INPUT_CHUNK: usize = 48 << 10;

fn coded(code: u8, msg: impl Into<String>) -> Coded {
    Coded {
        code,
        msg: msg.into(),
        tag: None,
    }
}

// a session's own error code, carried into the `--json` error object
fn session_coded(code: &str, message: impl Into<String>) -> Coded {
    let retryable = matches!(code, "offline" | "timeout" | "busy");
    coded(error_exit(code), message).tagged(code, retryable)
}

fn op_coded(e: OpErr) -> Coded {
    session_coded(e.code, e.message)
}

fn context(project: Option<&str>) -> Result<(Dirs, ProjectCtx), Coded> {
    let dirs = Dirs::discover().map_err(|e| {
        coded(
            crate::cli::EXIT_ENV,
            format!("cannot locate the proj directories: {e}"),
        )
    })?;
    let cwd = env::current_dir()
        .map_err(|e| coded(crate::cli::EXIT_ENV, format!("current directory: {e}")))?;
    let ctx = project_ctx::detect(&dirs, &cwd, project).map_err(op_coded)?;
    Ok((dirs, ctx))
}

fn open(ctx: &ProjectCtx, req: &Value) -> Result<JsonCall, Coded> {
    let s = ctx.need_session().map_err(op_coded)?;
    ctl::call(&s.socket, req).map_err(|e| {
        coded(
            EXIT_NOT_RUNNING,
            format!(
                "the proj session at {} did not answer: {e}",
                s.root.display()
            ),
        )
    })
}

// the result of a one-shot op; notes go to stderr as warnings
fn result(out: &Out, mut call: JsonCall) -> Result<Value, Coded> {
    let mut data = None;
    loop {
        let line = call
            .next_line()
            .map_err(|e| coded(EXIT_NOT_RUNNING, format!("the proj session: {e}")))?;
        let Some(l) = line else { break };
        match l.kind() {
            "result" => data = Some(l.value["data"].clone()),
            "note" => out.warn(l.value["message"].as_str().unwrap_or("")),
            "error" => return Err(event_coded(&l.value)),
            _ => {}
        }
    }
    data.ok_or_else(|| coded(EXIT_FAIL, "the proj session sent no result"))
}

fn event_coded(v: &Value) -> Coded {
    let code = v["code"].as_str().unwrap_or("protocol");
    session_coded(
        code,
        v["message"].as_str().unwrap_or("proj failed").to_owned(),
    )
}

fn decode<T: for<'de> Deserialize<'de>>(v: Value) -> Result<T, Coded> {
    serde_json::from_value(v).map_err(|e| {
        coded(
            EXIT_FAIL,
            format!("the proj session sent an unexpected answer: {e}"),
        )
    })
}

// a machine that is not online is no warning: a script reads it from the skipped list of --json
fn warn_skipped(out: &Out, data: &Value) {
    for s in data["skipped"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["code"] != "offline")
    {
        out.warn(&format!(
            "machine {} was not asked: {}",
            crate::tui::view::clean(s["machine"].as_str().unwrap_or("?"), 40),
            crate::tui::view::clean(s["message"].as_str().unwrap_or(""), 200)
        ));
    }
}

pub fn machines_live(out: &Out, project: Option<&str>) -> Result<u8, Coded> {
    let (_, ctx) = context(project)?;
    let v: LiveView = decode(result(out, open(&ctx, &json!({"op": "machines.live"}))?)?)?;
    out.block(&view::live(out, &v));
    Ok(EXIT_OK)
}

pub fn machines_show(out: &Out, project: Option<&str>, m: &str) -> Result<u8, Coded> {
    let (_, ctx) = context(project)?;
    let v: InvView = decode(result(
        out,
        open(&ctx, &json!({"op": "machines.show", "on": m}))?,
    )?)?;
    out.block(&view::inventory(out, &v));
    Ok(EXIT_OK)
}

fn secs(flag: &str, d: &str) -> Result<u32, String> {
    let d = policy::parse_duration(d).map_err(|e| format!("{flag}: {e}"))?;
    u32::try_from(d.as_secs()).map_err(|_| format!("{flag}: too long"))
}

// the json request of `proj exec`; usage errors come back as text
pub fn spawn_request(
    a: &ExecRun,
    rel_cwd: Option<String>,
    pty: Option<(u16, u16)>,
) -> Result<Value, String> {
    let on = a.on.as_deref().ok_or("--on M or --on auto is required")?;
    if on != "auto" && (a.os.is_some() || a.arch.is_some() || a.include_self) {
        return Err("--os, --arch and --include-self only apply with --on auto".into());
    }
    let mut env_pairs = Vec::new();
    for kv in &a.env {
        let (k, v) = kv
            .split_once('=')
            .filter(|(k, _)| !k.is_empty())
            .ok_or_else(|| format!("--env {kv}: expected NAME=VALUE"))?;
        env_pairs.push(json!([k, v]));
    }
    let mut req = json!({
        "op": "exec.spawn",
        "on": on,
        "include_self": a.include_self,
        "detach": a.detach,
        "stdin": a.interactive,
        "env": env_pairs,
    });
    let m = req.as_object_mut().expect("an object");
    match (&a.shell, a.argv.is_empty()) {
        (Some(s), true) => m.insert("shell".into(), json!(s)),
        (None, false) => m.insert("argv".into(), json!(a.argv)),
        _ => return Err("give the command after `--`, or one --shell string".into()),
    };
    let opt = |m: &mut serde_json::Map<String, Value>, k: &str, v: Option<Value>| {
        if let Some(v) = v {
            m.insert(k.into(), v);
        }
    };
    opt(m, "os", a.os.as_ref().map(|s| json!(s)));
    opt(m, "arch", a.arch.as_ref().map(|s| json!(s)));
    opt(m, "cwd", a.cwd.clone().or(rel_cwd).map(|s| json!(s)));
    opt(m, "label", a.label.as_ref().map(|s| json!(s)));
    opt(
        m,
        "wall_s",
        a.timeout
            .as_deref()
            .map(|d| secs("--timeout", d))
            .transpose()?
            .map(|v| json!(v)),
    );
    opt(
        m,
        "cpu_s",
        a.cpu
            .as_deref()
            .map(|d| secs("--cpu", d))
            .transpose()?
            .map(|v| json!(v)),
    );
    opt(
        m,
        "mem",
        a.mem
            .as_deref()
            .map(|s| policy::parse_size(s).map_err(|e| format!("--mem: {e}")))
            .transpose()?
            .map(|v| json!(v)),
    );
    opt(m, "pty", pty.map(|(r, c)| json!([r, c])));
    Ok(req)
}

fn term_size() -> (u16, u16) {
    match ratatui::crossterm::terminal::size() {
        Ok((cols, rows)) if cols > 0 && rows > 0 => (rows, cols),
        _ => (24, 80),
    }
}

// the local terminal in raw mode while a pty job is attached, restored on drop
struct Raw(bool);

impl Raw {
    fn on(want: bool) -> Self {
        Self(want && ratatui::crossterm::terminal::enable_raw_mode().is_ok())
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        if self.0 {
            let _ = ratatui::crossterm::terminal::disable_raw_mode();
        }
    }
}

// stdin goes to the job as input lines, then eof; the thread ends with stdin
fn forward_stdin(s: ctl::JsonSender) {
    let _ = thread::Builder::new()
        .name("proj-stdin".into())
        .spawn(move || {
            let mut buf = vec![0u8; INPUT_CHUNK];
            let mut stdin = io::stdin().lock();
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if s.send(&json!({"input": STANDARD.encode(&buf[..n])}))
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            }
            let _ = s.send(&json!({"eof": true}));
            s.close();
        });
}

// prints a stream of job events; in json mode the lines go out as the session sent them
struct Printer {
    json: bool,
    strip: bool,
    out: Sanitizer,
    err: Sanitizer,
}

#[derive(Debug)]
enum Seen {
    Job(String, String),
    Exit(u8),
    Error(Coded),
    Other,
}

impl Printer {
    fn new(json: bool, raw: bool) -> Self {
        Self {
            json,
            strip: !raw && io::stdout().is_terminal(),
            out: Sanitizer::new(),
            err: Sanitizer::new(),
        }
    }

    fn show(&mut self, l: &Line) -> Seen {
        let ev: Option<Event> = serde_json::from_value(l.value.clone()).ok();
        if self.json && ev.is_some() {
            let mut o = io::stdout().lock();
            let _ = writeln!(o, "{}", l.raw);
            let _ = o.flush();
        }
        match ev {
            Some(Event::Job { machine, job, .. }) => Seen::Job(machine, job),
            Some(Event::Out {
                stream, text, b64, ..
            }) => {
                if !self.json {
                    let data = out_bytes(text.as_deref(), b64.as_deref());
                    self.write(stream == "err", &data);
                }
                Seen::Other
            }
            Some(Event::Dropped { bytes }) => {
                if !self.json {
                    eprintln!(
                        "proj: {bytes} bytes of output were dropped before they could be read"
                    );
                }
                Seen::Other
            }
            Some(Event::Exit {
                code,
                signal,
                reason,
                ..
            }) => Seen::Exit(exit_code(code, signal, &reason)),
            Some(Event::Error { code, message }) => Seen::Error(session_coded(&code, message)),
            None => {
                if l.kind() == "note" && !self.json {
                    eprintln!(
                        "proj: {}",
                        crate::output::style::safe_text(l.value["message"].as_str().unwrap_or(""))
                    );
                }
                Seen::Other
            }
        }
    }

    fn write(&mut self, err: bool, data: &[u8]) {
        let (san, mut w): (&mut Sanitizer, Box<dyn Write>) = if err {
            (&mut self.err, Box::new(io::stderr().lock()))
        } else {
            (&mut self.out, Box::new(io::stdout().lock()))
        };
        let _ = if self.strip {
            w.write_all(san.push(data).as_bytes())
        } else {
            w.write_all(data)
        };
        let _ = w.flush();
    }
}

// a proj-side failure of a command whose exit code is the remote one: 255, and an error event with --json
fn proj_failed(out: &Out, e: &Coded, code: &str) -> u8 {
    if out.json() {
        println!("{}", Event::error(code, e.msg.clone()).line());
    } else {
        out.error(&e.msg);
    }
    EXIT_PROJ
}

fn error_word(c: &Coded) -> &'static str {
    match c.code {
        EXIT_AUTH => "denied",
        EXIT_NOT_RUNNING => "offline",
        crate::cli::EXIT_NO_MATCH => "not_found",
        EXIT_USAGE => "usage",
        _ => "protocol",
    }
}

// `proj exec`: attached, the remote exit code; detached, the job reference on stdout; proj failures 255
pub fn exec(out: &Out, a: &ExecRun) -> u8 {
    let ctx = match context(a.project.as_deref()) {
        Ok((_, c)) => c,
        Err(e) => return proj_failed(out, &e, error_word(&e)),
    };
    let pty = a.pty.then(term_size);
    let req = match spawn_request(a, ctx.rel_cwd(), pty) {
        Ok(r) => r,
        Err(m) => return proj_failed(out, &coded(EXIT_USAGE, m), "usage"),
    };
    let mut call = match open(&ctx, &req) {
        Ok(c) => c,
        Err(e) => return proj_failed(out, &e, "offline"),
    };
    let _raw = Raw::on(a.pty && a.interactive && io::stdin().is_terminal() && !out.json());
    if a.interactive {
        forward_stdin(call.sender());
    } else {
        call.sender().close();
    }
    let mut p = Printer::new(out.json(), a.raw);
    let mut code = None;
    loop {
        match call.next_line() {
            Ok(Some(l)) => match p.show(&l) {
                Seen::Job(machine, job) if a.detach => {
                    if !out.json() {
                        println!("{machine}:{job}");
                    }
                    code = Some(EXIT_OK);
                }
                Seen::Exit(c) => code = Some(c),
                Seen::Error(e) => {
                    if !out.json() {
                        out.error(&e.msg);
                    }
                    return EXIT_PROJ;
                }
                _ => {}
            },
            Ok(None) => break,
            Err(e) => {
                let c = coded(EXIT_NOT_RUNNING, format!("the proj session: {e}"));
                return proj_failed(out, &c, "offline");
            }
        }
    }
    code.unwrap_or_else(|| {
        proj_failed(
            out,
            &coded(EXIT_FAIL, "the job stream ended without an exit"),
            "protocol",
        )
    })
}

// a stream of job events whose exit code is proj's own: 0, or the error's
fn stream(out: &Out, mut call: JsonCall, raw: bool) -> Result<u8, Coded> {
    let mut p = Printer::new(out.json(), raw);
    loop {
        match call.next_line() {
            Ok(Some(l)) => {
                if let Seen::Error(e) = p.show(&l) {
                    if out.json() {
                        return Ok(e.code);
                    }
                    return Err(e);
                }
            }
            Ok(None) => return Ok(EXIT_OK),
            Err(e) => return Err(coded(EXIT_NOT_RUNNING, format!("the proj session: {e}"))),
        }
    }
}

pub fn jobs(
    out: &Out,
    project: Option<&str>,
    on: Option<&str>,
    all: bool,
    cmd: Option<&JobsCmd>,
) -> Result<u8, Coded> {
    let (_, ctx) = context(project)?;
    let Some(cmd) = cmd else {
        let mut req = json!({"op": "jobs.list", "all": all});
        if let Some(m) = on {
            req["on"] = json!(m);
        }
        let data = result(out, open(&ctx, &req)?)?;
        warn_skipped(out, &data);
        let list: JobList = decode(data)?;
        out.block(&view::jobs(out, &list));
        return Ok(EXIT_OK);
    };
    match cmd {
        JobsCmd::Logs {
            job,
            follow,
            from,
            tail,
            raw,
        } => {
            let mut req = json!({"op": "jobs.logs", "job": job, "follow": follow});
            if let Some(f) = from {
                req["from"] = json!(f);
            }
            if let Some(t) = tail {
                req["tail"] = json!(t);
            }
            let call = open(&ctx, &req)?;
            call.sender().close();
            stream(out, call, *raw)
        }
        JobsCmd::Attach { job, raw } => {
            let call = open(&ctx, &json!({"op": "jobs.attach", "job": job}))?;
            call.sender().close();
            stream(out, call, *raw)
        }
        JobsCmd::Input { job, eof } => {
            let call = open(&ctx, &json!({"op": "jobs.input", "job": job, "eof": eof}))?;
            let s = call.sender();
            let mut buf = vec![0u8; INPUT_CHUNK];
            let mut stdin = io::stdin().lock();
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => s
                        .send(&json!({"input": STANDARD.encode(&buf[..n])}))
                        .map_err(|e| coded(EXIT_NOT_RUNNING, format!("the proj session: {e}")))?,
                    Err(e) => return Err(coded(EXIT_FAIL, format!("stdin: {e}"))),
                }
            }
            s.close();
            let v = result(out, call)?;
            if out.json() {
                out.block(&view::json_pretty(&v));
            } else {
                out.note(&format!(
                    "sent {} bytes to {}:{}{}",
                    v["bytes"],
                    v["machine"].as_str().unwrap_or(""),
                    v["job"].as_str().unwrap_or(""),
                    if *eof { " and closed its input" } else { "" }
                ));
            }
            Ok(EXIT_OK)
        }
        JobsCmd::Signal { job, sig } => {
            if sig_of(sig).is_none() {
                return Err(coded(
                    EXIT_USAGE,
                    format!("unknown signal '{sig}' (INT, TERM, KILL, HUP, QUIT, USR1, USR2)"),
                ));
            }
            let v = result(
                out,
                open(
                    &ctx,
                    &json!({"op": "jobs.signal", "job": job, "signal": sig}),
                )?,
            )?;
            one_line(out, &v, "sent")
        }
        JobsCmd::Forget { job } => {
            let v = result(out, open(&ctx, &json!({"op": "jobs.forget", "job": job}))?)?;
            one_line(out, &v, "forgot")
        }
        JobsCmd::Kill { job } => {
            let call = open(&ctx, &json!({"op": "jobs.kill", "job": job}))?;
            call.sender().close();
            stream(out, call, false)
        }
        JobsCmd::Wait { job, timeout } => Ok(wait(out, &ctx, job, timeout.as_deref())),
    }
}

fn one_line(out: &Out, v: &Value, verb: &str) -> Result<u8, Coded> {
    if out.json() {
        out.block(&view::json_pretty(v));
    } else {
        let sig = v["signal"]
            .as_str()
            .map(|s| format!(" {s} to"))
            .unwrap_or_default();
        out.block(&format!(
            "{verb}{sig} {}:{}\n",
            v["machine"].as_str().unwrap_or(""),
            v["job"].as_str().unwrap_or("")
        ));
    }
    Ok(EXIT_OK)
}

// `proj jobs wait`: the job's exit code, 124 when the timeout passed first, 255 when proj failed
fn wait(out: &Out, ctx: &ProjectCtx, job: &str, timeout: Option<&str>) -> u8 {
    let mut req = json!({"op": "jobs.wait", "job": job});
    if let Some(t) = timeout {
        match policy::parse_duration(t) {
            Ok(d) => req["timeout_ms"] = json!(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            Err(e) => {
                return proj_failed(out, &coded(EXIT_USAGE, format!("--timeout: {e}")), "usage");
            }
        }
    }
    let mut call = match open(ctx, &req) {
        Ok(c) => c,
        Err(e) => return proj_failed(out, &e, "offline"),
    };
    call.sender().close();
    let mut p = Printer::new(out.json(), false);
    loop {
        match call.next_line() {
            Ok(Some(l)) => match p.show(&l) {
                Seen::Exit(c) => return c,
                Seen::Error(e) => {
                    if !out.json() {
                        out.error(&e.msg);
                    }
                    return EXIT_PROJ;
                }
                _ if l.kind() == "result" => {
                    if out.json() {
                        println!("{}", l.raw);
                    } else {
                        out.note("the job is still running");
                    }
                    return EXIT_TIMEOUT;
                }
                _ => {}
            },
            Ok(None) => break,
            Err(e) => {
                return proj_failed(
                    out,
                    &coded(EXIT_NOT_RUNNING, format!("the proj session: {e}")),
                    "offline",
                );
            }
        }
    }
    proj_failed(
        out,
        &coded(EXIT_FAIL, "the wait ended without an exit"),
        "protocol",
    )
}

fn absolute(cwd: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

// the shared storage of a cloud project without a running session: this cli keeps the key check itself
struct Local {
    shared: Arc<Shared>,
    keeper: Keeper,
}

fn cloud_local(dirs: &Dirs, ctx: &ProjectCtx) -> Result<Local, Coded> {
    let Some(spec) = ctx.cloud_spec() else {
        return Err(op_coded(OpErr::new(
            "offline",
            "no running proj session for this project on this machine; start `proj host` or `proj join` for it first",
        )));
    };
    let acct = cloudmod::require_account(dirs).map_err(api_coded)?;
    let api = acct.api();
    let p = api.resolve_project(spec).map_err(api_coded)?;
    if p.mode != "cloud" {
        return Err(coded(
            EXIT_NOT_RUNNING,
            format!(
                "'{}' is a relay project: its shared files live on the machine that shared them, so this needs its session running here (`proj join --cloud {}` or `proj host --cloud`)",
                p.name, p.name
            ),
        ));
    }
    let identity = Identity::load(dirs.trust_dir())
        .map_err(|e| coded(crate::cli::EXIT_ENV, format!("identity key: {e}")))?;
    let approvals = Approvals::load(dirs.trust_dir())
        .map_err(|e| coded(crate::cli::EXIT_ENV, format!("approvals store: {e}")))?;
    let shared = Arc::new(Shared::new(
        Arc::new(api),
        &p.id,
        Arc::new(identity),
        Arc::new(approvals),
        dirs.state.join("shared-spool"),
    ));
    let keeper = Keeper::new(shared.clone(), Arc::new(cl::NoConsole));
    Ok(Local { shared, keeper })
}

impl Local {
    // creates, rotates or repairs the key first; `need` when this command cannot run without it
    fn ready(&mut self, out: &Out, need: bool) -> Result<&Shared, Coded> {
        let evs = self.keeper.tick().map_err(|e| op_coded(cl::err(e)))?;
        for n in cl::key_check(&evs, need).map_err(op_coded)? {
            out.warn(&n);
        }
        Ok(&self.shared)
    }
}

fn print_rows(out: &Out, rows: &[SharedRow]) {
    out.block(&view::shared(out, rows));
}

pub fn shared(out: &Out, project: Option<&str>, cmd: &SharedCmd) -> Result<u8, Coded> {
    let (dirs, ctx) = context(project)?;
    let cwd = ctx.cwd.clone();
    if ctx.session.is_none() {
        return shared_local(out, &dirs, &ctx, &cwd, cmd);
    }
    if let SharedCmd::Rm { spec } = cmd {
        refuse_foreign_rm(out, &dirs, &ctx, spec)?;
    }
    let req = match cmd {
        SharedCmd::Put {
            file,
            name,
            tmp,
            keep,
        } => {
            let path = crate::sys::paths::canonicalize(absolute(&cwd, file))
                .map_err(|e| coded(EXIT_USAGE, format!("{}: {e}", file.display())))?;
            let mut r = json!({"op": "shared.put", "path": path, "scope": if *tmp { "temp" } else { "project" }});
            if let Some(n) = name {
                r["name"] = json!(n);
            }
            if let Some(k) = keep {
                let d = policy::parse_duration(k)
                    .map_err(|e| coded(EXIT_USAGE, format!("--keep: {e}")))?;
                r["keep_s"] = json!(d.as_secs());
            }
            r
        }
        SharedCmd::Get {
            spec,
            to,
            force,
            tmp,
            downloads,
        } => {
            let mut r = json!({"op": "shared.get", "spec": spec, "force": force});
            if *tmp {
                r["tmp"] = json!(true);
            } else if *downloads {
                r["downloads"] = json!(true);
            } else {
                let dest = to
                    .as_deref()
                    .map_or_else(|| cwd.clone(), |p| absolute(&cwd, p));
                r["to"] = json!(dest);
            }
            r
        }
        SharedCmd::Ls => json!({"op": "shared.ls"}),
        SharedCmd::Rm { spec } => json!({"op": "shared.rm", "spec": spec}),
        SharedCmd::Tmp { name } => json!({"op": "shared.tmp", "hint": name}),
        SharedCmd::Usage => json!({"op": "shared.usage"}),
        SharedCmd::Clean => json!({"op": "shared.clean"}),
    };
    let data = result(out, open(&ctx, &req)?)?;
    show_shared(out, cmd, data)
}

// the row a name, id or prefix picks, the way the session picks it; none when it is not exactly one
fn picked_row<'a>(rows: &'a [SharedRow], spec: &str) -> Option<&'a SharedRow> {
    let spec = spec.trim();
    if let Some(r) = rows.iter().find(|r| r.id == spec) {
        return Some(r);
    }
    let named = |r: &&SharedRow| r.name.as_deref() == Some(spec);
    if let Some(r) = rows.iter().find(named) {
        return rows.iter().filter(named).count().eq(&1).then_some(r);
    }
    let hexy = spec.len() >= 4 && spec.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
    let mut hits = rows.iter().filter(|r| {
        !spec.is_empty()
            && (r.name.as_deref().is_some_and(|n| n.starts_with(spec))
                || (hexy && r.id.starts_with(spec)))
    });
    match (hits.next(), hits.next()) {
        (Some(r), None) => Some(r),
        _ => None,
    }
}

// a file on another machine of a relay or lan project is that machine's to remove
fn foreign_rm(
    rows: &[SharedRow],
    spec: &str,
    own: &str,
    machine: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let row = picked_row(rows, spec)?;
    let by = row.publisher.as_deref().filter(|p| *p != own)?;
    let who = machine(by).unwrap_or_else(|| format!("the machine with fingerprint {by}"));
    Some(format!(
        "only the machine that shares a file can remove it (run it on {who})"
    ))
}

fn refuse_foreign_rm(out: &Out, dirs: &Dirs, ctx: &ProjectCtx, spec: &str) -> Result<(), Coded> {
    let usage: UsageView = decode(result(out, open(ctx, &json!({"op": "shared.usage"}))?)?)?;
    if usage.store != "node" {
        return Ok(());
    }
    let data = result(out, open(ctx, &json!({"op": "shared.ls"}))?)?;
    let rows: Vec<SharedRow> = decode(data["files"].clone())?;
    let Ok(identity) = Identity::load(dirs.trust_dir()) else {
        return Ok(());
    };
    let approvals = Approvals::load(dirs.trust_dir()).ok();
    let machine = |fpr: &str| {
        let found = approvals.as_ref()?.matching(fpr);
        match found.as_slice() {
            [a] => Some(a.name.as_str().to_owned()),
            _ => None,
        }
    };
    match foreign_rm(&rows, spec, &identity.id().fpr_hex(), machine) {
        Some(msg) => Err(coded(EXIT_AUTH, msg)),
        None => Ok(()),
    }
}

fn show_shared(out: &Out, cmd: &SharedCmd, data: Value) -> Result<u8, Coded> {
    match cmd {
        SharedCmd::Put { .. } => {
            let r: SharedRow = decode(data)?;
            print_rows(out, std::slice::from_ref(&r));
        }
        SharedCmd::Ls => {
            warn_skipped(out, &data);
            let list: FileList = decode(data)?;
            out.block(&view::shared_list(out, &list));
        }
        SharedCmd::Get { .. } | SharedCmd::Tmp { .. } => {
            let p = data["path"].as_str().unwrap_or_default();
            out.block(&view::path_line(out, "path", p));
        }
        SharedCmd::Rm { .. } => {
            let r: SharedRow = decode(data)?;
            if out.json() {
                out.block(&view::json_pretty(&r));
            } else {
                out.block(&format!(
                    "removed {} ({})\n",
                    r.name.as_deref().unwrap_or(&r.id),
                    &r.id[..r.id.len().min(12)]
                ));
            }
        }
        SharedCmd::Usage => {
            let u: UsageView = decode(data)?;
            out.block(&view::usage(out, &u));
        }
        SharedCmd::Clean => {
            let rows: Vec<SharedRow> = decode(data)?;
            if out.json() {
                out.block(&view::json_pretty(&rows));
            } else {
                out.block(&format!("removed {} temporary shared files\n", rows.len()));
            }
        }
    }
    Ok(EXIT_OK)
}

fn no_tmp() -> Coded {
    coded(
        EXIT_NOT_RUNNING,
        "temporary paths are cleaned up by a running proj session, and none runs for this project here; use --to or --downloads, or start the session",
    )
}

fn shared_local(
    out: &Out,
    dirs: &Dirs,
    ctx: &ProjectCtx,
    cwd: &Path,
    cmd: &SharedCmd,
) -> Result<u8, Coded> {
    if matches!(
        cmd,
        SharedCmd::Tmp { .. } | SharedCmd::Get { tmp: true, .. }
    ) {
        return Err(no_tmp());
    }
    let mut local = cloud_local(dirs, ctx)?;
    let need = matches!(cmd, SharedCmd::Put { .. } | SharedCmd::Get { .. });
    let sh = local.ready(out, need)?;
    let data = match cmd {
        SharedCmd::Put {
            file,
            name,
            tmp,
            keep,
        } => {
            let name = name
                .as_deref()
                .map(|n| Name::new(n).map_err(|e| coded(EXIT_USAGE, format!("--name {n}: {e}"))))
                .transpose()?;
            let keep_s = keep
                .as_deref()
                .map(|k| {
                    policy::parse_duration(k)
                        .map(|d| d.as_secs())
                        .map_err(|e| coded(EXIT_USAGE, format!("--keep: {e}")))
                })
                .transpose()?;
            let scope = if *tmp { Scope::Temp } else { Scope::Project };
            let r = out
                .working("encrypting and uploading", || {
                    cl::put(sh, &absolute(cwd, file), name, scope, keep_s)
                })
                .map_err(op_coded)?;
            json!(r)
        }
        SharedCmd::Get {
            spec,
            to,
            force,
            downloads,
            ..
        } => {
            let e = cl::find(sh, spec).map_err(op_coded)?;
            let dest = if *downloads {
                cl::To::Downloads(
                    crate::peer::offers::downloads_dir()
                        .map_err(|e| coded(crate::cli::EXIT_ENV, e.to_string()))?,
                )
            } else {
                cl::To::Path(
                    to.as_deref()
                        .map_or_else(|| cwd.to_path_buf(), |p| absolute(cwd, p)),
                    *force,
                )
            };
            let p = out
                .working("downloading and decrypting", || cl::get(sh, &e, dest))
                .map_err(op_coded)?;
            json!({"path": p})
        }
        SharedCmd::Ls => json!({"files": cl::list(sh).map_err(op_coded)?, "skipped": []}),
        SharedCmd::Rm { spec } => json!(cl::rm(sh, spec).map_err(op_coded)?),
        SharedCmd::Usage => json!(cl::usage(sh).map_err(op_coded)?),
        SharedCmd::Clean => json!(cl::clean(sh).map_err(op_coded)?),
        SharedCmd::Tmp { .. } => return Err(no_tmp()),
    };
    show_shared(out, cmd, data)
}

fn policy_coded(e: PolicyError) -> Coded {
    match &e {
        PolicyError::Io { err, .. } if err.kind() == io::ErrorKind::PermissionDenied => {
            coded(EXIT_AUTH, e.to_string())
        }
        PolicyError::Io { .. } => coded(crate::cli::EXIT_ENV, e.to_string()),
        PolicyError::Parse { .. } => coded(crate::cli::EXIT_ENV, e.to_string()),
        PolicyError::Pattern { .. } | PolicyError::Invalid(_) => coded(EXIT_USAGE, e.to_string()),
    }
}

// a caller by key id, or by the name or fingerprint prefix of an approved machine or a policy entry
pub fn caller_key(
    store: &PolicyStore,
    approvals: &Approvals,
    sel: &str,
) -> Result<(PeerKey, Option<Name>), Coded> {
    let sel = sel.trim();
    if let Some(k) = PeerKey::from_b64(sel) {
        let name = approvals.matching(sel).into_iter().next().map(|a| a.name);
        return Ok((k, name));
    }
    let mut hits: Vec<(PeerKey, Option<Name>)> = approvals
        .matching(sel)
        .into_iter()
        .map(|a| (a.key, Some(a.name)))
        .collect();
    if let Ok(l) = store.load() {
        for c in l.policy.callers {
            let named = c.name.as_ref().is_some_and(|n| n.as_str() == sel);
            if (named || key_selected(&c.key, sel)) && !hits.iter().any(|(k, _)| *k == c.key) {
                hits.push((c.key, c.name));
            }
        }
    }
    match hits.len() {
        1 => Ok(hits.remove(0)),
        0 => Err(coded(
            crate::cli::EXIT_NO_MATCH,
            format!(
                "no approved machine or policy entry matches '{sel}'; give its key id (`proj trust list`)"
            ),
        )),
        _ => Err(coded(
            EXIT_USAGE,
            format!("'{sel}' matches several machines; give the key id"),
        )),
    }
}

fn mode_of(m: &str) -> Result<Mode, Coded> {
    Mode::parse(m).ok_or_else(|| {
        coded(
            EXIT_USAGE,
            format!("unknown mode '{m}' (off, ask, allow-list, allow-all)"),
        )
    })
}

fn policy_json(store: &PolicyStore) -> Result<Value, Coded> {
    let l = store.load().map_err(policy_coded)?;
    let p = &l.policy;
    let callers: Vec<Value> = p
        .callers
        .iter()
        .map(|c| {
            json!({
                "key": c.key.to_b64(),
                "fpr": c.key.fpr_hex(),
                "name": c.name.as_ref().map(Name::as_str),
                "mode": c.mode.map(Mode::word),
                "allow": c.allow.iter().map(|x| x.as_str()).collect::<Vec<_>>(),
                "deny": c.deny.iter().map(|x| x.as_str()).collect::<Vec<_>>(),
                "shell": c.shell,
            })
        })
        .collect();
    Ok(json!({
        "path": store.path(),
        "mode": p.mode.word(),
        "prompt_timeout": policy::format_duration(p.prompt_timeout),
        "allow_root": p.allow_root,
        "cwd_any": p.cwd_any,
        "limits": {
            "jobs": p.limits.jobs,
            "jobs_per_caller": p.limits.jobs_per_caller,
            "spawns_per_min": p.limits.spawns_per_min,
            "wall": policy::format_duration(p.limits.wall),
            "ring": policy::format_size(p.limits.ring),
            "cpu": p.limits.cpu.map(policy::format_duration),
            "mem": p.limits.mem.map(policy::format_size),
        },
        "env": {"pass": p.env.pass, "caller": p.env.caller},
        "callers": callers,
        "warnings": l.warnings,
    }))
}

// argv[0] through this machine's PATH, as a target resolves it
fn resolve(argv0: &str, cwd: &Path) -> ResolvedProgram {
    let found = if argv0.contains('/') || (cfg!(windows) && argv0.contains('\\')) {
        let p = absolute(cwd, Path::new(argv0));
        p.is_file().then_some(p)
    } else {
        env::var_os("PATH").and_then(|path| {
            env::split_paths(&path)
                .filter(|d| d.is_absolute())
                .find_map(|d| crate::sys::paths::executable_in(&d, argv0))
        })
    };
    match found.and_then(|f| crate::sys::paths::canonicalize(&f).ok().map(|c| (f, c))) {
        Some((f, c)) => ResolvedProgram::resolve(argv0, &f, &c, Some(cwd)),
        None => ResolvedProgram::unresolved(argv0, cfg!(windows)),
    }
}

pub fn policy_cmd(out: &Out, cmd: &PolicyCmd) -> Result<u8, Coded> {
    let dirs = Dirs::discover().map_err(|e| {
        coded(
            crate::cli::EXIT_ENV,
            format!("cannot locate the proj directories: {e}"),
        )
    })?;
    let cwd = env::current_dir()
        .map_err(|e| coded(crate::cli::EXIT_ENV, format!("current directory: {e}")))?;
    policy_in(out, &dirs, &cwd, cmd)
}

fn changed(out: &Out, text: String) -> Result<u8, Coded> {
    if out.json() {
        out.block(&view::json_pretty(&json!({"ok": true, "message": text})));
    } else {
        out.block(&format!("{text}\n"));
    }
    Ok(EXIT_OK)
}

// `proj exec policy ...` on the local exec-policy.toml; it is never changed over the wire
pub fn policy_in(out: &Out, dirs: &Dirs, cwd: &Path, cmd: &PolicyCmd) -> Result<u8, Coded> {
    let store = PolicyStore::new(&dirs.config);
    let approvals = || {
        Approvals::load(dirs.trust_dir())
            .map_err(|e| coded(crate::cli::EXIT_ENV, format!("approvals store: {e}")))
    };
    let fresh = |new: bool| if new { "added" } else { "already there" };
    match cmd {
        PolicyCmd::Show => {
            if out.json() {
                out.block(&view::json_pretty(&policy_json(&store)?));
            } else {
                let l = store.load().map_err(policy_coded)?;
                for w in &l.warnings {
                    out.warn(w);
                }
                out.block(&l.policy.render());
            }
            Ok(EXIT_OK)
        }
        PolicyCmd::Mode { mode, caller } => {
            let m = mode_of(mode)?;
            let who = caller
                .as_deref()
                .map(|c| caller_key(&store, &approvals()?, c))
                .transpose()?;
            changed(out, edit::set_mode(&store, who, m).map_err(policy_coded)?)
        }
        PolicyCmd::Allow { caller, pattern } => {
            let (k, _) = caller_key(&store, &approvals()?, caller)?;
            let new = edit::allow(&store, k, pattern).map_err(policy_coded)?;
            changed(
                out,
                format!("allow '{pattern}' for {}: {}", k.fpr_hex(), fresh(new)),
            )
        }
        PolicyCmd::Deny { caller, pattern } => {
            let (k, _) = caller_key(&store, &approvals()?, caller)?;
            let new = store.deny(k, pattern).map_err(policy_coded)?;
            changed(
                out,
                format!("deny '{pattern}' for {}: {}", k.fpr_hex(), fresh(new)),
            )
        }
        PolicyCmd::Shell { caller, string } => {
            let (k, _) = caller_key(&store, &approvals()?, caller)?;
            let new = edit::allow_shell(&store, k, string).map_err(policy_coded)?;
            changed(
                out,
                format!("shell string for {}: {}", k.fpr_hex(), fresh(new)),
            )
        }
        PolicyCmd::Rm { caller, pattern } => {
            let (k, _) = caller_key(&store, &approvals()?, caller)?;
            let on = match pattern {
                Some(p) => edit::lists_with(&store, &k, p).map_err(policy_coded)?,
                None => Vec::new(),
            };
            if !edit::remove(&store, &k, pattern.as_deref()).map_err(policy_coded)? {
                return Err(coded(
                    crate::cli::EXIT_NO_MATCH,
                    format!("nothing to remove for {}", k.fpr_hex()),
                ));
            }
            changed(
                out,
                match pattern {
                    // the text goes from every list that holds it, and the message names them when there are several
                    Some(p) if on.len() > 1 => format!(
                        "removed '{p}' for {} from the {} lists",
                        k.fpr_hex(),
                        on.iter().map(|l| l.word()).collect::<Vec<_>>().join(", ")
                    ),
                    Some(p) => format!("removed '{p}' for {}", k.fpr_hex()),
                    None => format!("removed the entry of {}", k.fpr_hex()),
                },
            )
        }
        PolicyCmd::Test { caller, argv } => {
            let (k, _) = caller_key(&store, &approvals()?, caller)?;
            let program = argv.first().map(|a| resolve(a, cwd));
            let x = store
                .test(
                    &k,
                    &policy::Cmd::Argv(argv.clone()),
                    program.as_ref(),
                    false,
                )
                .map_err(policy_coded)?;
            let (word, code) = match x.decision {
                Decision::Run { .. } => ("run", EXIT_OK),
                Decision::Ask { .. } => ("ask", EXIT_OK),
                Decision::Deny { .. } => ("deny", EXIT_AUTH),
            };
            if out.json() {
                out.block(&view::json_pretty(
                    &json!({"decision": word, "explanation": x.to_string()}),
                ));
            } else {
                out.block(&format!("{x}\n"));
            }
            Ok(code)
        }
        PolicyCmd::Init { sandbox, creator } => {
            if !sandbox {
                return Err(coded(EXIT_USAGE, "only `--sandbox` initialises a policy"));
            }
            let who = creator
                .as_deref()
                .map(|c| {
                    let k = PeerKey::from_b64(c.trim())
                        .ok_or_else(|| coded(EXIT_USAGE, format!("--creator {c}: not a key id")))?;
                    // the creator may be approved for any project here, so its name is looked up in every scope
                    let name = approvals().ok().and_then(|a| {
                        if a.denied().iter().any(|d| d.key == k) {
                            return None;
                        }
                        a.matching(&k.to_b64())
                            .into_iter()
                            .find(|ap| ap.key == k)
                            .map(|ap| ap.name)
                    });
                    Ok::<_, Coded>((k, name))
                })
                .transpose()?;
            store
                .init_sandbox(who.clone(), policy::running_as_root())
                .map_err(policy_coded)?;
            changed(
                out,
                match who {
                    Some((k, _)) => format!(
                        "exec policy: allow-all for approved editors without a prompt; creator {} named",
                        k.fpr_hex()
                    ),
                    None => "exec policy: allow-all for approved editors without a prompt".into(),
                },
            )
        }
        PolicyCmd::Audit { tail } => {
            let a = Audit::open(&audit::dir(dirs))
                .map_err(|e| coded(crate::cli::EXIT_ENV, format!("audit log: {e}")))?;
            let evs = a
                .tail(*tail)
                .map_err(|e| coded(crate::cli::EXIT_ENV, format!("audit log: {e}")))?;
            if out.json() {
                out.block(&view::json_pretty(&evs));
            } else {
                let mut s = String::new();
                for e in &evs {
                    let what = e.shell.clone().unwrap_or_else(|| e.argv.join(" "));
                    s.push_str(&format!(
                        "{} {:?} {:?} {} {} {} {}\n",
                        e.ts_ms,
                        e.kind,
                        e.side,
                        crate::tui::view::clean(&e.name, 24),
                        e.decision.as_deref().unwrap_or("-"),
                        e.reason.as_deref().unwrap_or("-"),
                        crate::tui::view::clean(&what, 120)
                    ));
                }
                out.block(&s);
            }
            Ok(EXIT_OK)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn home(tag: &str) -> (PathBuf, Dirs) {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let base = env::temp_dir().join(format!(
            "proj-policy-{tag}-{}",
            crate::crypto::trust::hex(&r)
        ));
        let dirs = Dirs::under(&base);
        crate::sys::private::create_dir(&dirs.config).unwrap();
        crate::sys::private::create_dir(&dirs.state).unwrap();
        (base, dirs)
    }

    fn run(dirs: &Dirs, cmd: PolicyCmd) -> Result<u8, Coded> {
        policy_in(&Out::plain(false), dirs, &env::temp_dir(), &cmd)
    }

    fn key(n: u8) -> String {
        PeerKey([n; 32]).to_b64()
    }

    fn policy_of(dirs: &Dirs) -> policy::Policy {
        PolicyStore::new(&dirs.config).load().unwrap().policy
    }

    #[test]
    fn policy_edits_land_in_the_local_file_and_test_explains_them() {
        let (base, dirs) = home("edit");
        assert_eq!(run(&dirs, PolicyCmd::Show).unwrap(), EXIT_OK);
        assert_eq!(policy_of(&dirs).mode, Mode::Off, "the default is off");
        let k = key(9);
        run(
            &dirs,
            PolicyCmd::Mode {
                mode: "allow-list".into(),
                caller: Some(k.clone()),
            },
        )
        .unwrap();
        run(
            &dirs,
            PolicyCmd::Allow {
                caller: k.clone(),
                pattern: "echo **".into(),
            },
        )
        .unwrap();
        run(
            &dirs,
            PolicyCmd::Deny {
                caller: k.clone(),
                pattern: "echo secret".into(),
            },
        )
        .unwrap();
        run(
            &dirs,
            PolicyCmd::Shell {
                caller: k.clone(),
                string: "make clean && make".into(),
            },
        )
        .unwrap();
        let p = policy_of(&dirs);
        let c = p.caller(&PeerKey([9; 32])).unwrap();
        assert_eq!(c.mode, Some(Mode::AllowList));
        assert_eq!(c.allow.len(), 1);
        assert_eq!(c.deny.len(), 1);
        assert_eq!(c.shell, ["make clean && make"]);
        let test = |argv: &[&str]| {
            run(
                &dirs,
                PolicyCmd::Test {
                    caller: k.clone(),
                    argv: argv.iter().map(|s| (*s).to_owned()).collect(),
                },
            )
        };
        assert_eq!(test(&["echo", "hi"]).unwrap(), EXIT_OK);
        assert_eq!(test(&["echo", "secret"]).unwrap(), EXIT_AUTH, "deny wins");
        assert_eq!(
            test(&["rm", "-rf", "/"]).unwrap(),
            EXIT_AUTH,
            "unlisted without a prompt is refused"
        );
        run(
            &dirs,
            PolicyCmd::Rm {
                caller: k.clone(),
                pattern: Some("echo secret".into()),
            },
        )
        .unwrap();
        assert_eq!(test(&["echo", "secret"]).unwrap(), EXIT_OK);
        assert_eq!(
            run(
                &dirs,
                PolicyCmd::Rm {
                    caller: k.clone(),
                    pattern: Some("never there".into())
                }
            )
            .unwrap_err()
            .code,
            crate::cli::EXIT_NO_MATCH
        );
        run(
            &dirs,
            PolicyCmd::Rm {
                caller: k.clone(),
                pattern: None,
            },
        )
        .unwrap();
        assert!(policy_of(&dirs).callers.is_empty());
        assert_eq!(
            run(
                &dirs,
                PolicyCmd::Allow {
                    caller: "laptop".into(),
                    pattern: "x".into()
                }
            )
            .unwrap_err()
            .code,
            crate::cli::EXIT_NO_MATCH,
            "an unknown name matches nothing"
        );
        assert_eq!(
            run(
                &dirs,
                PolicyCmd::Mode {
                    mode: "sometimes".into(),
                    caller: None
                }
            )
            .unwrap_err()
            .code,
            EXIT_USAGE
        );
        run(
            &dirs,
            PolicyCmd::Mode {
                mode: "ask".into(),
                caller: None,
            },
        )
        .unwrap();
        assert_eq!(policy_of(&dirs).mode, Mode::Ask);
        assert_eq!(run(&dirs, PolicyCmd::Audit { tail: 5 }).unwrap(), EXIT_OK);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn the_sandbox_init_lets_the_creator_run_without_a_prompt() {
        let (base, dirs) = home("init");
        let k = key(5);
        run(
            &dirs,
            PolicyCmd::Init {
                sandbox: true,
                creator: Some(k.clone()),
            },
        )
        .unwrap();
        let p = policy_of(&dirs);
        assert_eq!(p.mode, Mode::AllowAll);
        assert_eq!(p.allow_root, policy::running_as_root());
        assert_eq!(
            p.caller(&PeerKey([5; 32])).unwrap().mode,
            Some(Mode::AllowAll)
        );
        assert_eq!(
            run(
                &dirs,
                PolicyCmd::Init {
                    sandbox: true,
                    creator: Some("not a key".into())
                }
            )
            .unwrap_err()
            .code,
            EXIT_USAGE
        );
        assert_eq!(
            run(
                &dirs,
                PolicyCmd::Init {
                    sandbox: false,
                    creator: None
                }
            )
            .unwrap_err()
            .code,
            EXIT_USAGE
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn a_policy_file_others_can_read_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let (base, dirs) = home("perm");
        run(
            &dirs,
            PolicyCmd::Mode {
                mode: "ask".into(),
                caller: None,
            },
        )
        .unwrap();
        let f = dirs.config.join(policy::POLICY_FILE);
        fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(run(&dirs, PolicyCmd::Show).unwrap_err().code, EXIT_AUTH);
        assert_eq!(
            run(
                &dirs,
                PolicyCmd::Mode {
                    mode: "off".into(),
                    caller: None
                }
            )
            .unwrap_err()
            .code,
            EXIT_AUTH,
            "nothing is written over a refused file"
        );
        assert_eq!(
            fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o644
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_policy_test_needs_a_known_caller_and_shows_json() {
        let (base, dirs) = home("json");
        let k = key(7);
        let cmd = PolicyCmd::Test {
            caller: k.clone(),
            argv: vec!["echo".into()],
        };
        assert_eq!(
            policy_in(&Out::plain(true), &dirs, &env::temp_dir(), &cmd).unwrap(),
            EXIT_AUTH,
            "mode off refuses"
        );
        let store = PolicyStore::new(&dirs.config);
        let approvals = Approvals::load(dirs.trust_dir()).unwrap();
        assert_eq!(
            caller_key(&store, &approvals, &k).unwrap().0,
            PeerKey([7; 32])
        );
        let fpr = PeerKey([7; 32]).fpr_hex();
        assert!(
            caller_key(&store, &approvals, &fpr[..6]).is_err(),
            "a prefix needs an approval or an entry"
        );
        store.allow(PeerKey([7; 32]), "echo").unwrap();
        assert_eq!(
            caller_key(&store, &approvals, &fpr[..6]).unwrap().0,
            PeerKey([7; 32])
        );
        let v = policy_json(&store).unwrap();
        assert_eq!(v["callers"][0]["allow"], json!(["echo"]));
        assert_eq!(v["mode"], "off");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_sandbox_creator_approved_for_a_project_is_named_and_a_denied_one_is_not() {
        use crate::crypto::approvals::{Approval, Via};
        use crate::crypto::trust::Identity;
        let (base, dirs) = home("creator");
        let store = Approvals::load(dirs.trust_dir()).unwrap();
        let creator = Identity::generate().unwrap();
        store
            .in_project("proj.test", "prj_creator")
            .approve(Approval {
                key: creator.id(),
                public: creator.public.clone(),
                ceiling: crate::proto::hs::Ceiling::Editor,
                name: Name::new("laptop").unwrap(),
                added_unix: 1,
                via: Via::Sas,
            })
            .unwrap();
        let init = |k: PeerKey| PolicyCmd::Init {
            sandbox: true,
            creator: Some(k.to_b64()),
        };
        assert_eq!(run(&dirs, init(creator.id())).unwrap(), EXIT_OK);
        let v = policy_json(&PolicyStore::new(&dirs.config)).unwrap();
        assert_eq!(v["callers"][0]["name"], json!("laptop"));

        let other = Identity::generate().unwrap();
        store
            .in_project("proj.test", "prj_creator")
            .approve(Approval {
                key: other.id(),
                public: other.public.clone(),
                ceiling: crate::proto::hs::Ceiling::Editor,
                name: Name::new("denied-box").unwrap(),
                added_unix: 1,
                via: Via::Sas,
            })
            .unwrap();
        store
            .deny(&other.id(), Name::new("denied-box").unwrap(), 2)
            .unwrap();
        assert_eq!(run(&dirs, init(other.id())).unwrap(), EXIT_OK);
        let v = policy_json(&PolicyStore::new(&dirs.config)).unwrap();
        let named = v["callers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == json!("denied-box"));
        assert!(!named, "a denied key is not named");
        let _ = fs::remove_dir_all(&base);
    }

    fn row(id: &str, name: &str, publisher: &str) -> SharedRow {
        SharedRow {
            id: id.into(),
            name: Some(name.into()),
            size: 1,
            blake3: None,
            scope: "project".into(),
            publisher: Some(publisher.into()),
            created: None,
            expires: None,
            online: true,
        }
    }

    #[test]
    fn removing_another_machines_file_is_refused_before_it_is_sent() {
        let rows = [
            row("aaaa1111bbbb2222", "mine.txt", "me"),
            row("cccc3333dddd4444", "theirs.txt", "they"),
            row("eeee5555ffff6666", "theirs-too.txt", "they"),
        ];
        let name = |f: &str| (f == "they").then(|| "build-box".to_owned());
        assert_eq!(foreign_rm(&rows, "mine.txt", "me", name), None);
        assert_eq!(foreign_rm(&rows, "aaaa", "me", name), None);
        assert_eq!(foreign_rm(&rows, "missing", "me", name), None);
        let want = "only the machine that shares a file can remove it (run it on build-box)";
        for spec in ["theirs.txt", "cccc3333dddd4444", "cccc", "theirs.t"] {
            assert_eq!(foreign_rm(&rows, spec, "me", name).as_deref(), Some(want));
        }
        assert_eq!(
            foreign_rm(&rows, "theirs.txt", "me", |_| None).as_deref(),
            Some(
                "only the machine that shares a file can remove it (run it on the machine with fingerprint they)"
            )
        );
        assert_eq!(foreign_rm(&rows, "theirs", "me", name), None, "ambiguous");
    }
}
