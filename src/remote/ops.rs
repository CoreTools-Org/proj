// the json ops of a session's control socket: each runs inside the session process, on its peer node
use super::{
    OpErr, cloud as cl, io_err, job_hex,
    place::{Want, place},
};
use crate::cloud::shared::{Keeper, Shared};
use crate::crypto::{
    approvals::{Approvals, Standing},
    trust::{PeerKey, hex},
};
use crate::ctl::{Io, JsonOps, recv_or_gone};
use crate::exec::{self as ex, job as xjob};
use crate::output::remote::{
    CapsView, Event, ExecView, InvView, JobRow, LiveProject, LiveView, NodeRow, SharedRow,
    UsageView, exit_event, stream_word,
};
use crate::peer::{
    JobOut, LiveNode, Node, PeerClient, Transport, live,
    offers::{PullDest, PullSource, downloads_dir},
    services::{self, Services},
};
use crate::proto::{
    Name, RelPath,
    peer::{
        self as wire, Access, Cmd, Cwd, JobEvent, JobId, Limits, OUT_MAX, ObjId, Offer, Scope, Sig,
        SpawnReq,
    },
};
use crate::sys::lock;
use crate::tui::UiBus;
use base64::{Engine, engine::general_purpose::STANDARD};
use crossbeam_channel::{TryRecvError, bounded, never, select};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    io::{self, Read},
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

// output the target may send ahead of this reader
const CREDIT: u32 = 1 << 20;
const WAIT_STEP: Duration = Duration::from_secs(600);
const KILL_GRACE: Duration = Duration::from_secs(3);
const LOCAL_POLL: Duration = Duration::from_millis(250);
const EXIT_SETTLE: Duration = Duration::from_secs(5);

// what an op reaches: the session's node, its services and, on a cloud project, its shared key keeper
pub struct Ctx<'a> {
    pub node: &'a Node,
    pub services: &'a Arc<Services>,
    pub keeper: Option<&'a Arc<Mutex<Keeper>>>,
    pub approvals: Arc<Approvals>,
    pub project_id: &'a str,
    pub project_name: Option<String>,
    pub transport: Transport,
}

// the json side of a session's control socket; it finds its own node by the session's root or mount
pub struct SessionOps {
    bus: Arc<UiBus>,
}

impl SessionOps {
    pub fn new(bus: Arc<UiBus>) -> Self {
        Self { bus }
    }
}

impl JsonOps for SessionOps {
    fn run(&self, req: Value, io: &Io) {
        let snap = self.bus.read();
        let roots: Vec<PathBuf> = [snap.root.clone(), snap.mount.clone()]
            .into_iter()
            .flatten()
            .collect();
        let Some(h) = live::handles()
            .into_iter()
            .find(|h| roots.iter().any(|r| r == h.root()))
        else {
            io.emit(&Event::error(
                "offline",
                "this session runs no peer node (yet); exec, jobs and shared files need one",
            ));
            return;
        };
        let mut ctx = node_ctx(&h);
        ctx.project_name = snap.project.as_ref().map(|p| p.as_str().to_owned());
        dispatch(&ctx, &req, io);
    }
}

// an op judges machines by the approvals the node admits them by: this project's, or the lan trust on a lan
pub(crate) fn node_ctx(h: &live::NodeHandle) -> Ctx<'_> {
    super::fleet::ctx_of(h, h.approvals().clone())
}

fn s<'a>(req: &'a Value, k: &str) -> Option<&'a str> {
    req.get(k).and_then(Value::as_str)
}

fn u(req: &Value, k: &str) -> Option<u64> {
    req.get(k).and_then(Value::as_u64)
}

fn b(req: &Value, k: &str) -> bool {
    req.get(k).and_then(Value::as_bool).unwrap_or(false)
}

fn need<'a>(req: &'a Value, k: &str) -> Result<&'a str, OpErr> {
    s(req, k).ok_or_else(|| OpErr::usage(format!("the request has no \"{k}\"")))
}

fn done<T: Serialize>(io: &Io, v: &T) -> Result<(), OpErr> {
    let data = serde_json::to_value(v).map_err(|e| OpErr::new("io", e.to_string()))?;
    io.emit(&json!({"t": "result", "data": data}));
    Ok(())
}

fn note(io: &Io, message: &str) {
    io.emit(&json!({"t": "note", "message": message}));
}

pub fn dispatch(ctx: &Ctx<'_>, req: &Value, io: &Io) {
    let op = s(req, "op").unwrap_or("");
    let r = match op {
        "machines.live" => done(io, &machines_live(ctx)),
        "machines.show" => machines_show(ctx, req).and_then(|v| done(io, &v)),
        "exec.spawn" => exec_spawn(ctx, req, io),
        "jobs.list" => jobs_list(ctx, req).and_then(|v| done(io, &v)),
        "jobs.logs" => jobs_logs(ctx, req, b(req, "follow"), io),
        "jobs.attach" => jobs_logs(ctx, req, true, io),
        "jobs.input" => jobs_input(ctx, req, io),
        "jobs.signal" => jobs_signal(ctx, req).and_then(|v| done(io, &v)),
        "jobs.kill" => jobs_kill(ctx, req, io),
        "jobs.wait" => jobs_wait(ctx, req, io),
        "jobs.forget" => jobs_forget(ctx, req).and_then(|v| done(io, &v)),
        "shared.tmp" => ctx
            .services
            .tmp_path(s(req, "hint"))
            .map_err(|e| io_err(&e))
            .and_then(|p| done(io, &json!({"path": p}))),
        "shared.put" | "shared.ls" | "shared.get" | "shared.rm" | "shared.usage"
        | "shared.clean"
            if ctx.transport == Transport::Cloud =>
        {
            cloud_shared(ctx, op, req, io)
        }
        "shared.put" => shared_put(ctx, req).and_then(|v| done(io, &v)),
        "shared.ls" => done(io, &shared_ls(ctx)),
        "shared.get" => shared_get(ctx, req).and_then(|p| done(io, &json!({"path": p}))),
        "shared.rm" => shared_rm(ctx, req).and_then(|v| done(io, &v)),
        "shared.usage" => done(io, &shared_usage(ctx)),
        "shared.clean" => done(io, &shared_clean(ctx)),
        _ => Err(OpErr::usage(format!("unknown op '{op}'"))),
    };
    if let Err(e) = r {
        io.emit(&e.event());
    }
}

pub fn transport_word(t: Transport) -> &'static str {
    match t {
        Transport::Lan => "lan",
        Transport::Relay => "relay",
        Transport::Cloud => "cloud",
    }
}

fn access_word(a: Access) -> &'static str {
    match a {
        Access::Viewer => "viewer",
        Access::Editor => "editor",
        Access::Owner => "owner",
    }
}

fn milli(v: u32) -> f64 {
    f64::from(v) / 1000.0
}

// this machine's own role in the project roster is viewer
fn is_viewer(ctx: &Ctx<'_>) -> bool {
    let me = ctx.node.id();
    ctx.node
        .roster()
        .iter()
        .any(|e| e.key == me && e.role == Access::Viewer)
}

// the machines online, each with the key it signs in with
pub fn node_rows(ctx: &Ctx<'_>) -> Vec<(PeerKey, NodeRow)> {
    let roster = ctx.node.roster();
    let viewer = is_viewer(ctx);
    let via = match ctx.transport {
        Transport::Lan => "lan",
        Transport::Relay | Transport::Cloud => "server",
    };
    ctx.node
        .presence()
        .into_iter()
        .map(|n| {
            let key = PeerKey(n.view.key);
            let entry = roster.iter().find(|e| e.key == key);
            let b = n.view.beacon.as_ref();
            let mode = b.map(|b| b.exec_mode.clone());
            let row = NodeRow {
                fpr: key.fpr_hex(),
                this: n.this,
                role: access_word(n.view.access).into(),
                os: n.view.os.as_str().into(),
                arch: n.view.arch.as_str().into(),
                cpus: b.map(|b| b.cpus),
                load1: b.map(|b| milli(b.load1_milli)),
                cpu_free: b.map(|b| milli(b.cpu_free_milli)),
                mem_total: b.map(|b| b.mem_total),
                mem_avail: b.map(|b| b.mem_avail),
                jobs_running: b.map(|b| b.jobs_running),
                jobs_max: b.map(|b| b.jobs_max),
                exec: ExecView {
                    you: !n.this && !viewer && mode.as_deref().is_some_and(|m| m != "off"),
                    mode,
                },
                pty: b.is_some_and(|b| b.pty),
                ephemeral: n.view.ephemeral || entry.is_some_and(|e| e.ephemeral),
                sandbox: entry.is_some_and(|e| e.scoped),
                via: via.into(),
                seen_ms_ago: n
                    .age
                    .map(|a| u64::try_from(a.as_millis()).unwrap_or(u64::MAX)),
                stale: n.view.stale,
                name: n.view.name.as_str().into(),
                machine_id: n.machine,
            };
            (key, row)
        })
        .collect()
}

pub fn machines_live(ctx: &Ctx<'_>) -> LiveView {
    LiveView {
        project: LiveProject {
            id: ctx.project_id.to_owned(),
            name: ctx.project_name.clone(),
            mode: transport_word(ctx.transport).into(),
        },
        nodes: node_rows(ctx).into_iter().map(|(_, r)| r).collect(),
    }
}

// a machine id, a key id, a unique name, or a prefix of 4+ characters of a machine id or fingerprint
pub fn find_node(ctx: &Ctx<'_>, nodes: &[LiveNode], spec: &str) -> Result<LiveNode, OpErr> {
    // the name the listings give this machine until it has an id is this machine
    if spec.trim() == UNNAMED && ctx.node.machine().is_none() {
        let name = Name::new(UNNAMED).map_err(|e| OpErr::new("protocol", e.to_string()))?;
        return Ok(LiveNode {
            machine: UNNAMED.into(),
            this: true,
            view: crate::peer::lan::own_view(&ctx.node.id(), &name, None),
            age: None,
        });
    }
    match pick_node(nodes, spec)? {
        Some(n) => Ok(n.clone()),
        None => {
            let known = ctx.node.roster().into_iter().find(|e| {
                e.machine == spec
                    || e.name.as_str() == spec
                    || e.key.to_b64() == spec
                    || (spec.len() >= 4
                        && (e.machine.starts_with(spec)
                            || e.key.fpr_hex().starts_with(&spec.to_ascii_lowercase())))
            });
            Err(match known {
                Some(e) => OpErr::new(
                    "offline",
                    format!("{} ({}) is not online", e.name.as_str(), e.machine),
                ),
                None => OpErr::new(
                    "not_found",
                    format!(
                        "no machine of this project matches '{spec}' (see `proj machines live`)"
                    ),
                ),
            })
        }
    }
}

pub fn pick_node<'a>(nodes: &'a [LiveNode], spec: &str) -> Result<Option<&'a LiveNode>, OpErr> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err(OpErr::usage("an empty machine name"));
    }
    if let Some(n) = nodes.iter().find(|n| n.machine == spec) {
        return Ok(Some(n));
    }
    if let Some(k) = PeerKey::from_b64(spec)
        && let Some(n) = nodes.iter().find(|n| n.view.key == k.0)
    {
        return Ok(Some(n));
    }
    let one = |hits: Vec<&'a LiveNode>| -> Result<Option<&'a LiveNode>, OpErr> {
        match hits.as_slice() {
            [] => Ok(None),
            [n] => Ok(Some(*n)),
            many => Err(OpErr::new(
                "ambiguous",
                format!(
                    "'{spec}' matches several machines: {}; use the machine id",
                    many.iter()
                        .map(|n| format!("{} ({})", n.view.name.as_str(), n.machine))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )),
        }
    };
    if let Some(n) = one(nodes
        .iter()
        .filter(|n| n.view.name.as_str() == spec)
        .collect())?
    {
        return Ok(Some(n));
    }
    if spec.len() < 4 {
        return Ok(None);
    }
    let low = spec.to_ascii_lowercase();
    one(nodes
        .iter()
        .filter(|n| n.machine.starts_with(spec) || PeerKey(n.view.key).fpr_hex().starts_with(&low))
        .collect())
}

fn connect(ctx: &Ctx<'_>, n: &LiveNode) -> Result<PeerClient, OpErr> {
    Ok(ctx.node.connect(&PeerKey(n.view.key))?)
}

// machines this one approved already: reaching them never starts a code compare
pub(crate) fn approved(ctx: &Ctx<'_>, n: &LiveNode) -> bool {
    matches!(
        ctx.approvals.standing(&PeerKey(n.view.key)),
        Standing::Approved(_)
    )
}

pub fn machines_show(ctx: &Ctx<'_>, req: &Value) -> Result<InvView, OpErr> {
    let nodes = ctx.node.presence();
    let n = find_node(ctx, &nodes, need(req, "on")?)?;
    let inv = if n.this {
        ctx.services.inventory()
    } else {
        connect(ctx, &n)?.inventory()?
    };
    let b = &inv.beacon;
    Ok(InvView {
        machine_id: n.machine.clone(),
        name: n.view.name.as_str().into(),
        fpr: PeerKey(n.view.key).fpr_hex(),
        os: inv.os.as_str().into(),
        arch: inv.arch.as_str().into(),
        caps: CapsView {
            exec: inv.caps.exec,
            pty: inv.caps.pty,
            shared: inv.caps.shared,
            mem_limit: inv.caps.mem_limit,
        },
        cpus: b.cpus,
        load1: milli(b.load1_milli),
        cpu_free: milli(b.cpu_free_milli),
        mem_total: b.mem_total,
        mem_avail: b.mem_avail,
        jobs_running: b.jobs_running,
        jobs_max: b.jobs_max,
        exec_mode: b.exec_mode.clone(),
        version: b.version.clone(),
    })
}

fn nonce() -> Result<[u8; 16], OpErr> {
    let mut n = [0u8; 16];
    getrandom::fill(&mut n).map_err(|e| OpErr::new("io", e.to_string()))?;
    Ok(n)
}

fn u32_of(req: &Value, k: &str) -> Result<Option<u32>, OpErr> {
    u(req, k)
        .map(|v| u32::try_from(v).map_err(|_| OpErr::usage(format!("\"{k}\" is out of range"))))
        .transpose()
}

pub fn spawn_req(req: &Value) -> Result<SpawnReq, OpErr> {
    let cmd = match (req.get("argv").and_then(Value::as_array), s(req, "shell")) {
        (Some(a), None) => Cmd::Argv(
            a.iter()
                .map(|x| x.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| OpErr::usage("argv holds strings only"))?,
        ),
        (None, Some(sh)) => Cmd::Shell(sh.to_owned()),
        _ => return Err(OpErr::usage("a command is either argv or a shell string")),
    };
    let cwd = match s(req, "cwd").map(|c| c.trim_matches('/')) {
        None | Some("" | ".") => Cwd::Project(RelPath::root()),
        Some(c) => {
            Cwd::Project(RelPath::new(c).map_err(|e| OpErr::usage(format!("--cwd {c}: {e}")))?)
        }
    };
    let mut env = Vec::new();
    for p in req
        .get("env")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let (Some(k), Some(v)) = (
            p.get(0).and_then(Value::as_str),
            p.get(1).and_then(Value::as_str),
        ) else {
            return Err(OpErr::usage("env holds [name, value] pairs"));
        };
        let name = Name::new(k).map_err(|e| OpErr::usage(format!("--env {k}: {e}")))?;
        env.push((name, v.to_owned()));
    }
    let pty = match req.get("pty").and_then(Value::as_array) {
        Some(p) => {
            let d = |i: usize| {
                p.get(i)
                    .and_then(Value::as_u64)
                    .and_then(|v| u16::try_from(v).ok())
                    .filter(|v| *v > 0)
            };
            Some(
                d(0).zip(d(1))
                    .ok_or_else(|| OpErr::usage("pty is [rows, cols]"))?,
            )
        }
        None => None,
    };
    let label = s(req, "label")
        .map(|l| Name::new(l).map_err(|e| OpErr::usage(format!("--label {l}: {e}"))))
        .transpose()?;
    let r = SpawnReq {
        cmd,
        cwd,
        env,
        stdin: b(req, "stdin"),
        pty,
        limits: Limits {
            wall_s: u32_of(req, "wall_s")?,
            cpu_s: u32_of(req, "cpu_s")?,
            mem: u(req, "mem"),
            ring: None,
        },
        label,
        nonce: nonce()?,
    };
    r.validate()
        .map_err(|w| OpErr::usage(format!("the request is not valid: {w}")))?;
    Ok(r)
}

fn state_word(s: &wire::JobState) -> &'static str {
    match s {
        wire::JobState::Pending => "pending",
        wire::JobState::Running => "running",
        wire::JobState::Exited(_) => "exited",
    }
}

fn exec_spawn(ctx: &Ctx<'_>, req: &Value, io: &Io) -> Result<(), OpErr> {
    let sreq = spawn_req(req)?;
    let nodes = ctx.node.presence();
    let target = match need(req, "on")? {
        "auto" => {
            let want = Want {
                os: s(req, "os"),
                arch: s(req, "arch"),
                include_self: b(req, "include_self"),
                viewer: is_viewer(ctx),
            };
            place(&nodes, &want, |n| approved(ctx, n))
                .cloned()
                .map_err(|why| OpErr::new("not_found", why.message()))?
        }
        m => find_node(ctx, &nodes, m)?,
    };
    if target.this {
        return exec_local(ctx, &target, sreq, req, io);
    }
    let client = connect(ctx, &target)?;
    let sp = client.spawn(sreq)?;
    ctx.services.note_started_on(PeerKey(target.view.key));
    io.emit(&Event::Job {
        machine: target.machine.clone(),
        job: job_hex(sp.job),
        state: state_word(&sp.state).into(),
    });
    if let wire::JobState::Exited(x) = sp.state {
        io.emit(&exit_event(&x));
        return Ok(());
    }
    if b(req, "detach") {
        return Ok(());
    }
    follow(&client, sp.job, 0, None, b(req, "stdin"), io).map(|_| ())
}

// a job of this machine's own user: the node's policy and audit log apply, a prompt does not
fn exec_local(
    ctx: &Ctx<'_>,
    target: &LiveNode,
    sreq: SpawnReq,
    req: &Value,
    io: &Io,
) -> Result<(), OpErr> {
    let (job, state) = ctx
        .services
        .spawn_local(&target.view.name, sreq)
        .map_err(ex_err)?;
    io.emit(&Event::Job {
        machine: target.machine.clone(),
        job: job_hex(job),
        state: state_word(&state).into(),
    });
    if let wire::JobState::Exited(x) = state {
        io.emit(&exit_event(&x));
        return Ok(());
    }
    if b(req, "detach") {
        return Ok(());
    }
    local_stream(ctx, job, &Value::Null, true, b(req, "stdin"), io)
}

fn refusal_text(r: wire::Refusal) -> &'static str {
    match r {
        wire::Refusal::Denied => "the target's user rejected the job",
        wire::Refusal::TimedOut => "nobody answered the target's prompt in time",
        wire::Refusal::Policy => "the target's exec policy refused the job",
        wire::Refusal::Limit => "the target is at its job limits",
    }
}

pub fn sig_of(s: &str) -> Option<Sig> {
    let up = s.trim().to_ascii_uppercase();
    let t = up.strip_prefix("SIG").unwrap_or(&up);
    Some(match t {
        "INT" | "2" => Sig::Int,
        "TERM" | "15" => Sig::Term,
        "KILL" | "9" => Sig::Kill,
        "HUP" | "1" => Sig::Hup,
        "QUIT" | "3" => Sig::Quit,
        "USR1" => Sig::Usr1,
        "USR2" => Sig::Usr2,
        _ => return None,
    })
}

// what a follow-up line steers: a job on another machine, or on this one
trait Steer {
    fn input(&self, job: JobId, data: &[u8], eof: bool) -> Result<(), OpErr>;
    fn signal(&self, job: JobId, sig: Sig) -> Result<(), OpErr>;
    fn resize(&self, job: JobId, rows: u16, cols: u16) -> Result<(), OpErr>;
}

impl Steer for PeerClient {
    fn input(&self, job: JobId, data: &[u8], eof: bool) -> Result<(), OpErr> {
        Ok(PeerClient::input(self, job, data, eof)?)
    }

    fn signal(&self, job: JobId, sig: Sig) -> Result<(), OpErr> {
        Ok(PeerClient::signal(self, job, sig)?)
    }

    fn resize(&self, job: JobId, rows: u16, cols: u16) -> Result<(), OpErr> {
        Ok(PeerClient::resize(self, job, rows, cols)?)
    }
}

impl Steer for Services {
    fn input(&self, job: JobId, data: &[u8], eof: bool) -> Result<(), OpErr> {
        self.local_input(job, data, eof).map_err(ex_err)
    }

    fn signal(&self, job: JobId, sig: Sig) -> Result<(), OpErr> {
        self.local_signal(job, sig).map_err(ex_err)
    }

    fn resize(&self, job: JobId, rows: u16, cols: u16) -> Result<(), OpErr> {
        self.local_resize(job, rows, cols).map_err(ex_err)
    }
}

// a follow-up line from the client: input, a signal or a new terminal size
fn steer(to: &dyn Steer, job: JobId, v: &Value) -> Result<(), OpErr> {
    if let Some(data) = v.get("input").and_then(Value::as_str) {
        let bytes = STANDARD
            .decode(data)
            .map_err(|_| OpErr::usage("input is base64"))?;
        return to.input(job, &bytes, b(v, "eof"));
    }
    if b(v, "eof") {
        return to.input(job, &[], true);
    }
    if let Some(sig) = s(v, "signal") {
        let sig = sig_of(sig).ok_or_else(|| OpErr::usage(format!("unknown signal '{sig}'")))?;
        return to.signal(job, sig);
    }
    if let Some(r) = v.get("resize").and_then(Value::as_array) {
        let d = |i: usize| {
            r.get(i)
                .and_then(Value::as_u64)
                .and_then(|x| u16::try_from(x).ok())
        };
        if let (Some(rows), Some(cols)) = (d(0), d(1))
            && rows > 0
            && cols > 0
        {
            return to.resize(job, rows, cols);
        }
    }
    Err(OpErr::usage(
        "a follow-up line carries input, eof, a signal or a resize",
    ))
}

// a job's output from `from` until it exits, or until offset `until`; true when its exit event went out
fn follow(
    client: &PeerClient,
    job: JobId,
    from: u64,
    until: Option<u64>,
    input: bool,
    io: &Io,
) -> Result<bool, OpErr> {
    let stream = client.attach(job, from, CREDIT, input)?;
    let (tx, rx) = bounded(16);
    // the stream blocks until the target sends; it ends at the next item once nobody reads, or at the exit
    thread::Builder::new()
        .name("proj-ctl-job".into())
        .spawn(move || {
            for item in stream {
                if tx.send(item).is_err() {
                    return;
                }
            }
        })
        .map_err(|e| io_err(&e))?;
    let mut input_rx = if input { io.input().clone() } else { never() };
    loop {
        let inp = input_rx.clone();
        select! {
            recv(rx) -> m => match m {
                Ok(Ok(JobOut::Data { stream, off, data })) => {
                    let end = off + data.len() as u64;
                    if !io.emit(&Event::out(stream_word(stream), off, &data)) {
                        return Ok(false);
                    }
                    if until.is_some_and(|u| end >= u) {
                        return Ok(false);
                    }
                }
                Ok(Ok(JobOut::Dropped(bytes))) => {
                    if !io.emit(&Event::Dropped { bytes }) {
                        return Ok(false);
                    }
                }
                Ok(Ok(JobOut::Event(JobEvent::Exited { exit, .. }))) => {
                    io.emit(&exit_event(&exit));
                    return Ok(true);
                }
                Ok(Ok(JobOut::Event(JobEvent::Refused { why, .. }))) => {
                    return Err(OpErr::new("denied", refusal_text(why)));
                }
                Ok(Ok(JobOut::Event(JobEvent::Started { .. }))) => {}
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => return Ok(false),
            },
            recv(inp) -> m => match m {
                Ok(v) => steer(client, job, &v)?,
                Err(_) => input_rx = never(),
            },
            recv(io.gone()) -> _ => return Ok(false),
        }
    }
}

fn local_state(s: &xjob::JobState) -> (&'static str, Option<&xjob::ExitInfo>) {
    match s {
        xjob::JobState::Pending => ("pending", None),
        xjob::JobState::Running => ("running", None),
        xjob::JobState::Exited(x) => ("exited", Some(x)),
    }
}

// what this machine is called before the signaller said hello and gave it an id
const UNNAMED: &str = "local";

fn this_machine(ctx: &Ctx<'_>) -> (String, String) {
    let me = ctx.node.presence().into_iter().find(|n| n.this);
    let id = ctx.node.machine().unwrap_or_else(|| UNNAMED.into());
    let name = me.map_or_else(
        || "this machine".into(),
        |n| n.view.name.as_str().to_owned(),
    );
    (id, name)
}

// every job on this machine's own table, whichever machine started it
pub fn local_rows(ctx: &Ctx<'_>) -> Vec<JobRow> {
    let (machine, name) = this_machine(ctx);
    ctx.services
        .local_jobs()
        .into_iter()
        .map(|j| {
            let (first, end) = ctx
                .services
                .local_logs(j.job, 0)
                .map_or((0, j.out_end), |r| (r.first, r.end));
            let (state, x) = local_state(&j.state);
            JobRow {
                machine: machine.clone(),
                name: name.clone(),
                job: job_hex(j.job),
                cmd: j.cmd.clone(),
                label: j.label.clone(),
                caller: PeerKey(j.caller.key).fpr_hex(),
                state: state.into(),
                code: x.and_then(|x| x.code),
                signal: x.and_then(|x| x.signal),
                reason: x.map(|x| x.reason.name().to_owned()),
                elapsed_ms: x.map(|x| x.ended_ms.saturating_sub(x.started_ms)),
                created_ms: j.started_ms,
                pty: j.pty,
                first,
                end,
            }
        })
        .collect()
}

fn remote_row(n: &LiveNode, v: &wire::JobView) -> JobRow {
    let x = match &v.state {
        wire::JobState::Exited(x) => Some(*x),
        _ => None,
    };
    JobRow {
        machine: n.machine.clone(),
        name: n.view.name.as_str().into(),
        job: job_hex(v.job),
        cmd: v.cmd.clone(),
        label: v.label.as_ref().map(|l| l.as_str().to_owned()),
        caller: PeerKey(v.caller).fpr_hex(),
        state: state_word(&v.state).into(),
        code: x.and_then(|x| x.code),
        signal: x.and_then(|x| x.signal),
        reason: x.map(|x| crate::output::remote::reason_word(x.reason).to_owned()),
        elapsed_ms: x.map(|x| x.ended_ms.saturating_sub(x.started_ms)),
        created_ms: v.created_ms,
        pty: v.pty,
        first: v.first,
        end: v.end,
    }
}

#[derive(Serialize)]
struct Skipped {
    machine: String,
    message: String,
}

// the other machines online that a listing asks; one not approved yet is named instead, since asking would
// start a code compare nobody requested
fn reachable<'a>(
    ctx: &Ctx<'_>,
    nodes: &'a [LiveNode],
    skipped: &mut Vec<Skipped>,
) -> Vec<&'a LiveNode> {
    let mut out = Vec::new();
    for n in nodes.iter().filter(|n| !n.this && !n.view.stale) {
        if approved(ctx, n) {
            out.push(n);
        } else {
            skipped.push(Skipped {
                machine: n.machine.clone(),
                message: format!(
                    "{} is not paired with this machine yet; naming it in a command (such as `proj machines show {}`) starts the code compare",
                    n.view.name.as_str(),
                    n.machine
                ),
            });
        }
    }
    out
}

#[derive(Serialize)]
struct JobList {
    jobs: Vec<JobRow>,
    skipped: Vec<Skipped>,
}

// the jobs this machine started on the other approved machines online, and why a machine was not asked; `cancel`
// is looked at before each machine, so a stop never waits on the dials of the ones after the one in hand. a machine
// this node started no job on is asked only over a session already open, since a dial could start a code compare
pub fn elsewhere(ctx: &Ctx<'_>, cancel: &dyn Fn() -> bool) -> (Vec<JobRow>, Vec<(String, String)>) {
    let nodes = ctx.node.presence();
    let started = ctx.services.started_on();
    let mut skipped = Vec::new();
    let mut rows = Vec::new();
    for n in reachable(ctx, &nodes, &mut skipped) {
        if cancel() {
            break;
        }
        let key = PeerKey(n.view.key);
        let client = if started.contains(&key) {
            connect(ctx, n)
        } else {
            match ctx.node.live_client(&key) {
                Some(c) => Ok(c),
                None => {
                    skipped.push(Skipped {
                        machine: n.machine.clone(),
                        message: format!(
                            "not asked: this machine started no job on {} and holds no session with it; `proj jobs --on {}` asks it",
                            n.view.name.as_str(),
                            n.machine
                        ),
                    });
                    continue;
                }
            }
        };
        match client.and_then(|c| Ok(c.jobs(true)?)) {
            Ok(js) => rows.extend(js.iter().map(|v| remote_row(n, v))),
            Err(e) => skipped.push(Skipped {
                machine: n.machine.clone(),
                message: e.message,
            }),
        }
    }
    (
        rows,
        skipped
            .into_iter()
            .map(|s| (s.machine, s.message))
            .collect(),
    )
}

// the jobs this machine started on one machine online, asked only when this machine approved it, so asking
// never starts a code compare here; None for a machine not online, stale or not approved
pub fn started_there(ctx: &Ctx<'_>, n: &LiveNode) -> Option<Result<Vec<JobRow>, String>> {
    if n.this || n.view.stale || !approved(ctx, n) {
        return None;
    }
    Some(
        connect(ctx, n)
            .and_then(|c| Ok(c.jobs(true)?))
            .map(|js| js.iter().map(|v| remote_row(n, v)).collect())
            .map_err(|e| e.message),
    )
}

// jobs on this machine; with `on` the ones this machine started there; with `all` both, from every approved machine
fn jobs_list(ctx: &Ctx<'_>, req: &Value) -> Result<impl Serialize, OpErr> {
    let nodes = ctx.node.presence();
    let mut out = JobList {
        jobs: Vec::new(),
        skipped: Vec::new(),
    };
    if let Some(on) = s(req, "on") {
        let n = find_node(ctx, &nodes, on)?;
        if n.this {
            out.jobs = local_rows(ctx);
        } else {
            let c = connect(ctx, &n)?;
            out.jobs = c.jobs(true)?.iter().map(|v| remote_row(&n, v)).collect();
        }
        return Ok(out);
    }
    out.jobs = local_rows(ctx);
    if b(req, "all") {
        let (rows, skipped) = elsewhere(ctx, &|| false);
        out.jobs.extend(rows);
        out.skipped = skipped
            .into_iter()
            .map(|(machine, message)| Skipped { machine, message })
            .collect();
    }
    Ok(out)
}

enum At {
    Local,
    Remote(PeerClient),
}

// `machine:hexprefix`, or a hex prefix searched on this machine and every approved machine online
fn resolve_job(ctx: &Ctx<'_>, spec: &str) -> Result<(At, JobRow, JobId), OpErr> {
    let (mspec, prefix) = match spec.split_once(':') {
        Some((m, p)) => (Some(m), p),
        None => (None, spec),
    };
    let prefix = prefix.trim().to_ascii_lowercase();
    if prefix.is_empty() || prefix.len() > 16 || !prefix.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(OpErr::usage(format!(
            "'{spec}' is not a job: use machine:hexprefix or a hex prefix of the job id (see `proj jobs`)"
        )));
    }
    let nodes = ctx.node.presence();
    let mut hits: Vec<(At, JobRow)> = Vec::new();
    let local = |hits: &mut Vec<(At, JobRow)>| {
        for r in local_rows(ctx)
            .into_iter()
            .filter(|r| r.job.starts_with(&prefix))
        {
            hits.push((At::Local, r));
        }
    };
    let remote = |hits: &mut Vec<(At, JobRow)>, n: &LiveNode| -> Result<(), OpErr> {
        let c = connect(ctx, n)?;
        for v in c.jobs(true)? {
            let r = remote_row(n, &v);
            if r.job.starts_with(&prefix) {
                hits.push((At::Remote(c.clone()), r));
            }
        }
        Ok(())
    };
    match mspec {
        Some(m) => {
            let n = find_node(ctx, &nodes, m)?;
            if n.this {
                local(&mut hits);
            } else {
                remote(&mut hits, &n)?;
            }
        }
        None => {
            local(&mut hits);
            for n in nodes
                .iter()
                .filter(|n| !n.this && !n.view.stale && approved(ctx, n))
            {
                let _ = remote(&mut hits, n);
            }
        }
    }
    match hits.len() {
        0 => Err(OpErr::new(
            "not_found",
            format!("no job matches '{spec}' (see `proj jobs --all`)"),
        )),
        1 => {
            let (at, row) = hits.pop().expect("one hit");
            let id = u64::from_str_radix(&row.job, 16)
                .map_err(|_| OpErr::new("protocol", "a malformed job id"))?;
            Ok((at, row, id))
        }
        _ => Err(OpErr::new(
            "ambiguous",
            format!(
                "'{spec}' matches several jobs: {}",
                hits.iter()
                    .map(|(_, r)| format!("{}:{}", r.machine, r.job))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

fn job_event(row: &JobRow) -> Event {
    Event::Job {
        machine: row.machine.clone(),
        job: row.job.clone(),
        state: row.state.clone(),
    }
}

fn row_exit(row: &JobRow) -> Option<Event> {
    (row.state == "exited").then(|| Event::Exit {
        code: row.code,
        signal: row.signal,
        reason: row.reason.clone().unwrap_or_default(),
        elapsed_ms: row.elapsed_ms.unwrap_or(0),
    })
}

fn ex_err(e: ex::Error) -> OpErr {
    let code = match &e {
        ex::Error::NotFound => "not_found",
        ex::Error::Denied(_) => "denied",
        ex::Error::Busy | ex::Error::Limit(_) => "limit",
        ex::Error::Unsupported(_) => "unsupported",
        ex::Error::Invalid(_) => "usage",
        ex::Error::Io(_) => "io",
    };
    OpErr::new(code, e.to_string())
}

fn local_exit(ctx: &Ctx<'_>, job: JobId, wait: Duration) -> Option<Event> {
    let until = Instant::now() + wait;
    loop {
        let st = ctx
            .services
            .local_jobs()
            .into_iter()
            .find(|j| j.job == job)
            .map(|j| j.state);
        match st {
            Some(xjob::JobState::Exited(x)) => {
                return Some(Event::Exit {
                    code: x.code,
                    signal: x.signal,
                    reason: x.reason.name().into(),
                    elapsed_ms: x.ended_ms.saturating_sub(x.started_ms),
                });
            }
            None => return None,
            Some(_) if Instant::now() >= until => return None,
            Some(_) => thread::sleep(LOCAL_POLL),
        }
    }
}

fn gone(io: &Io) -> bool {
    matches!(io.gone().try_recv(), Err(TryRecvError::Disconnected))
}

fn start_at(req: &Value, first: u64, end: u64) -> u64 {
    match (u(req, "from"), u(req, "tail")) {
        (Some(f), _) => f,
        (None, Some(t)) => end.saturating_sub(t).max(first),
        (None, None) => first,
    }
}

// output so far, or with `follow` until the job ends; `jobs attach` is the same from the first byte held
fn jobs_logs(ctx: &Ctx<'_>, req: &Value, follow_on: bool, io: &Io) -> Result<(), OpErr> {
    let (at, row, job) = resolve_job(ctx, need(req, "job")?)?;
    io.emit(&job_event(&row));
    match at {
        At::Remote(client) => {
            let from = start_at(req, row.first, row.end);
            if !follow_on && from >= row.end {
                if let Some(x) = row_exit(&row) {
                    io.emit(&x);
                }
                return Ok(());
            }
            let until = (!follow_on).then_some(row.end);
            let exited = follow(&client, job, from, until, false, io)?;
            if !exited
                && !follow_on
                && let Some(x) = row_exit(&row)
            {
                io.emit(&x);
            }
            Ok(())
        }
        At::Local => local_stream(ctx, job, req, follow_on, false, io),
    }
}

// output of a job on this machine: what it holds now, or with `follow_on` until it ends. with `input` the
// client's follow-up lines steer the job meanwhile
fn local_stream(
    ctx: &Ctx<'_>,
    job: JobId,
    req: &Value,
    follow_on: bool,
    input: bool,
    io: &Io,
) -> Result<(), OpErr> {
    // read before the ring's end: an ended job's ring is closed, so the end read next is its last byte
    let ended = local_exit(ctx, job, Duration::ZERO);
    let probe = ctx.services.local_logs(job, 0).map_err(ex_err)?;
    let mut r = ctx
        .services
        .local_logs(job, start_at(req, probe.first, probe.end))
        .map_err(ex_err)?;
    let end0 = r.end;
    let (wake, woken) = bounded::<()>(1);
    r.notify(wake);
    let mut input_rx = if input { io.input().clone() } else { never() };
    loop {
        if gone(io) {
            return Ok(());
        }
        // a job that never stops writing still takes its input
        while let Ok(v) = input_rx.try_recv() {
            steer(&**ctx.services, job, &v)?;
        }
        let c = r.read(OUT_MAX);
        if c.skipped > 0 && !io.emit(&Event::Dropped { bytes: c.skipped }) {
            return Ok(());
        }
        let any = !c.is_empty();
        for f in &c.frames {
            let w = match f.stream {
                ex::ring::Stream::Out => "out",
                ex::ring::Stream::Err => "err",
                ex::ring::Stream::Pty => "pty",
            };
            if !io.emit(&Event::out(w, f.off, &f.data)) {
                return Ok(());
            }
        }
        if any {
            if !follow_on && r.offset() >= end0 {
                break;
            }
            continue;
        }
        if !follow_on || (c.closed && c.next() >= c.end) {
            break;
        }
        // output and input wake it the moment they come
        select! {
            recv(woken) -> _ => {}
            recv(input_rx) -> m => match m {
                Ok(v) => steer(&**ctx.services, job, &v)?,
                Err(_) => input_rx = never(),
            },
            recv(io.gone()) -> _ => return Ok(()),
            default(Duration::from_millis(500)) => {}
        }
    }
    let exit = if follow_on {
        local_exit(ctx, job, EXIT_SETTLE)
    } else {
        ended
    };
    if let Some(x) = exit {
        io.emit(&x);
    }
    Ok(())
}

// what steers the job `at` names
fn steering<'a>(ctx: &'a Ctx<'_>, at: &'a At) -> &'a dyn Steer {
    match at {
        At::Remote(c) => c,
        At::Local => &**ctx.services,
    }
}

// the client's follow-up lines are the input; eof closes the job's stdin after them
fn jobs_input(ctx: &Ctx<'_>, req: &Value, io: &Io) -> Result<(), OpErr> {
    let (at, row, job) = resolve_job(ctx, need(req, "job")?)?;
    let to = steering(ctx, &at);
    let mut sent = 0u64;
    while let Some(v) = recv_or_gone(io.input(), io) {
        let data = s(&v, "input")
            .map(|d| STANDARD.decode(d))
            .transpose()
            .map_err(|_| OpErr::usage("input is base64"))?
            .unwrap_or_default();
        to.input(job, &data, false)?;
        sent += data.len() as u64;
    }
    if gone(io) {
        return Ok(());
    }
    let eof = b(req, "eof");
    if eof {
        to.input(job, &[], true)?;
    }
    done(
        io,
        &json!({"machine": row.machine, "job": row.job, "bytes": sent, "eof": eof}),
    )
}

fn jobs_signal(ctx: &Ctx<'_>, req: &Value) -> Result<Value, OpErr> {
    let raw = need(req, "signal")?;
    let sig = sig_of(raw).ok_or_else(|| {
        OpErr::usage(format!(
            "unknown signal '{raw}' (INT, TERM, KILL, HUP, QUIT, USR1, USR2)"
        ))
    })?;
    let (at, row, job) = resolve_job(ctx, need(req, "job")?)?;
    steering(ctx, &at).signal(job, sig)?;
    Ok(
        json!({"machine": row.machine, "job": row.job, "signal": format!("{sig:?}").to_ascii_uppercase()}),
    )
}

// term, then kill after a grace. a job that ended between the signals is how a kill ends, so the wait reports
// its exit instead of the signal's refusal failing the kill
fn kill_remote(c: &PeerClient, job: JobId) -> Result<Option<wire::ExitInfo>, OpErr> {
    let mut x = None;
    for sig in [Sig::Term, Sig::Kill] {
        match c.signal(job, sig) {
            Ok(()) => {}
            Err(
                crate::peer::PeerError::NotFound
                | crate::peer::PeerError::Refused(crate::proto::peer::PeerErr::Invalid),
            ) => {}
            Err(e) => return Err(e.into()),
        }
        x = c.wait(job, KILL_GRACE)?;
        if x.is_some() {
            break;
        }
    }
    Ok(x)
}

// term, then kill after a grace; a local job goes through the node's own escalation
fn jobs_kill(ctx: &Ctx<'_>, req: &Value, io: &Io) -> Result<(), OpErr> {
    let (at, row, job) = resolve_job(ctx, need(req, "job")?)?;
    io.emit(&job_event(&row));
    if let Some(x) = row_exit(&row) {
        io.emit(&x);
        return Ok(());
    }
    let exit = match at {
        At::Remote(c) => kill_remote(&c, job)?.map(|x| exit_event(&x)),
        At::Local => {
            ctx.services.local_kill(job).map_err(ex_err)?;
            local_exit(ctx, job, KILL_GRACE * 2)
        }
    };
    match exit {
        Some(x) => {
            io.emit(&x);
            Ok(())
        }
        None => Err(OpErr::new(
            "limit",
            "the job did not end after TERM and KILL",
        )),
    }
}

// the exit event, or a result with a null exit when the timeout passed first
fn jobs_wait(ctx: &Ctx<'_>, req: &Value, io: &Io) -> Result<(), OpErr> {
    let (at, row, job) = resolve_job(ctx, need(req, "job")?)?;
    io.emit(&job_event(&row));
    let deadline = u(req, "timeout_ms").map(|ms| Instant::now() + Duration::from_millis(ms));
    let left = || deadline.map(|d| d.saturating_duration_since(Instant::now()));
    loop {
        if gone(io) {
            return Ok(());
        }
        let step = left().map_or(WAIT_STEP, |l| l.min(WAIT_STEP));
        let x = match &at {
            At::Remote(c) => c.wait(job, step)?.map(|x| exit_event(&x)),
            At::Local => local_exit(ctx, job, step.min(Duration::from_secs(1))),
        };
        if let Some(x) = x {
            io.emit(&x);
            return Ok(());
        }
        if matches!(at, At::Local) && !ctx.services.local_jobs().iter().any(|j| j.job == job) {
            return Err(OpErr::new(
                "not_found",
                "the job is gone from this machine's table",
            ));
        }
        if left().is_some_and(|l| l.is_zero()) {
            return done(
                io,
                &json!({"machine": row.machine, "job": row.job, "exit": null}),
            );
        }
    }
}

fn jobs_forget(ctx: &Ctx<'_>, req: &Value) -> Result<Value, OpErr> {
    let (at, row, job) = resolve_job(ctx, need(req, "job")?)?;
    match at {
        At::Remote(c) => c.forget(job)?,
        At::Local => ctx.services.local_forget(job).map_err(ex_err)?,
    }
    Ok(json!({"machine": row.machine, "job": row.job}))
}

// a pull over a peer session
struct Source<'a>(&'a PeerClient);

fn peer_io(e: crate::peer::PeerError) -> io::Error {
    use crate::peer::PeerError as P;
    let kind = match e {
        P::NotFound | P::Unknown => io::ErrorKind::NotFound,
        P::Denied(_) | P::Viewer | P::KeyMismatch => io::ErrorKind::PermissionDenied,
        P::Offline(_) | P::Timeout => io::ErrorKind::ConnectionAborted,
        P::Refused(crate::proto::peer::PeerErr::Busy) => io::ErrorKind::ResourceBusy,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, e.to_string())
}

impl PullSource for Source<'_> {
    fn stat(&self, id: ObjId) -> io::Result<Offer> {
        self.0.shared_stat(id).map_err(peer_io)
    }

    fn fetch(&self, id: ObjId, range: Option<(u64, u32)>) -> io::Result<Box<dyn Read + Send>> {
        let p = self.0.shared_pull(id, range).map_err(peer_io)?;
        Ok(Box::new(p.body))
    }
}

fn scope_word(s: Scope) -> &'static str {
    crate::cloud::shared::scope_word(s)
}

// an offer and the machine serving it; None is this machine
pub struct Listed {
    pub offer: Offer,
    pub node: Option<LiveNode>,
}

fn offer_row(l: &Listed) -> SharedRow {
    let o = &l.offer;
    SharedRow {
        id: o.id.to_hex(),
        name: Some(o.name.as_str().to_owned()),
        size: o.size,
        blake3: Some(hex(&o.hash)),
        scope: scope_word(o.scope).into(),
        publisher: Some(PeerKey(o.publisher).fpr_hex()),
        created: Some(o.created),
        expires: o.expires,
        online: true,
    }
}

fn relay_list(ctx: &Ctx<'_>) -> (Vec<Listed>, Vec<Skipped>) {
    let mut all: Vec<Listed> = ctx
        .services
        .offers()
        .into_iter()
        .map(|offer| Listed { offer, node: None })
        .collect();
    let mut skipped = Vec::new();
    let nodes = ctx.node.presence();
    for n in reachable(ctx, &nodes, &mut skipped) {
        match connect(ctx, n).and_then(|c| Ok(c.shared_list()?)) {
            Ok(list) => all.extend(list.into_iter().map(|offer| Listed {
                offer,
                node: Some(n.clone()),
            })),
            Err(e) => skipped.push(Skipped {
                machine: n.machine.clone(),
                message: e.message,
            }),
        }
    }
    (all, skipped)
}

// exact id, exact name, then a unique prefix of a name or of an id (4+ hex digits)
pub fn pick_offer<'a>(all: &'a [Listed], spec: &str) -> Result<&'a Listed, OpErr> {
    let spec = spec.trim();
    if let Some(l) = all.iter().find(|l| l.offer.id.to_hex() == spec) {
        return Ok(l);
    }
    let one = |hits: Vec<&'a Listed>| -> Result<Option<&'a Listed>, OpErr> {
        match hits.as_slice() {
            [] => Ok(None),
            [l] => Ok(Some(*l)),
            many => Err(OpErr::new(
                "ambiguous",
                format!(
                    "'{spec}' matches several shared files: {}",
                    many.iter()
                        .map(|l| format!(
                            "{} ({})",
                            l.offer.name.as_str(),
                            &l.offer.id.to_hex()[..8]
                        ))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )),
        }
    };
    if let Some(l) = one(all
        .iter()
        .filter(|l| l.offer.name.as_str() == spec)
        .collect())?
    {
        return Ok(l);
    }
    let hexy = spec.len() >= 4 && spec.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
    let hits = all
        .iter()
        .filter(|l| {
            !spec.is_empty()
                && (l.offer.name.as_str().starts_with(spec)
                    || (hexy && l.offer.id.to_hex().starts_with(spec)))
        })
        .collect();
    one(hits)?.ok_or_else(|| {
        OpErr::new(
            "not_found",
            format!("no shared file matches '{spec}' (see `proj shared ls`)"),
        )
    })
}

fn offer_err(e: services::Error) -> OpErr {
    use crate::peer::offers::Error as E;
    match e {
        E::Name(_) | E::NotFile(_) => OpErr::usage(e.to_string()),
        E::TooLarge(_) => OpErr::new("limit", e.to_string()),
        E::Closed => OpErr::new("offline", e.to_string()),
        E::Io(io) => io_err(&io),
    }
}

fn put_args(req: &Value) -> Result<(PathBuf, Option<Name>, Scope, Option<u64>), OpErr> {
    let path = PathBuf::from(need(req, "path")?);
    let name = s(req, "name")
        .map(|n| Name::new(n).map_err(|e| OpErr::usage(format!("--name {n}: {e}"))))
        .transpose()?;
    let scope = match s(req, "scope") {
        Some("temp") => Scope::Temp,
        Some("project") | None => Scope::Project,
        Some(o) => return Err(OpErr::usage(format!("unknown scope '{o}'"))),
    };
    Ok((path, name, scope, u(req, "keep_s")))
}

fn shared_put(ctx: &Ctx<'_>, req: &Value) -> Result<SharedRow, OpErr> {
    let (path, name, scope, keep) = put_args(req)?;
    let name = match name {
        Some(n) => n,
        None => {
            let raw = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            Name::new(raw).map_err(|e| {
                OpErr::usage(format!("'{raw}' cannot be a shared name: {e}; pass --name"))
            })?
        }
    };
    let offer = ctx
        .services
        .publish(&path, name, scope, keep.map(Duration::from_secs))
        .map_err(offer_err)?;
    Ok(offer_row(&Listed { offer, node: None }))
}

#[derive(Serialize)]
struct FileList {
    files: Vec<SharedRow>,
    skipped: Vec<Skipped>,
}

fn shared_ls(ctx: &Ctx<'_>) -> FileList {
    let (all, skipped) = relay_list(ctx);
    FileList {
        files: all.iter().map(offer_row).collect(),
        skipped,
    }
}

// where a get lands: an exact path or directory (`force` replaces), the downloads folder, or a temp path
fn dest_of(req: &Value) -> Result<PullDest, OpErr> {
    match (s(req, "to"), b(req, "tmp"), b(req, "downloads")) {
        (Some(p), false, false) => Ok(PullDest::Path(PathBuf::from(p), b(req, "force"))),
        (None, true, false) => Ok(PullDest::Tmp(None)),
        (None, false, true) => Ok(PullDest::Downloads),
        _ => Err(OpErr::usage(
            "a get goes to one of: a path, a temp path or the downloads folder",
        )),
    }
}

fn shared_get(ctx: &Ctx<'_>, req: &Value) -> Result<PathBuf, OpErr> {
    let dest = dest_of(req)?;
    let (all, _) = relay_list(ctx);
    let l = pick_offer(&all, need(req, "spec")?)?;
    match &l.node {
        None => ctx.services.pull_local(dest, l.offer.id),
        Some(n) => ctx
            .services
            .pull(dest, l.offer.id, &Source(&connect(ctx, n)?)),
    }
    .map_err(|e| io_err(&e))
}

fn shared_rm(ctx: &Ctx<'_>, req: &Value) -> Result<SharedRow, OpErr> {
    let (all, _) = relay_list(ctx);
    let l = pick_offer(&all, need(req, "spec")?)?;
    match &l.node {
        None => ctx.services.unpublish(l.offer.id),
        Some(n) => connect(ctx, n)?.shared_delete(l.offer.id)?,
    }
    Ok(offer_row(l))
}

fn shared_usage(ctx: &Ctx<'_>) -> UsageView {
    let own = ctx.services.offers();
    UsageView {
        store: "node".into(),
        objects: own.len() as u64,
        bytes: own.iter().map(|o| o.size).sum(),
        temp_objects: own.iter().filter(|o| o.scope == Scope::Temp).count() as u64,
        ..UsageView::default()
    }
}

// this machine's temporary offers go
fn shared_clean(ctx: &Ctx<'_>) -> Vec<SharedRow> {
    ctx.services
        .offers()
        .into_iter()
        .filter(|o| o.scope == Scope::Temp)
        .map(|offer| {
            ctx.services.unpublish(offer.id);
            offer_row(&Listed { offer, node: None })
        })
        .collect()
}

// the keeper runs first: it makes, rotates or repairs the project key, and says when this machine has none
fn cloud_shared(ctx: &Ctx<'_>, op: &str, req: &Value, io: &Io) -> Result<(), OpErr> {
    let keeper = ctx.keeper.ok_or_else(|| {
        OpErr::new(
            "denied",
            "this session is not signed in to proj cloud, so it keeps no shared key; run `proj login`",
        )
    })?;
    let need_key = matches!(op, "shared.put" | "shared.get");
    let sh: Arc<Shared> = {
        let mut k = lock(keeper);
        let evs = k.tick().map_err(cl::err)?;
        for n in cl::key_check(&evs, need_key)? {
            note(io, &n);
        }
        k.shared().clone()
    };
    match op {
        "shared.put" => {
            let (path, name, scope, keep) = put_args(req)?;
            done(io, &cl::put(&sh, &path, name, scope, keep)?)
        }
        "shared.ls" => done(
            io,
            &FileList {
                files: cl::list(&sh)?,
                skipped: Vec::new(),
            },
        ),
        "shared.get" => {
            let e = cl::find(&sh, need(req, "spec")?)?;
            let to = match dest_of(req)? {
                PullDest::Path(p, force) => cl::To::Path(p, force),
                PullDest::Downloads => cl::To::Downloads(downloads_dir().map_err(|e| io_err(&e))?),
                PullDest::Tmp(_) => cl::To::Temp(
                    ctx.services
                        .tmp_path(Some(e.name().unwrap_or(&e.id)))
                        .map_err(|e| io_err(&e))?,
                ),
            };
            let p = cl::get(&sh, &e, to)?;
            done(io, &json!({"path": p}))
        }
        "shared.rm" => done(io, &cl::rm(&sh, need(req, "spec")?)?),
        "shared.usage" => done(io, &cl::usage(&sh)?),
        "shared.clean" => done(io, &cl::clean(&sh)?),
        _ => Err(OpErr::usage(format!("unknown op '{op}'"))),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::ctl::{self, Handler};
    use crate::output::{Out, remote as view};
    use crate::peer::{
        lan::tests::{Guest, Lan, Peer},
        live::tests::eventually,
    };
    use std::fs;

    fn ctx(p: &Peer) -> Ctx<'_> {
        Ctx {
            node: &p.node,
            services: &p.svc,
            keeper: None,
            approvals: p.approvals.clone(),
            project_id: "lan-test",
            project_name: Some("web".into()),
            transport: Transport::Lan,
        }
    }

    // runs one op as the control socket would, with `input` as the client's follow-up lines
    fn run(c: &Ctx<'_>, req: Value, input: Vec<Value>) -> Vec<String> {
        let (in_tx, in_rx) = bounded(16);
        for v in input {
            in_tx.send(v).unwrap();
        }
        drop(in_tx);
        let (io, rx, _gone) = Io::pair(in_rx);
        thread::scope(|s| {
            s.spawn(move || dispatch(c, &req, &io));
            rx.iter().collect()
        })
    }

    fn events(lines: &[String]) -> Vec<Event> {
        lines
            .iter()
            .filter_map(|l| serde_json::from_str::<Event>(l).ok())
            .collect()
    }

    fn data(lines: &[String]) -> Value {
        lines
            .iter()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .find(|v| v["t"] == "result")
            .unwrap_or_else(|| panic!("no result in {lines:?}"))["data"]
            .clone()
    }

    // two lan guests whose nodes see each other through the host's signalling
    struct Pair {
        a: Peer,
        b: Peer,
        gb: Guest,
        _ga: Guest,
        _host: Lan,
    }

    fn pair(tag: &str) -> Pair {
        let host = Lan::new();
        let (ga, gb) = (Guest::join(&host, "a"), Guest::join(&host, "b"));
        let (a, b) = (
            Peer::start(&ga, &format!("{tag}a")),
            Peer::start(&gb, &format!("{tag}b")),
        );
        eventually("both nodes know each other", || {
            a.node.roster().iter().any(|e| e.key == gb.key())
                && b.node.roster().iter().any(|e| e.key == ga.key())
        });
        eventually("b is online for a", || {
            a.node.presence().iter().any(|n| n.view.key == gb.key().0)
        });
        Pair {
            a,
            b,
            gb,
            _ga: ga,
            _host: host,
        }
    }

    impl Pair {
        fn b_machine(&self) -> String {
            self.a
                .node
                .presence()
                .into_iter()
                .find(|n| n.view.key == self.gb.key().0)
                .unwrap()
                .machine
        }
    }

    #[test]
    fn exec_runs_echo_on_the_other_node_and_the_job_can_be_read_back() {
        let p = pair("ex");
        let mb = p.b_machine();
        let c = ctx(&p.a);
        let lines = run(
            &c,
            json!({"op": "exec.spawn", "on": mb, "argv": ["echo", "hi"]}),
            Vec::new(),
        );
        let ev = events(&lines);
        let Some(Event::Job { machine, job, .. }) = ev.first().cloned() else {
            panic!("{lines:?}")
        };
        assert_eq!(machine, mb);
        assert_eq!(job.len(), 16);
        assert!(
            lines.contains(&r#"{"t":"out","stream":"out","off":0,"text":"hi\n"}"#.to_owned()),
            "{lines:?}"
        );
        match ev.last() {
            Some(Event::Exit {
                code,
                signal,
                reason,
                ..
            }) => {
                assert_eq!((*code, *signal, reason.as_str()), (Some(0), None, "normal"));
                assert_eq!(view::exit_code(*code, *signal, reason), 0);
            }
            other => panic!("{other:?}"),
        }

        let list = data(&run(&c, json!({"op": "jobs.list", "on": mb}), Vec::new()));
        let rows: Vec<view::JobRow> = serde_json::from_value(list["jobs"].clone()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].job.as_str(), rows[0].state.as_str(), rows[0].code),
            (job.as_str(), "exited", Some(0))
        );
        let mine = data(&run(&ctx(&p.b), json!({"op": "jobs.list"}), Vec::new()));
        assert_eq!(
            mine["jobs"].as_array().unwrap().len(),
            1,
            "b lists the job it ran"
        );

        let reference = format!("{mb}:{}", &job[..6]);
        let logs = events(&run(
            &c,
            json!({"op": "jobs.logs", "job": reference}),
            Vec::new(),
        ));
        assert!(
            matches!(&logs[1], Event::Out { text: Some(t), .. } if t == "hi\n"),
            "{logs:?}"
        );
        assert!(matches!(
            logs.last(),
            Some(Event::Exit { code: Some(0), .. })
        ));
        let tail = events(&run(
            &c,
            json!({"op": "jobs.logs", "job": &job[..8], "tail": 2}),
            Vec::new(),
        ));
        assert!(
            matches!(&tail[1], Event::Out { off: 1, text: Some(t), .. } if t == "i\n"),
            "{tail:?}"
        );
        let waited = events(&run(
            &c,
            json!({"op": "jobs.wait", "job": job, "timeout_ms": 5000}),
            Vec::new(),
        ));
        assert!(matches!(
            waited.last(),
            Some(Event::Exit { code: Some(0), .. })
        ));
        let forgot = data(&run(
            &c,
            json!({"op": "jobs.forget", "job": job}),
            Vec::new(),
        ));
        assert_eq!(forgot["job"], json!(job));
        let gone = events(&run(&c, json!({"op": "jobs.logs", "job": job}), Vec::new()));
        assert!(
            matches!(&gone[..], [Event::Error { code, .. }] if code == "not_found"),
            "{gone:?}"
        );
    }

    #[test]
    fn a_failing_command_passes_its_code_and_a_bad_target_is_refused_with_a_code() {
        let p = pair("fail");
        let mb = p.b_machine();
        let c = ctx(&p.a);
        let ev = events(&run(
            &c,
            json!({"op": "exec.spawn", "on": mb, "argv": ["sh", "-c", "echo oops >&2; exit 3"]}),
            Vec::new(),
        ));
        assert!(ev.iter().any(|e| matches!(e, Event::Out { stream, text: Some(t), .. } if stream == "err" && t == "oops\n")), "{ev:?}");
        assert!(matches!(ev.last(), Some(Event::Exit { code: Some(3), .. })));
        let ev = events(&run(
            &c,
            json!({"op": "exec.spawn", "on": "nobody-here", "argv": ["true"]}),
            Vec::new(),
        ));
        assert!(
            matches!(&ev[..], [Event::Error { code, .. }] if code == "not_found"),
            "{ev:?}"
        );
        let me = p.a.node.machine().unwrap();
        let ev = events(&run(
            &c,
            json!({"op": "exec.spawn", "on": me, "argv": ["git", "-c", "x=y", "status"]}),
            Vec::new(),
        ));
        assert!(
            matches!(&ev[..], [Event::Error { code, message }] if code == "denied" && message.contains("deny rule")),
            "this machine's own policy refuses too: {ev:?}"
        );
        let ev = events(&run(&c, json!({"op": "exec.spawn", "on": mb}), Vec::new()));
        assert!(matches!(&ev[..], [Event::Error { code, .. }] if code == "usage"));
        let ev = events(&run(&c, json!({"op": "nope"}), Vec::new()));
        assert!(matches!(&ev[..], [Event::Error { code, .. }] if code == "usage"));
    }

    #[test]
    fn stdin_lines_reach_a_job_started_with_input() {
        let p = pair("in");
        let mb = p.b_machine();
        let c = ctx(&p.a);
        let input = vec![
            json!({"input": STANDARD.encode(b"one\n")}),
            json!({"input": STANDARD.encode(b"two\n")}),
            json!({"eof": true}),
        ];
        let ev = events(&run(
            &c,
            json!({"op": "exec.spawn", "on": mb, "argv": ["cat"], "stdin": true}),
            input,
        ));
        let out: String = ev
            .iter()
            .filter_map(|e| match e {
                Event::Out { text: Some(t), .. } => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(out, "one\ntwo\n", "{ev:?}");
        assert!(matches!(ev.last(), Some(Event::Exit { code: Some(0), .. })));
    }

    #[test]
    fn machines_live_and_show_describe_the_nodes() {
        let p = pair("mach");
        let mb = p.b_machine();
        let c = ctx(&p.a);
        let v: view::LiveView =
            serde_json::from_value(data(&run(&c, json!({"op": "machines.live"}), Vec::new())))
                .unwrap();
        assert_eq!(v.project.id, "lan-test");
        assert_eq!(
            (v.project.name.as_deref(), v.project.mode.as_str()),
            (Some("web"), "lan")
        );
        let b = v.nodes.iter().find(|n| n.machine_id == mb).unwrap();
        assert!(!b.this && b.via == "lan");
        assert_eq!(b.fpr, p.gb.key().fpr_hex());
        let inv: view::InvView = serde_json::from_value(data(&run(
            &c,
            json!({"op": "machines.show", "on": mb}),
            Vec::new(),
        )))
        .unwrap();
        assert_eq!(inv.machine_id, mb);
        assert!(inv.caps.exec && inv.caps.shared);
        assert_eq!(inv.exec_mode, "allow-all");
        assert!(inv.cpus >= 1);
    }

    #[test]
    fn a_file_put_on_one_node_is_pulled_to_a_temp_path_on_the_other() {
        let p = pair("sh");
        let src = std::env::temp_dir().join(format!("proj-shared-src-{}.txt", std::process::id()));
        fs::write(&src, b"shared body\n").unwrap();
        let put = data(&run(
            &ctx(&p.b),
            json!({"op": "shared.put", "path": src, "name": "notes.txt", "scope": "temp"}),
            Vec::new(),
        ));
        let row: view::SharedRow = serde_json::from_value(put).unwrap();
        assert_eq!(
            (row.name.as_deref(), row.scope.as_str(), row.size),
            (Some("notes.txt"), "temp", 12)
        );

        let c = ctx(&p.a);
        let mb = p.b_machine();
        let ls = data(&run(&c, json!({"op": "shared.ls"}), Vec::new()));
        assert_eq!(
            ls["files"],
            json!([]),
            "a machine not paired yet is not asked"
        );
        assert_eq!(ls["skipped"][0]["machine"], json!(mb));
        assert!(
            ls["skipped"][0]["message"]
                .as_str()
                .unwrap()
                .contains("code compare")
        );
        data(&run(
            &c,
            json!({"op": "machines.show", "on": mb}),
            Vec::new(),
        ));
        let ls = data(&run(&c, json!({"op": "shared.ls"}), Vec::new()));
        assert_eq!(ls["skipped"], json!([]));
        let rows: Vec<view::SharedRow> = serde_json::from_value(ls["files"].clone()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, row.id);
        assert_eq!(
            rows[0].publisher.as_deref(),
            Some(p.gb.key().fpr_hex().as_str())
        );
        let text = view::shared(&Out::plain(false), &rows);
        assert!(text.lines().nth(1).unwrap().contains("notes.txt"), "{text}");
        let json_text = view::shared(&Out::plain(true), &rows);
        assert_eq!(
            serde_json::from_str::<Vec<view::SharedRow>>(&json_text).unwrap(),
            rows
        );

        let got = data(&run(
            &c,
            json!({"op": "shared.get", "spec": "notes", "tmp": true}),
            Vec::new(),
        ));
        let path = PathBuf::from(got["path"].as_str().unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"shared body\n");
        assert!(
            path.to_string_lossy().contains("shared-tmp"),
            "{}",
            path.display()
        );
        let to = std::env::temp_dir().join(format!("proj-shared-to-{}.txt", std::process::id()));
        let got = data(&run(
            &c,
            json!({"op": "shared.get", "spec": &row.id[..8], "to": to}),
            Vec::new(),
        ));
        assert_eq!(got["path"], json!(to));
        let again = events(&run(
            &c,
            json!({"op": "shared.get", "spec": "notes.txt", "to": to}),
            Vec::new(),
        ));
        assert!(
            matches!(&again[..], [Event::Error { code, .. }] if code == "exists"),
            "{again:?}"
        );

        let own = data(&run(
            &ctx(&p.b),
            json!({"op": "shared.get", "spec": "notes.txt", "tmp": true}),
            Vec::new(),
        ));
        let own_path = PathBuf::from(own["path"].as_str().unwrap());
        assert_eq!(
            fs::read(&own_path).unwrap(),
            b"shared body\n",
            "a machine pulls its own file without a peer"
        );
        let rm = events(&run(
            &c,
            json!({"op": "shared.rm", "spec": "notes.txt"}),
            Vec::new(),
        ));
        assert!(
            matches!(&rm[..], [Event::Error { code, .. }] if code == "denied"),
            "only the publisher removes: {rm:?}"
        );
        let usage: view::UsageView = serde_json::from_value(data(&run(
            &ctx(&p.b),
            json!({"op": "shared.usage"}),
            Vec::new(),
        )))
        .unwrap();
        assert_eq!(
            (
                usage.objects,
                usage.bytes,
                usage.temp_objects,
                usage.store.as_str()
            ),
            (1, 12, 1, "node")
        );
        let cleaned = data(&run(&ctx(&p.b), json!({"op": "shared.clean"}), Vec::new()));
        assert_eq!(cleaned.as_array().unwrap().len(), 1);
        assert!(p.b.svc.offers().is_empty());

        let tmp = data(&run(
            &c,
            json!({"op": "shared.tmp", "hint": "out.log"}),
            Vec::new(),
        ));
        let tmp = PathBuf::from(tmp["path"].as_str().unwrap());
        assert_eq!(tmp.file_name().unwrap(), "out.log");
        fs::write(&tmp, b"x").unwrap();
        p.a.svc.shutdown();
        assert!(
            !path.exists() && !tmp.exists(),
            "temp paths go with the node"
        );
        assert!(to.exists(), "an explicit destination stays");
        let _ = fs::remove_file(&to);
        let _ = fs::remove_file(&src);
    }

    fn out_text(ev: &[Event]) -> String {
        ev.iter()
            .filter_map(|e| match e {
                Event::Out { text: Some(t), .. } => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    // retries a steering op until the job it names has started
    fn steered(c: &Ctx<'_>, req: &Value) -> Value {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let lines = run(c, req.clone(), Vec::new());
            if let Some(v) = lines
                .iter()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .find(|v| v["t"] == "result")
            {
                return v["data"].clone();
            }
            assert!(Instant::now() < end, "never steered: {lines:?}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn exec_on_this_machine_runs_through_its_own_node_and_shows_in_its_jobs() {
        let p = pair("self-exec");
        let c = ctx(&p.a);
        let me = p.a.node.machine().unwrap();
        let lines = run(
            &c,
            json!({"op": "exec.spawn", "on": me, "argv": ["echo", "hi"]}),
            Vec::new(),
        );
        let ev = events(&lines);
        let Some(Event::Job { machine, job, .. }) = ev.first().cloned() else {
            panic!("{lines:?}")
        };
        assert_eq!(machine, me);
        assert_eq!(out_text(&ev), "hi\n");
        assert!(
            matches!(ev.last(), Some(Event::Exit { code: Some(0), .. })),
            "{ev:?}"
        );

        let list = data(&run(&c, json!({"op": "jobs.list"}), Vec::new()));
        let rows: Vec<view::JobRow> = serde_json::from_value(list["jobs"].clone()).unwrap();
        assert_eq!(
            (rows.len(), rows[0].job.as_str(), rows[0].machine.as_str()),
            (1, job.as_str(), me.as_str())
        );
        let audit = p.a.svc.local_jobs();
        assert_eq!(
            audit[0].caller.key,
            p.a.node.id().0,
            "the job is the machine's own, under its key"
        );

        let ev = events(&run(
            &c,
            json!({"op": "exec.spawn", "on": me, "argv": ["sh", "-c", "echo oops >&2; exit 3"]}),
            Vec::new(),
        ));
        assert!(
            matches!(ev.last(), Some(Event::Exit { code: Some(3), .. })),
            "{ev:?}"
        );
    }

    #[test]
    fn auto_placement_takes_this_machine_only_when_asked_to() {
        let host = Lan::new();
        let guest = Guest::join(&host, "solo");
        let peer = Peer::start(&guest, "solo-auto");
        let c = ctx(&peer);
        eventually("this machine's beacon", || {
            node_rows(&c)
                .iter()
                .any(|(_, r)| r.this && r.exec.mode.is_some())
        });
        let none = events(&run(
            &c,
            json!({"op": "exec.spawn", "on": "auto", "argv": ["echo", "x"]}),
            Vec::new(),
        ));
        assert!(
            matches!(&none[..], [Event::Error { code, .. }] if code == "not_found"),
            "{none:?}"
        );
        let ev = events(&run(
            &c,
            json!({"op": "exec.spawn", "on": "auto", "include_self": true, "argv": ["echo", "x"]}),
            Vec::new(),
        ));
        assert_eq!(out_text(&ev), "x\n", "{ev:?}");
        assert!(
            matches!(ev.first(), Some(Event::Job { machine, .. }) if Some(machine) == peer.node.machine().as_ref())
        );
        assert!(matches!(ev.last(), Some(Event::Exit { code: Some(0), .. })));
    }

    #[test]
    fn killing_a_job_that_ended_between_the_signals_reports_its_exit() {
        let p = pair("kill-ended");
        let client = p.a.node.connect(&p.gb.key()).unwrap();
        let sp = client
            .spawn(SpawnReq {
                cmd: Cmd::Argv(vec!["true".into()]),
                cwd: Cwd::Project(RelPath::root()),
                env: Vec::new(),
                stdin: false,
                pty: None,
                limits: Limits::default(),
                label: None,
                nonce: [9; 16],
            })
            .unwrap();
        let x = client
            .wait(sp.job, Duration::from_secs(20))
            .unwrap()
            .expect("it ended");
        let got = kill_remote(&client, sp.job).expect("an ended job is not a failed kill");
        assert_eq!(got.map(|g| (g.code, g.reason)), Some((x.code, x.reason)));
    }

    #[test]
    fn an_exit_is_not_reported_while_output_the_reader_never_saw_is_left() {
        let p = pair("exit-order");
        let c = ctx(&p.a);
        let me = p.a.node.machine().unwrap();
        let ev = events(&run(
            &c,
            json!({"op": "exec.spawn", "on": me, "argv": ["sh", "-c", "echo first; read x; echo tail"], "stdin": true, "detach": true}),
            Vec::new(),
        ));
        let [Event::Job { job, .. }] = &ev[..] else {
            panic!("{ev:?}")
        };
        let id = u64::from_str_radix(job, 16).unwrap();
        eventually("the first line", || {
            p.a.svc.local_logs(id, 0).is_ok_and(|r| r.end >= 6)
        });
        let (_in_tx, in_rx) = bounded(4);
        let (io, rx, _gone) = Io::pair(in_rx);
        // the queue is full but for the job line, so the first output line blocks the stream
        for _ in 0..63 {
            assert!(io.emit(&json!({"t": "keepalive"})));
        }
        let spec = format!("{me}:{job}");
        let mut lines = Vec::new();
        thread::scope(|s| {
            let h = s.spawn(|| dispatch(&c, &json!({"op": "jobs.logs", "job": spec}), &io));
            thread::sleep(Duration::from_millis(500));
            p.a.svc.local_input(id, b"go\n", false).unwrap();
            eventually("the job to end", || {
                p.a.svc
                    .local_jobs()
                    .iter()
                    .any(|j| j.job == id && j.state.finished())
            });
            while let Ok(l) = rx.recv_timeout(Duration::from_millis(500)) {
                lines.push(serde_json::from_str::<Value>(&l).unwrap());
            }
            h.join().unwrap();
        });
        let covered = lines
            .iter()
            .filter(|v| v["t"] == "out")
            .map(|v| v["off"].as_u64().unwrap() + v["text"].as_str().unwrap().len() as u64)
            .max()
            .unwrap_or(0);
        let ended =
            p.a.svc
                .local_jobs()
                .iter()
                .find_map(|j| match &j.state {
                    xjob::JobState::Exited(x) => Some(x.out_bytes),
                    _ => None,
                })
                .unwrap();
        assert_eq!(ended, 11, "first and tail");
        assert!(
            !lines.iter().any(|v| v["t"] == "exit") || covered == ended,
            "an exit came with {covered} of {ended} bytes read: {lines:?}"
        );
    }

    #[test]
    fn a_line_for_an_idle_local_job_is_not_held_back_for_a_poll_interval() {
        let p = pair("pty-latency");
        let c = ctx(&p.a);
        let me = p.a.node.machine().unwrap();
        let (in_tx, in_rx) = bounded(16);
        let (io, rx, _gone) = Io::pair(in_rx);
        let mut waited = Vec::new();
        thread::scope(|s| {
            s.spawn(|| {
                dispatch(
                    &c,
                    &json!({"op": "exec.spawn", "on": me, "argv": ["cat"], "stdin": true}),
                    &io,
                )
            });
            for i in 0..12 {
                thread::sleep(Duration::from_millis(137));
                let word = format!("w{i}\n");
                let t0 = Instant::now();
                in_tx
                    .send(json!({"input": STANDARD.encode(word.as_bytes())}))
                    .unwrap();
                loop {
                    let l = rx.recv_timeout(Duration::from_secs(10)).expect("the echo");
                    if l.contains(&format!("w{i}")) {
                        break;
                    }
                }
                waited.push(t0.elapsed());
            }
            in_tx.send(json!({"eof": true})).unwrap();
            while rx
                .recv_timeout(Duration::from_secs(10))
                .is_ok_and(|l| !l.contains("\"exit\""))
            {}
        });
        let mean = waited.iter().sum::<Duration>() / waited.len() as u32;
        assert!(
            mean < Duration::from_millis(100),
            "input waited {mean:?} on average: {waited:?}"
        );
    }

    // a signaller that never says hello, so the node has no machine id
    struct Mute;

    impl crate::peer::Signaller for Mute {
        fn start(&self, _: crossbeam_channel::Sender<crate::peer::SigEvent>) -> io::Result<()> {
            Ok(())
        }
        fn open(
            &self,
            _: &PeerKey,
            _: Duration,
        ) -> Result<crate::peer::SessionOffer, crate::peer::PeerError> {
            Err(crate::peer::PeerError::Offline("mute".into()))
        }
        fn stream(
            &self,
            _: &crate::peer::SessionOffer,
            _: crate::cloud::path::PathRole,
        ) -> io::Result<crate::sys::ipc::PairStream> {
            Err(io::Error::from(io::ErrorKind::NotFound))
        }
        fn close(&self, _: &str) {}
        fn beacon(&self, _: &crate::proto::peer::Beacon) {}
        fn stop(&self) {}
    }

    struct Quiet;

    impl crate::peer::Prompter for Quiet {
        fn interactive(&self) -> bool {
            false
        }
        fn ask(&self, _: crate::peer::ExecAsk) -> crate::exec::policy::Reply {
            crate::exec::policy::Reply::Timeout
        }
    }

    struct Nobody;

    impl crate::peer::Verifier for Nobody {
        fn verify(&self, _: crate::peer::PeerVerify) -> Option<crate::proto::hs::Ceiling> {
            None
        }
    }

    #[test]
    fn a_job_listed_before_the_nodes_hello_is_reachable_by_the_name_it_was_listed_under() {
        use crate::peer::live::tests::{Dir, dir, policy, services};
        let d: Dir = dir("unnamed");
        policy(&d.0.join("config"), crate::exec::policy::Mode::AllowAll);
        let id = Arc::new(crate::crypto::trust::Identity::generate().unwrap());
        let approvals = Arc::new(Approvals::load(&d.0).unwrap());
        let svc = services(
            &d,
            id.id(),
            Transport::Lan,
            Arc::new(Quiet),
            approvals.clone(),
            Arc::new(crate::exec::policy::NoRoster),
        );
        let node = Node::start(crate::peer::NodeCfg {
            project_id: "lan-test".into(),
            transport: Transport::Lan,
            signal: crate::peer::SignalCfg::With(Arc::new(Mute)),
            name: Name::new("box").unwrap(),
            identity: id,
            approvals: approvals.clone(),
            services: svc.clone(),
            verifier: Arc::new(Nobody),
            timeouts: crate::peer::Timeouts::default(),
        })
        .unwrap();
        let c = Ctx {
            node: &node,
            services: &svc,
            keeper: None,
            approvals,
            project_id: "lan-test",
            project_name: None,
            transport: Transport::Lan,
        };
        assert!(node.machine().is_none(), "no hello yet");
        let (job, _) = svc
            .spawn_local(
                &Name::new("box").unwrap(),
                SpawnReq {
                    cmd: Cmd::Argv(vec!["sleep".into(), "30".into()]),
                    cwd: Cwd::Project(RelPath::root()),
                    env: Vec::new(),
                    stdin: false,
                    pty: None,
                    limits: Limits::default(),
                    label: None,
                    nonce: [5; 16],
                },
            )
            .unwrap();
        let listed = data(&run(&c, json!({"op": "jobs.list"}), Vec::new()));
        let rows: Vec<view::JobRow> = serde_json::from_value(listed["jobs"].clone()).unwrap();
        assert_eq!(
            rows[0].machine, "local",
            "the listing's own name for this machine"
        );
        let spec = format!("{}:{}", rows[0].machine, rows[0].job);
        let sig = steered(
            &c,
            &json!({"op": "jobs.signal", "job": spec, "signal": "USR1"}),
        );
        assert_eq!(sig["machine"], json!("local"));
        let waited = events(&run(
            &c,
            json!({"op": "jobs.wait", "job": spec, "timeout_ms": 10000}),
            Vec::new(),
        ));
        assert!(
            matches!(waited.last(), Some(Event::Exit { .. })),
            "{waited:?}"
        );
        let _ = job;
        node.stop();
        svc.shutdown();
    }

    #[test]
    fn stdin_lines_reach_a_job_started_on_this_machine() {
        let p = pair("self-stdin");
        let c = ctx(&p.a);
        let me = p.a.node.machine().unwrap();
        let input = vec![
            json!({"input": STANDARD.encode(b"one\n")}),
            json!({"input": STANDARD.encode(b"two\n")}),
            json!({"eof": true}),
        ];
        let ev = events(&run(
            &c,
            json!({"op": "exec.spawn", "on": me, "argv": ["cat"], "stdin": true}),
            input,
        ));
        assert_eq!(out_text(&ev), "one\ntwo\n");
        assert!(
            matches!(ev.last(), Some(Event::Exit { code: Some(0), .. })),
            "{ev:?}"
        );
    }

    #[test]
    fn a_detached_local_job_takes_input_a_signal_and_is_forgotten() {
        let p = pair("self-steer");
        let c = ctx(&p.a);
        let me = p.a.node.machine().unwrap();
        let ev = events(&run(
            &c,
            json!({"op": "exec.spawn", "on": me, "argv": ["cat"], "stdin": true, "detach": true}),
            Vec::new(),
        ));
        let [Event::Job { job: cat, .. }] = &ev[..] else {
            panic!("{ev:?}")
        };
        let spec = format!("{me}:{cat}");
        let input = vec![json!({"input": STANDARD.encode(b"hello\n")})];
        let r = run(
            &c,
            json!({"op": "jobs.input", "job": spec, "eof": true}),
            input,
        );
        let sent = data(&r);
        assert_eq!(
            (sent["bytes"].as_u64(), sent["eof"].as_bool()),
            (Some(6), Some(true)),
            "{r:?}"
        );
        let logs = events(&run(
            &c,
            json!({"op": "jobs.logs", "job": spec, "follow": true}),
            Vec::new(),
        ));
        assert_eq!(out_text(&logs), "hello\n");
        assert!(
            matches!(logs.last(), Some(Event::Exit { code: Some(0), .. })),
            "{logs:?}"
        );
        let forgot = data(&run(
            &c,
            json!({"op": "jobs.forget", "job": spec}),
            Vec::new(),
        ));
        assert_eq!(forgot["job"], json!(cat));
        let gone = events(&run(
            &c,
            json!({"op": "jobs.logs", "job": spec}),
            Vec::new(),
        ));
        assert!(
            matches!(&gone[..], [Event::Error { code, .. }] if code == "not_found"),
            "{gone:?}"
        );

        let ev = events(&run(
            &c,
            json!({"op": "exec.spawn", "on": me, "argv": ["sleep", "30"], "detach": true}),
            Vec::new(),
        ));
        let [Event::Job { job: sleeper, .. }] = &ev[..] else {
            panic!("{ev:?}")
        };
        let spec = format!("{me}:{sleeper}");
        let sig = steered(
            &c,
            &json!({"op": "jobs.signal", "job": spec, "signal": "USR1"}),
        );
        assert_eq!(sig["signal"], json!("USR1"));
        let waited = events(&run(
            &c,
            json!({"op": "jobs.wait", "job": spec, "timeout_ms": 10000}),
            Vec::new(),
        ));
        assert!(
            matches!(
                waited.last(),
                Some(Event::Exit {
                    signal: Some(_),
                    ..
                })
            ),
            "a signal other than TERM or KILL reaches a local job: {waited:?}"
        );
        let again = events(&run(
            &c,
            json!({"op": "jobs.signal", "job": spec, "signal": "HUP"}),
            Vec::new(),
        ));
        assert!(
            matches!(&again[..], [Event::Error { code, .. }] if code == "usage"),
            "{again:?}"
        );
    }

    #[test]
    fn a_file_put_on_this_machine_is_pulled_by_it_without_a_peer() {
        struct Remove(Vec<PathBuf>);

        impl Drop for Remove {
            fn drop(&mut self) {
                for p in &self.0 {
                    let _ = fs::remove_file(p);
                }
            }
        }

        let p = pair("self-pull");
        let tag = format!("{}-self-pull", std::process::id());
        let src = std::env::temp_dir().join(format!("proj-selfpull-src-{tag}.txt"));
        let to = std::env::temp_dir().join(format!("proj-selfpull-to-{tag}.txt"));
        let _clean = Remove(vec![src.clone(), to.clone()]);
        fs::write(&src, b"mine\n").unwrap();
        let c = ctx(&p.a);
        data(&run(
            &c,
            json!({"op": "shared.put", "path": src, "name": "mine.txt", "scope": "temp"}),
            Vec::new(),
        ));
        let got = data(&run(
            &c,
            json!({"op": "shared.get", "spec": "mine", "to": to}),
            Vec::new(),
        ));
        assert_eq!(got["path"], json!(to));
        assert_eq!(fs::read(&to).unwrap(), b"mine\n");
        let again = events(&run(
            &c,
            json!({"op": "shared.get", "spec": "mine.txt", "to": to}),
            Vec::new(),
        ));
        assert!(
            matches!(&again[..], [Event::Error { code, .. }] if code == "exists"),
            "{again:?}"
        );
        let forced = data(&run(
            &c,
            json!({"op": "shared.get", "spec": "mine.txt", "to": to, "force": true}),
            Vec::new(),
        ));
        assert_eq!(forced["path"], json!(to));
        let tmp = data(&run(
            &c,
            json!({"op": "shared.get", "spec": "mine.txt", "tmp": true}),
            Vec::new(),
        ));
        assert_eq!(fs::read(tmp["path"].as_str().unwrap()).unwrap(), b"mine\n");
    }

    // a control socket whose json ops run on one test node
    struct On(Arc<Peer>);

    impl JsonOps for On {
        fn run(&self, req: Value, io: &Io) {
            dispatch(&ctx(&self.0), &req, io);
        }
    }

    #[test]
    fn the_console_steers_a_job_of_this_machine_with_the_ops_of_the_command_line() {
        use crate::remote::console::{self, Socket, Tail, Wire};

        struct Dir(PathBuf);

        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let p = pair("console");
        let me = p.a.node.machine().unwrap();
        let Pair {
            a,
            b,
            gb,
            _ga,
            _host,
        } = p;
        let a = Arc::new(a);
        let dir =
            Dir(std::env::temp_dir().join(format!("proj-ops-console-{}", std::process::id())));
        crate::sys::private::create_dir(&dir.0).unwrap();
        let sock = dir.0.join("t.sock");
        let srv = ctl::serve(
            &sock,
            Handler::text(|_| "ok\n".into()).with_json(Arc::new(On(a.clone()))),
        )
        .unwrap();
        let w = Socket::at(sock.clone());
        let start = |argv: Value, stdin: bool| -> String {
            let lines = w
                .ask(&json!({"op": "exec.spawn", "on": me, "argv": argv, "stdin": stdin, "detach": true}), &[])
                .unwrap();
            let job = lines
                .iter()
                .find(|l| l["t"] == "job")
                .unwrap_or_else(|| panic!("{lines:?}"));
            console::job_spec(&me, job["job"].as_str().unwrap())
        };
        let poll = |tail: &mut Tail, until: &dyn Fn(&Tail) -> bool| {
            let end = Instant::now() + Duration::from_secs(20);
            while !until(tail) {
                assert!(
                    Instant::now() < end,
                    "the tail never got there: {:?}",
                    tail.rows().collect::<Vec<_>>()
                );
                tail.apply(&w.ask(&tail.request(), &[]).unwrap());
                thread::sleep(Duration::from_millis(20));
            }
        };

        let cat = start(json!(["cat"]), true);
        console::input(&w, &cat, b"hello\n", false).unwrap();
        let mut tail = Tail::new(cat.clone());
        poll(&mut tail, &|t| t.rows().any(|r| r == "hello"));
        assert_eq!(
            tail.request()["from"],
            json!(6),
            "the next poll asks from where this one ended"
        );
        console::input(&w, &cat, &[], true).unwrap();
        poll(&mut tail, &Tail::done);
        assert_eq!(tail.exit.as_ref().map(|x| x.code), Some(Some(0)));
        console::forget(&w, &cat).unwrap();
        assert_eq!(console::forget(&w, &cat).unwrap_err().code, "not_found");
        let mut gone = Tail::new(cat.clone());
        poll(&mut gone, &Tail::done);
        assert_eq!(
            gone.error.as_ref().map(|e| e.code.as_str()),
            Some("not_found")
        );

        let nap = start(json!(["sleep", "30"]), false);
        let end = Instant::now() + Duration::from_secs(20);
        while console::signal(&w, &nap, "USR1").is_err() {
            assert!(Instant::now() < end, "the job never took a signal");
            thread::sleep(Duration::from_millis(20));
        }
        let mut tail = Tail::new(nap.clone());
        poll(&mut tail, &Tail::done);
        assert!(
            tail.exit.as_ref().is_some_and(|x| x.signal.is_some()),
            "{:?}",
            tail.exit
        );
        let again = console::signal(&w, &nap, "HUP").unwrap_err();
        assert_eq!(again.code, "usage", "a signal for an ended job is refused");

        let long = start(json!(["sleep", "30"]), false);
        let x = console::kill(&w, &long).unwrap();
        assert_eq!(x.reason, "killed");
        let bad = console::signal(&w, &long, "NOPE").unwrap_err();
        assert_eq!(bad.code, "usage");
        drop(srv);
        drop((b, gb));
    }

    #[test]
    fn the_control_socket_carries_an_exec_as_ndjson_ending_with_the_end_line() {
        let p = pair("sock");
        let mb = p.b_machine();
        let Pair {
            a,
            b,
            gb,
            _ga,
            _host,
        } = p;
        let a = Arc::new(a);
        let dir = std::env::temp_dir().join(format!("proj-ops-sock-{}", std::process::id()));
        crate::sys::private::create_dir(&dir).unwrap();
        let sock = dir.join("t.sock");
        let srv = ctl::serve(
            &sock,
            Handler::text(|_| "ok\n".into()).with_json(Arc::new(On(a.clone()))),
        )
        .unwrap();
        let mut call = ctl::call(
            &sock,
            &json!({"op": "exec.spawn", "on": mb, "argv": ["echo", "hi"]}),
        )
        .unwrap();
        call.sender().close();
        let mut kinds = Vec::new();
        while let Some(l) = call.next_line().unwrap() {
            kinds.push(l.kind().to_owned());
            if l.kind() == "out" {
                assert_eq!(l.raw, r#"{"t":"out","stream":"out","off":0,"text":"hi\n"}"#);
            }
        }
        assert_eq!(kinds, ["job", "out", "exit"]);
        drop(call);
        drop(srv);
        let _ = fs::remove_dir_all(&dir);
        drop((b, gb));
    }
}
