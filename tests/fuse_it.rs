// end-to-end: a real host and guest process on 127.0.0.1 with pre-shared keys, driven in headless mode

#[test]
fn fuse_end_to_end() {
    #[cfg(target_os = "linux")]
    linux::run();
    #[cfg(not(target_os = "linux"))]
    eprintln!("skip: the FUSE integration test runs on Linux only");
}

// interactive pairing from empty config dirs: sas, accept/confirm, resume, reject, revoke, garbage handshakes
#[test]
fn fuse_pairing() {
    #[cfg(target_os = "linux")]
    linux::run_pairing();
    #[cfg(not(target_os = "linux"))]
    eprintln!("skip: the FUSE pairing test runs on Linux only");
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        fs,
        io::{self, BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        os::unix::fs::{FileExt, PermissionsExt},
        path::{Path, PathBuf},
        process::{Child, ChildStdin, Command, Stdio},
        sync::mpsc::{self, Receiver},
        thread,
        time::{Duration, Instant, SystemTime},
    };

    const START: Duration = Duration::from_secs(60);
    const SYNC: Duration = Duration::from_secs(15);
    const RECONNECT: Duration = Duration::from_secs(40);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let base = fs::canonicalize(std::env::temp_dir()).expect("temp dir");
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let p = base.join(format!("proj-it-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&p).expect("create temp dir");
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            // never walk into a live mount: that would delete host files through the guest
            if mounts().iter().any(|m| m.starts_with(&self.0)) {
                eprintln!(
                    "leaving {} in place: a mount is still active under it",
                    self.0.display()
                );
                return;
            }
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct Unmount(PathBuf);

    impl Drop for Unmount {
        fn drop(&mut self) {
            if is_mounted(&self.0) {
                let _ = Command::new("fusermount3").arg("-uz").arg(&self.0).status();
                if is_mounted(&self.0) {
                    let _ = Command::new("umount").arg("-l").arg(&self.0).status();
                }
            }
        }
    }

    fn unescape_mountinfo(s: &str) -> String {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'\\'
                && i + 3 < b.len()
                && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
            {
                out.push(((b[i + 1] - b'0') << 6) | ((b[i + 2] - b'0') << 3) | (b[i + 3] - b'0'));
                i += 4;
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn mounts() -> Vec<PathBuf> {
        let text = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        text.lines()
            .filter_map(|l| l.split(' ').nth(4))
            .map(|m| PathBuf::from(unescape_mountinfo(m)))
            .collect()
    }

    fn is_mounted(p: &Path) -> bool {
        mounts().iter().any(|m| m == p)
    }

    struct Proc {
        name: &'static str,
        child: Child,
        stdin: Option<ChildStdin>,
        lines: Receiver<String>,
    }

    impl Proc {
        fn spawn(name: &'static str, bin: &Path, home: &Path, args: &[&str]) -> Self {
            let mut child = Command::new(bin)
                .args(args)
                .env("PROJ_HOME", home)
                .env("NO_COLOR", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap_or_else(|e| panic!("spawn {name}: {e}"));
            let stdout = child.stdout.take().expect("stdout");
            let stdin = child.stdin.take();
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    eprintln!("[{name}] {line}");
                    if tx.send(line).is_err() {
                        return;
                    }
                }
            });
            Self {
                name,
                child,
                stdin,
                lines: rx,
            }
        }

        fn alive(&mut self) -> bool {
            matches!(self.child.try_wait(), Ok(None))
        }

        fn wait_line(
            &mut self,
            what: &str,
            timeout: Duration,
            pred: impl Fn(&str) -> bool,
        ) -> String {
            let end = Instant::now() + timeout;
            loop {
                let left = end.saturating_duration_since(Instant::now());
                match self
                    .lines
                    .recv_timeout(left.min(Duration::from_millis(200)))
                {
                    Ok(l) if pred(&l) => return l,
                    Ok(_) => {}
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        assert!(
                            self.alive(),
                            "{} exited while waiting for {what}",
                            self.name
                        );
                        assert!(
                            Instant::now() < end,
                            "{} did not report {what} within {timeout:?}",
                            self.name
                        );
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        panic!("{} closed stdout while waiting for {what}", self.name)
                    }
                }
            }
        }

        fn quit(&mut self, timeout: Duration) {
            if let Some(mut i) = self.stdin.take() {
                let _ = i.write_all(b"quit\n");
            }
            let end = Instant::now() + timeout;
            while Instant::now() < end {
                if !self.alive() {
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            panic!("{} did not stop within {timeout:?} after quit", self.name);
        }
    }

    impl Drop for Proc {
        fn drop(&mut self) {
            if self.alive() {
                let _ = self.child.kill();
            }
            let _ = self.child.wait();
        }
    }

    fn run_proj(bin: &Path, home: &Path, args: &[&str]) -> String {
        let out = Command::new(bin)
            .args(args)
            .env("PROJ_HOME", home)
            .stdin(Stdio::null())
            .output()
            .expect("run proj");
        assert!(
            out.status.success(),
            "proj {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf-8 output")
            .trim()
            .to_owned()
    }

    fn eventually(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if f() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out after {timeout:?}: {what}");
    }

    fn read(p: &Path) -> Option<String> {
        fs::read_to_string(p).ok()
    }

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("free port")
            .port()
    }

    fn files_reported(l: &str) -> bool {
        l.starts_with("stats ")
            && l.split(' ')
                .any(|t| t.strip_prefix("files=").is_some_and(|v| v != "0"))
    }

    fn all_names(dir: &Path, out: &mut Vec<String>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            if is_dir && name != ".git" {
                all_names(&e.path(), out);
            }
            out.push(name);
        }
    }

    fn assert_no_strays(dir: &Path) {
        let mut names = Vec::new();
        all_names(dir, &mut names);
        for n in &names {
            assert!(
                !n.starts_with(".proj~"),
                "stray staging file {n} in {}",
                dir.display()
            );
            assert!(
                !(n.contains("conflict") && n != "conflict.txt"),
                "stray conflict copy {n} in {}",
                dir.display()
            );
            assert!(
                !n.ends_with(".orig") && !n.ends_with(".rej"),
                "stray merge leftover {n} in {}",
                dir.display()
            );
        }
    }

    fn errno(r: io::Result<impl Sized>) -> Option<i32> {
        r.err().and_then(|e| e.raw_os_error())
    }

    // under host rewrites only ECANCELED may reach the guest; once the host is quiet saves land, not refused on a stale view
    fn contention(proj: &Path, mnt: &Path) {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        };
        const NAMES: usize = 3;
        let name = |i: usize| format!("storm/s{}.txt", i % NAMES);
        fs::create_dir_all(proj.join("storm")).unwrap();
        for n in 0..NAMES {
            fs::write(proj.join(name(n)), "init\n").unwrap();
        }
        eventually("storm files on the guest", SYNC, || {
            (0..NAMES).all(|n| mnt.join(name(n)).exists())
        });
        let stop = Arc::new(AtomicBool::new(false));
        let saved = Arc::new(AtomicU64::new(0));
        let refused = Arc::new(AtomicU64::new(0));
        let bad = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut workers = Vec::new();
        for w in 0..12usize {
            let (stop, saved, refused, bad) =
                (stop.clone(), saved.clone(), refused.clone(), bad.clone());
            let mnt = mnt.to_path_buf();
            workers.push(thread::spawn(move || {
                let mut i = w;
                while !stop.load(Relaxed) {
                    i += 1;
                    let to = mnt.join(name(i));
                    let tmp = mnt.join(format!("{}.tmp{w}", name(i)));
                    if let Err(e) = fs::write(&tmp, format!("guest {w} save {i}\n")) {
                        bad.lock()
                            .unwrap()
                            .push(format!("write {}: {e}", tmp.display()));
                        continue;
                    }
                    match fs::rename(&tmp, &to) {
                        Ok(()) => {
                            saved.fetch_add(1, Relaxed);
                        }
                        Err(e) => {
                            let _ = fs::remove_file(&tmp);
                            if e.raw_os_error() == Some(libc::ECANCELED) {
                                refused.fetch_add(1, Relaxed);
                            } else {
                                bad.lock()
                                    .unwrap()
                                    .push(format!("rename {}: {e}", tmp.display()));
                            }
                        }
                    }
                }
            }));
        }
        {
            let (stop, bad, mnt) = (stop.clone(), bad.clone(), mnt.to_path_buf());
            workers.push(thread::spawn(move || {
                let mut i = 0;
                while !stop.load(Relaxed) {
                    i += 1;
                    match fs::read(mnt.join(name(i))) {
                        Err(e)
                            if e.kind() != io::ErrorKind::NotFound
                                && e.raw_os_error() != Some(libc::ESTALE) =>
                        {
                            bad.lock().unwrap().push(format!("read {}: {e}", name(i)));
                        }
                        _ => {}
                    }
                }
            }));
        }
        let end = Instant::now() + Duration::from_millis(500);
        let mut i = 0;
        while Instant::now() < end {
            i += 1;
            let to = proj.join(name(i));
            if i % 2 == 0 {
                fs::write(&to, format!("host {i}\n")).unwrap();
            } else {
                let tmp = proj.join(format!("storm/.host{}.tmp", i % NAMES));
                fs::write(&tmp, format!("host {i}\n")).unwrap();
                fs::rename(&tmp, &to).unwrap();
            }
        }
        thread::sleep(Duration::from_millis(500));
        let (s0, r0) = (saved.load(Relaxed), refused.load(Relaxed));
        thread::sleep(Duration::from_secs(1));
        let (s1, r1) = (saved.load(Relaxed) - s0, refused.load(Relaxed) - r0);
        stop.store(true, Relaxed);
        for w in workers {
            w.join().unwrap();
        }
        let bad = bad.lock().unwrap();
        assert!(
            bad.is_empty(),
            "errors other than ECANCELED under contention: {:?}",
            &bad[..bad.len().min(10)]
        );
        assert!(
            s1 > 0 && r1 * 2 < s1 + r1,
            "saves kept being refused after the host went quiet: {s1} saved, {r1} refused"
        );
        eventually("storm files agree", SYNC, || {
            (0..NAMES).all(|n| read(&proj.join(name(n))) == read(&mnt.join(name(n))))
        });
        fs::remove_dir_all(mnt.join("storm")).unwrap();
        eventually("storm gone on the host", SYNC, || {
            !proj.join("storm").exists()
        });
        assert_no_strays(proj);
        assert_no_strays(mnt);
    }

    // the length comes first, so a version cut short or padded shows
    fn sized(i: usize) -> String {
        let body = format!("{i:06}\n").repeat(1 + i * 37 % 900);
        format!("{:06} {body}", body.len())
    }

    fn whole(b: &[u8]) -> bool {
        let len = b.get(..6).and_then(|l| std::str::from_utf8(l).ok());
        len.and_then(|l| l.parse::<usize>().ok()) == b.len().checked_sub(7)
            && b[7..].chunks(7).all(|c| c == &b[7..14])
    }

    fn save_over(at: &Path, data: &str, mode: u32) {
        let tmp = at.with_extension("saving");
        fs::write(&tmp, data).unwrap();
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode)).unwrap();
        fs::rename(&tmp, at).unwrap();
    }

    // a file the host replaces is read whole, whoever reads it at the time and whether or not it may be written
    fn whole_files(proj: &Path, mnt: &Path) {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering::Relaxed},
        };
        for mode in [0o644, 0o444] {
            let name = format!("whole-{mode:o}.txt");
            let (h, g) = (proj.join(&name), mnt.join(&name));
            save_over(&h, &sized(1), mode);
            eventually("the first version", SYNC, || {
                read(&g).is_some_and(|s| s == sized(1))
            });
            for i in [900, 2] {
                save_over(&h, &sized(i), mode);
                let end = Instant::now() + SYNC;
                loop {
                    let got = fs::read(&g).unwrap();
                    assert!(whole(&got), "{name}: {} bytes of version {i}", got.len());
                    if got == sized(i).as_bytes() {
                        break;
                    }
                    assert!(Instant::now() < end, "{name}: version {i} never showed");
                    thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(fs::metadata(&g).unwrap().len(), sized(i).len() as u64);
            }
        }
        let (h, g) = (proj.join("whole-644.txt"), mnt.join("whole-644.txt"));
        let stop = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (stop, g) = (stop.clone(), g.clone());
                thread::spawn(move || {
                    let (mut reads, mut torn) = (0, 0);
                    while !stop.load(Relaxed) {
                        let mut f = fs::File::open(&g).unwrap();
                        let len = f.metadata().unwrap().len();
                        let mut b = Vec::new();
                        f.read_to_end(&mut b).unwrap();
                        reads += 1;
                        torn += u32::from(!whole(&b) || b.len() as u64 != len);
                    }
                    (reads, torn)
                })
            })
            .collect();
        for i in 3..70 {
            save_over(&h, &sized(i), 0o644);
            thread::sleep(Duration::from_millis(30));
        }
        stop.store(true, Relaxed);
        let seen: Vec<_> = readers.into_iter().map(|r| r.join().unwrap()).collect();
        assert!(
            seen.iter().all(|&(reads, torn)| reads > 20 && torn == 0),
            "(reads, torn): {seen:?}"
        );
    }

    // cargo makes target/ this way: the host hears of the folder and then that it is gone while it moves here
    fn quick_moves(proj: &Path, mnt: &Path) {
        for i in 0..150 {
            let d = mnt.join(format!("quick/{i}"));
            fs::create_dir_all(d.join("tmp")).unwrap();
            fs::write(d.join("tmp/TAG"), "tag\n").unwrap();
            fs::rename(d.join("tmp"), d.join("target")).unwrap();
            assert_eq!(read(&d.join("target/TAG")).as_deref(), Some("tag\n"), "{i}");

            fs::create_dir(d.join("a")).unwrap();
            fs::write(d.join("a/f"), sized(i)).unwrap();
            fs::rename(d.join("a"), d.join("b")).unwrap();
            assert_eq!(read(&d.join("b/f")), Some(sized(i)), "{i}");
            fs::remove_file(d.join("b/f")).unwrap();
            fs::write(d.join("b/f"), "again\n").unwrap();
        }
        eventually("the moved folders on the host", SYNC, || {
            (0..150).all(|i| {
                let d = proj.join(format!("quick/{i}"));
                read(&d.join("b/f")).is_some_and(|s| s == "again\n") && !d.join("target").exists()
            })
        });
        fs::remove_dir_all(mnt.join("quick")).unwrap();
    }

    // someone here writes, or goes on reading, a file at the very moment a change of the host's to it shows
    fn met_half_way(proj: &Path, mnt: &Path) {
        let add = |g: &Path, more: &str| {
            let mut f = fs::OpenOptions::new().append(true).open(g).unwrap();
            f.write_all(more.as_bytes()).unwrap();
        };
        let same = |i: usize, h: &Path, g: &Path, want: &str| {
            assert_eq!(read(g).as_deref(), Some(want), "{i}: here");
            eventually("the host to have it", SYNC, || {
                read(h).as_deref() == Some(want)
            });
        };
        for i in 0..60 {
            let at = |n: &str| (proj.join("half").join(n), mnt.join("half").join(n));
            let (hd, gd) = at(&i.to_string());
            let [(hb, gb), (hg, gg), (hr, gr)] = ["born", "grown", "read"].map(|n| {
                let p = format!("{i}/{n}");
                at(&p)
            });
            fs::create_dir_all(&gd).unwrap();
            fs::write(&gg, "x").unwrap();
            fs::write(&gr, "old").unwrap();
            eventually("the folder on the host", SYNC, || {
                read(&hg).as_deref() == Some("x") && read(&hr).as_deref() == Some("old")
            });

            // made there, and written over here as soon as it can be seen
            save_over(&hb, "from the host", 0o644);
            eventually("the host's file", SYNC, || gb.exists());
            fs::write(&gb, "mine").unwrap();
            same(i, &hb, &gb, "mine");

            // made longer there, and added to here
            save_over(&hg, "longer from the host ", 0o644);
            eventually("its new length", SYNC, || {
                fs::metadata(&gg).is_ok_and(|m| m.len() == 21)
            });
            add(&gg, "and here");
            same(i, &hg, &gg, "longer from the host and here");

            // replaced there while someone here has it open, which must not hold back anybody else
            let mut held = fs::File::open(&gr).unwrap();
            held.read_exact(&mut [0]).unwrap();
            save_over(&hr, "newer than the open one ", 0o644);
            eventually("the new version", SYNC, || {
                fs::metadata(&gr).is_ok_and(|m| m.len() == 24)
            });
            assert_eq!(read(&gr).as_deref(), Some("newer than the open one "));
            add(&gr, "+");
            same(i, &hr, &gr, "newer than the open one +");
            drop(held);
            assert!(hd.is_dir());
        }
        fs::remove_dir_all(mnt.join("half")).unwrap();
    }

    // a build on the guest has to notice a file that was only touched on the host
    fn touched_on_the_host(proj: &Path, mnt: &Path) {
        let (here, there) = (proj.join("touched.c"), mnt.join("touched.c"));
        fs::write(&here, "int x;\n").unwrap();
        eventually("the file", SYNC, || {
            read(&there).as_deref() == Some("int x;\n")
        });
        for ago in [86_400, 60] {
            let at = SystemTime::now() - Duration::from_secs(ago);
            let f = fs::File::options().write(true).open(&here).unwrap();
            f.set_modified(at).unwrap();
            drop(f);
            let at = fs::metadata(&here).unwrap().modified().unwrap();
            eventually("the date the host gave it", SYNC, || {
                fs::metadata(&there).unwrap().modified().unwrap() == at
            });
        }
        assert_eq!(read(&there).as_deref(), Some("int x;\n"));
    }

    // the kernel resizes no file that is being run, so a new build of it must not be read at the old one's length
    // what a folder has that is ignored is this guest's alone, and is found in it whatever name the host gives it
    fn ignored_in_a_renamed_folder(proj: &Path, mnt: &Path) {
        fs::create_dir_all(proj.join("pkg/sub")).unwrap();
        fs::write(proj.join("pkg/sub/kept"), "kept\n").unwrap();
        eventually("the folder", SYNC, || {
            mnt.join("pkg/sub/kept").exists() && !mnt.join("lib").exists()
        });
        for d in ["pkg/target", "pkg/sub/target"] {
            fs::create_dir(mnt.join(d)).unwrap();
            fs::write(mnt.join(d).join("out"), d).unwrap();
            assert!(!proj.join(d).exists(), "{d} is ignored");
        }
        fs::rename(proj.join("pkg"), proj.join("lib")).unwrap();
        for d in ["target", "sub/target"] {
            let (was, out) = (format!("pkg/{d}"), mnt.join("lib").join(d).join("out"));
            eventually("the ignored file", SYNC, || {
                read(&out).as_deref() == Some(was.as_str())
            });
        }
        eventually("the old name to go", SYNC, || !mnt.join("pkg").exists());
        fs::write(mnt.join("lib/target/more"), "more").unwrap();
        fs::remove_dir_all(mnt.join("lib")).unwrap();
        eventually("the folder to go", SYNC, || !proj.join("lib").exists());
    }

    fn rebuilt_while_it_runs(proj: &Path, mnt: &Path) {
        let (h, g) = (proj.join("tool"), mnt.join("tool"));
        let bash = fs::read("/bin/bash").unwrap();
        let build = |extra: usize| {
            let tmp = h.with_extension("building");
            let mut b = bash.clone();
            b.resize(bash.len() + extra, 7);
            fs::write(&tmp, &b).unwrap();
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
            fs::rename(&tmp, &h).unwrap();
            b
        };
        let first = build(0);
        eventually("the tool", SYNC, || fs::read(&g).is_ok_and(|b| b == first));
        let mut old = Command::new(&g)
            .args(["-c", "read x"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(100));
        for extra in [70_000, 3] {
            let new = build(extra);
            eventually("the new build", SYNC, || {
                fs::metadata(&g).is_ok_and(|m| m.len() == new.len() as u64)
                    && fs::read(&g).is_ok_and(|b| b == new)
            });
            let ran = Command::new(&g).args(["-c", "exit 7"]).status().unwrap();
            assert_eq!(ran.code(), Some(7));
        }
        assert!(old.try_wait().unwrap().is_none(), "the old one stopped");
        drop(old.stdin.take());
        old.wait().unwrap();
        fs::remove_file(&g).unwrap();
        eventually("the tool to go", SYNC, || !h.exists());
    }

    fn write_project(proj: &Path) {
        fs::create_dir_all(proj.join("src")).unwrap();
        fs::create_dir_all(proj.join(".git/objects")).unwrap();
        fs::create_dir_all(proj.join(".git/refs/heads")).unwrap();
        fs::write(proj.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            proj.join(".git/config"),
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n",
        )
        .unwrap();
        fs::write(proj.join(".gitignore"), "target/\n").unwrap();
        fs::write(proj.join("README.md"), "hello from host\n").unwrap();
        fs::write(proj.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        fs::write(proj.join("merge.txt"), "a\nb\nc\nd\ne\nf\ng\nh\n").unwrap();
        fs::write(proj.join("conflict.txt"), "one\n").unwrap();
        fs::write(proj.join("atomic.txt"), "v1\n").unwrap();
    }

    pub fn run() {
        let Some(bin) = std::env::var_os("PROJ_BIN").map(PathBuf::from) else {
            eprintln!("skip: set PROJ_BIN to a built proj binary to run the FUSE integration test");
            return;
        };
        let bin =
            fs::canonicalize(&bin).unwrap_or_else(|e| panic!("PROJ_BIN {}: {e}", bin.display()));
        assert!(
            Path::new("/dev/fuse").exists(),
            "/dev/fuse is missing; load the fuse module"
        );

        let tmp = TempDir::new();
        let proj = tmp.0.join("proj");
        let host_home = tmp.0.join("host-home");
        let guest_home = tmp.0.join("guest-home");
        let mnt = tmp.0.join("mnt");
        let _unmount = Unmount(mnt.clone());
        write_project(&proj);

        let hk = run_proj(&bin, &host_home, &["key", "show", "--export"]);
        let gk = run_proj(&bin, &guest_home, &["key", "show", "--export"]);
        assert!(hk.starts_with("proj-pub3:"), "host key {hk:?}");
        assert_ne!(hk, gk);
        run_proj(
            &bin,
            &host_home,
            &["trust", "add", &gk, "--role", "guest", "--name", "it-guest"],
        );
        run_proj(
            &bin,
            &guest_home,
            &["trust", "add", &hk, "--role", "host", "--name", "it-host"],
        );

        let addr = format!("127.0.0.1:{}", free_port());
        let proj_s = proj.to_str().unwrap().to_owned();
        let mnt_s = mnt.to_str().unwrap().to_owned();
        let host_args = [
            "--no-tui",
            "host",
            proj_s.as_str(),
            "--listen",
            addr.as_str(),
            "--no-pair",
            "--no-mdns",
        ];
        let mut host = Proc::spawn("host", &bin, &host_home, &host_args);
        host.wait_line("an indexed project", START, files_reported);
        thread::sleep(Duration::from_millis(500));

        let mut guest = Proc::spawn(
            "guest",
            &bin,
            &guest_home,
            &[
                "--no-tui",
                "join",
                mnt_s.as_str(),
                "--connect",
                addr.as_str(),
                "--host",
                "it-host",
            ],
        );
        let end = Instant::now() + START;
        while !is_mounted(&mnt) {
            assert!(guest.alive(), "guest exited before mounting");
            assert!(
                Instant::now() < end,
                "mount did not appear within {START:?}"
            );
            thread::sleep(Duration::from_millis(100));
        }
        eventually("README visible on the guest", SYNC, || {
            mnt.join("README.md").exists()
        });

        // reads
        assert_eq!(
            read(&mnt.join("README.md")).as_deref(),
            Some("hello from host\n")
        );
        assert_eq!(
            read(&mnt.join("src/lib.rs")).as_deref(),
            Some("pub fn f() {}\n")
        );

        // create and write on the guest reaches the host
        fs::write(mnt.join("new.txt"), "from guest\n").unwrap();
        eventually("guest file on the host", SYNC, || {
            read(&proj.join("new.txt")).as_deref() == Some("from guest\n")
        });

        // atomic save: write a temp file and rename it over the destination
        assert_eq!(read(&mnt.join("atomic.txt")).as_deref(), Some("v1\n"));
        fs::write(mnt.join(".atomic.txt.tmp"), "v2\n").unwrap();
        fs::rename(mnt.join(".atomic.txt.tmp"), mnt.join("atomic.txt")).unwrap();
        eventually("atomic save on the host", SYNC, || {
            read(&proj.join("atomic.txt")).as_deref() == Some("v2\n")
        });
        eventually("temp name gone on the host", SYNC, || {
            !proj.join(".atomic.txt.tmp").exists()
        });
        assert_eq!(read(&mnt.join("atomic.txt")).as_deref(), Some("v2\n"));

        // concurrent edits on different lines merge cleanly
        assert_eq!(
            read(&mnt.join("merge.txt")).as_deref(),
            Some("a\nb\nc\nd\ne\nf\ng\nh\n")
        );
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(mnt.join("merge.txt"))
            .unwrap();
        f.write_at(b"A", 0).unwrap();
        fs::write(proj.join("merge.txt"), "a\nb\nc\nd\ne\nf\ng\nH\n").unwrap();
        fs::write(proj.join("sync1.txt"), "1\n").unwrap();
        eventually("host change pushed before the merge", SYNC, || {
            mnt.join("sync1.txt").exists()
        });
        f.sync_all().expect("a clean merge commits");
        drop(f);
        eventually("merged result on the host", SYNC, || {
            read(&proj.join("merge.txt")).as_deref() == Some("A\nb\nc\nd\ne\nf\ng\nH\n")
        });

        // overlapping edits: the later guest edit is refused with ECANCELED and leaves nothing behind
        assert_eq!(read(&mnt.join("conflict.txt")).as_deref(), Some("one\n"));
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(mnt.join("conflict.txt"))
            .unwrap();
        f.set_len(0).unwrap();
        f.write_at(b"guest\n", 0).unwrap();
        fs::write(proj.join("conflict.txt"), "host\n").unwrap();
        fs::write(proj.join("sync2.txt"), "2\n").unwrap();
        eventually("host change pushed before the refusal", SYNC, || {
            mnt.join("sync2.txt").exists()
        });
        assert_eq!(
            errno(f.sync_all()),
            Some(libc::ECANCELED),
            "a conflicting commit must fail with ECANCELED"
        );
        drop(f);
        thread::sleep(Duration::from_millis(500));
        assert_eq!(
            read(&proj.join("conflict.txt")).as_deref(),
            Some("host\n"),
            "the host copy wins"
        );
        eventually("guest shows the host copy after refusal", SYNC, || {
            read(&mnt.join("conflict.txt")).as_deref() == Some("host\n")
        });
        assert_no_strays(&proj);
        assert_no_strays(&mnt);

        // a refused edit that grew the file past the host copy must not leave the guest's length behind
        fs::write(proj.join("grow.txt"), "one\n").unwrap();
        eventually("grow.txt on the guest", SYNC, || {
            read(&mnt.join("grow.txt")).as_deref() == Some("one\n")
        });
        let f = fs::OpenOptions::new()
            .write(true)
            .open(mnt.join("grow.txt"))
            .unwrap();
        fs::write(proj.join("grow.txt"), "host\n").unwrap();
        fs::write(proj.join("sync3.txt"), "3\n").unwrap();
        eventually(
            "host change pushed before the growing refusal",
            SYNC,
            || mnt.join("sync3.txt").exists(),
        );
        f.write_at(b"a much longer guest line\n", 0).unwrap();
        assert_eq!(errno(f.sync_all()), Some(libc::ECANCELED));
        drop(f);
        eventually(
            "guest shows the host copy after a growing refusal",
            SYNC,
            || read(&mnt.join("grow.txt")).as_deref() == Some("host\n"),
        );
        assert_eq!(read(&proj.join("grow.txt")).as_deref(), Some("host\n"));
        assert_no_strays(&proj);
        assert_no_strays(&mnt);

        // requests overtake bulk chunks on the link, yet the host must see the temp before the rename naming it
        for i in 0..4u8 {
            fs::write(mnt.join(format!("bulk{i}.bin")), vec![b'0' + i; 8 << 20]).unwrap();
            let body = vec![b'a' + i; 256 << 10];
            fs::write(mnt.join(".saved.bin.tmp"), &body).unwrap();
            fs::rename(mnt.join(".saved.bin.tmp"), mnt.join("saved.bin"))
                .expect("rename of a just-written temp");
            eventually("saved.bin on the host", SYNC, || {
                fs::read(proj.join("saved.bin")).is_ok_and(|b| b == body)
            });
            assert!(!proj.join(".saved.bin.tmp").exists());
            fs::remove_file(mnt.join(format!("bulk{i}.bin"))).unwrap();
        }
        assert_no_strays(&proj);
        assert_no_strays(&mnt);

        // ignored paths stay on the guest
        fs::create_dir(mnt.join("target")).unwrap();
        fs::write(mnt.join("target/out.o"), "obj").unwrap();
        assert_eq!(read(&mnt.join("target/out.o")).as_deref(), Some("obj"));
        thread::sleep(Duration::from_secs(1));
        assert!(
            !proj.join("target").exists(),
            "an ignored directory reached the host"
        );

        // .git modes lack write bits, so default_permissions gives a non-root writer EACCES before proj's EROFS check
        assert_eq!(
            read(&mnt.join(".git/HEAD")).as_deref(),
            Some("ref: refs/heads/main\n")
        );
        let ro = if std::os::unix::fs::MetadataExt::uid(&fs::metadata(&proj).unwrap()) == 0 {
            libc::EROFS
        } else {
            libc::EACCES
        };
        assert_eq!(
            errno(
                fs::OpenOptions::new()
                    .write(true)
                    .open(mnt.join(".git/HEAD"))
            ),
            Some(ro)
        );
        assert_eq!(errno(fs::write(mnt.join(".git/new"), "x")), Some(ro));
        assert!(!proj.join(".git/new").exists());

        // host edits raise inotify events inside the mount
        let w = inotify::Watch::new(&mnt).expect("inotify watch on the mount");
        fs::write(proj.join("watched.txt"), "w\n").unwrap();
        assert!(
            w.wait_for(
                "watched.txt",
                libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE,
                SYNC
            ),
            "no create event on the guest for a host-created file"
        );
        fs::write(proj.join("README.md"), "hello again\n").unwrap();
        assert!(
            w.wait_for(
                "README.md",
                libc::IN_MODIFY | libc::IN_CLOSE_WRITE | libc::IN_ATTRIB,
                SYNC
            ),
            "no modify event on the guest for a host edit"
        );
        eventually("guest reads the host edit", SYNC, || {
            read(&mnt.join("README.md")).as_deref() == Some("hello again\n")
        });

        contention(&proj, &mnt);
        whole_files(&proj, &mnt);
        quick_moves(&proj, &mnt);
        met_half_way(&proj, &mnt);
        rebuilt_while_it_runs(&proj, &mnt);
        touched_on_the_host(&proj, &mnt);
        ignored_in_a_renamed_folder(&proj, &mnt);

        // host restart: cached reads keep working, then the guest reconnects and catches up
        host.quit(SYNC);
        drop(host);
        assert_eq!(
            read(&mnt.join("README.md")).as_deref(),
            Some("hello again\n"),
            "cached read while the host is down"
        );
        fs::write(proj.join("after_restart.txt"), "back\n").unwrap();
        let mut host = Proc::spawn("host", &bin, &host_home, &host_args);
        host.wait_line("an indexed project after restart", START, files_reported);
        eventually("guest catches up after the host restart", RECONNECT, || {
            read(&mnt.join("after_restart.txt")).as_deref() == Some("back\n")
        });
        fs::write(proj.join("live_again.txt"), "live\n").unwrap();
        eventually("live pushes after reconnect", SYNC, || {
            read(&mnt.join("live_again.txt")).as_deref() == Some("live\n")
        });

        guest.quit(SYNC);
        eventually("unmounted after guest quit", SYNC, || !is_mounted(&mnt));
        host.quit(SYNC);
        assert_no_strays(&proj);
    }

    const EXIT_AUTH: i32 = 4;
    const SAS_ALPHABET: &str = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

    impl Proc {
        fn say(&mut self, cmd: &str) {
            let name = self.name;
            let i = self.stdin.as_mut().expect("stdin still open");
            i.write_all(format!("{cmd}\n").as_bytes())
                .and_then(|()| i.flush())
                .unwrap_or_else(|e| panic!("send '{cmd}' to {name}: {e}"));
        }

        fn exit_code(&mut self, timeout: Duration) -> Option<i32> {
            let end = Instant::now() + timeout;
            loop {
                if let Some(st) = self.child.try_wait().expect("try_wait") {
                    return st.code();
                }
                assert!(
                    Instant::now() < end,
                    "{} did not exit within {timeout:?}",
                    self.name
                );
                thread::sleep(Duration::from_millis(50));
            }
        }

        // like exit_code, but fails if the mount ever appears on the way
        fn exit_code_unmounted(&mut self, mnt: &Path, timeout: Duration) -> Option<i32> {
            let end = Instant::now() + timeout;
            loop {
                assert!(
                    !is_mounted(mnt),
                    "{} mounted {} although it was refused",
                    self.name,
                    mnt.display()
                );
                if let Some(st) = self.child.try_wait().expect("try_wait") {
                    return st.code();
                }
                assert!(
                    Instant::now() < end,
                    "{} did not exit within {timeout:?}",
                    self.name
                );
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    fn field(line: &str, key: &str) -> Option<String> {
        line.split(' ')
            .skip(1)
            .find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
            .map(str::to_owned)
    }

    fn wait_mount(p: &mut Proc, mnt: &Path) {
        let end = Instant::now() + START;
        while !is_mounted(mnt) {
            assert!(p.alive(), "{} exited before mounting", p.name);
            assert!(
                Instant::now() < end,
                "{} did not mount within {START:?}",
                p.name
            );
            thread::sleep(Duration::from_millis(100));
        }
        eventually("README visible through the mount", SYNC, || {
            mnt.join("README.md").exists()
        });
        assert_eq!(
            read(&mnt.join("README.md")).as_deref(),
            Some("hello from host\n"),
            "host file read through the {} mount",
            p.name
        );
    }

    fn join(bin: &Path, home: &Path, mnt: &Path, addr: &str, label: &'static str) -> Proc {
        Proc::spawn(
            label,
            bin,
            home,
            &[
                "--no-tui",
                "join",
                mnt.to_str().unwrap(),
                "--connect",
                addr,
                "--name",
                label,
            ],
        )
    }

    // the sas on both sides, after checking they agree and look like a code
    fn pairing_codes(host: &mut Proc, guest: &mut Proc) -> String {
        let h = host.wait_line("a pairing prompt", START, |l| {
            l.starts_with("pairing ") && l.contains(" sas=")
        });
        let g = guest.wait_line("a verification code", START, |l| {
            l.starts_with("peer ") && l.contains(" state=pairing")
        });
        let hs = field(&h, "sas").expect("host sas");
        let gs = field(&g, "sas").expect("guest sas");
        assert_eq!(hs, gs, "host and guest show different verification codes");
        assert_eq!(hs.len(), 9, "sas {hs:?}");
        for (i, c) in hs.chars().enumerate() {
            if i == 4 {
                assert_eq!(c, '-', "sas {hs:?}");
            } else {
                assert!(SAS_ALPHABET.contains(c), "sas {hs:?}");
            }
        }
        hs
    }

    fn fingerprint(bin: &Path, home: &Path) -> String {
        run_proj(bin, home, &["key", "show", "--fingerprint"])
    }

    // (role, fpr, name) for each trusted peer; an empty store exits 6
    fn trusted(bin: &Path, home: &Path) -> Vec<(String, String, String)> {
        let out = Command::new(bin)
            .args(["trust", "list"])
            .env("PROJ_HOME", home)
            .stdin(Stdio::null())
            .output()
            .expect("run proj trust list");
        match out.status.code() {
            Some(0) => String::from_utf8(out.stdout)
                .expect("utf-8 output")
                .lines()
                .filter_map(|l| {
                    let mut it = l.split_whitespace();
                    Some((
                        it.next()?.to_owned(),
                        it.next()?.to_owned(),
                        it.next()?.to_owned(),
                    ))
                })
                .collect(),
            Some(6) => Vec::new(),
            c => panic!(
                "proj trust list exited {c:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            ),
        }
    }

    fn trusts(bin: &Path, home: &Path, fpr: &str) -> bool {
        trusted(bin, home).iter().any(|(_, f, _)| f == fpr)
    }

    fn mode(p: &Path) -> u32 {
        fs::metadata(p)
            .unwrap_or_else(|e| panic!("{}: {e}", p.display()))
            .permissions()
            .mode()
            & 0o777
    }

    fn assert_private_store(home: &Path) {
        let cfg = home.join("config");
        assert_eq!(mode(&cfg), 0o700, "{}", cfg.display());
        for f in ["identity", "peers"] {
            assert_eq!(mode(&cfg.join(f)), 0o600, "{}", cfg.join(f).display());
        }
    }

    // a raw client speaking garbage; with expect_close the host must hang up well before its 10s handshake timeout
    fn probe(addr: &str, bytes: &[u8], expect_close: bool) {
        let mut s = TcpStream::connect(addr).expect("probe connect");
        let _ = s.write_all(bytes);
        if expect_close {
            let wait = Duration::from_secs(5);
            s.set_read_timeout(Some(wait)).unwrap();
            let end = Instant::now() + wait;
            let mut buf = [0u8; 512];
            loop {
                match s.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        panic!("host kept a malformed handshake {bytes:02x?} open")
                    }
                    Err(_) => break,
                }
                assert!(Instant::now() < end, "host kept a malformed handshake open");
            }
        }
    }

    pub fn run_pairing() {
        let Some(bin) = std::env::var_os("PROJ_BIN").map(PathBuf::from) else {
            eprintln!("skip: set PROJ_BIN to a built proj binary to run the FUSE pairing test");
            return;
        };
        let bin =
            fs::canonicalize(&bin).unwrap_or_else(|e| panic!("PROJ_BIN {}: {e}", bin.display()));
        assert!(
            Path::new("/dev/fuse").exists(),
            "/dev/fuse is missing; load the fuse module"
        );

        let tmp = TempDir::new();
        let proj = tmp.0.join("proj");
        let host_home = tmp.0.join("host-home");
        let homes: Vec<PathBuf> = (1..=4).map(|i| tmp.0.join(format!("g{i}-home"))).collect();
        let mnts: Vec<PathBuf> = (1..=4).map(|i| tmp.0.join(format!("mnt{i}"))).collect();
        let _unmounts: Vec<Unmount> = mnts.iter().cloned().map(Unmount).collect();
        write_project(&proj);

        let addr = format!("127.0.0.1:{}", free_port());
        let proj_s = proj.to_str().unwrap().to_owned();
        let host_args = [
            "--no-tui",
            "host",
            proj_s.as_str(),
            "--listen",
            addr.as_str(),
            "--no-mdns",
        ];
        let mut host = Proc::spawn("host", &bin, &host_home, &host_args);
        host.wait_line("an indexed project", START, files_reported);
        thread::sleep(Duration::from_millis(500));

        // tampered handshakes: oversized length, bad mode, garbage noise, a forged reject, truncation
        let mut big = vec![1u8, 0xff, 0xff];
        big.extend(std::iter::repeat_n(0x41, 64));
        probe(&addr, &big, true);
        let mut bad_mode = vec![0x7fu8];
        bad_mode.extend(std::iter::repeat_n(0xa5, 4096));
        probe(&addr, &bad_mode, true);
        let mut resume = vec![2u8, 0x04, 0x00];
        resume.extend((0..1024u32).map(|i| (i * 31 + 7) as u8));
        probe(&addr, &resume, true);
        probe(&addr, &[2, 0, 0, 9], true);
        let mut eph = vec![1u8, 0x00, 0x20];
        eph.extend((0..32u8).map(|i| i.wrapping_mul(13)));
        probe(&addr, &eph, false);
        probe(&addr, &[2, 0x04], false);
        probe(&addr, &[], false);
        thread::sleep(Duration::from_millis(500));
        assert!(host.alive(), "the host died on a malformed handshake");

        // first contact: xx pairing with matching codes on both sides
        let (g1, m1) = (&homes[0], &mnts[0]);
        let mut guest = join(&bin, g1, m1, &addr, "it-guest1");
        pairing_codes(&mut host, &mut guest);
        assert!(!is_mounted(m1), "mounted before pairing was confirmed");
        host.say("accept");
        guest.say("confirm yes");
        wait_mount(&mut guest, m1);

        let hf = fingerprint(&bin, &host_home);
        let g1f = fingerprint(&bin, g1);
        assert!(
            trusted(&bin, &host_home)
                .iter()
                .any(|(r, f, n)| r == "guest" && *f == g1f && n == "it-guest1"),
            "host does not trust the paired guest"
        );
        assert!(
            trusted(&bin, g1)
                .iter()
                .any(|(r, f, _)| r == "host" && *f == hf),
            "guest does not trust the paired host"
        );
        assert_private_store(&host_home);
        assert_private_store(g1);

        // both restart; the guest resumes through trust without any pairing step
        guest.quit(SYNC);
        eventually("unmounted after guest quit", SYNC, || !is_mounted(m1));
        host.quit(SYNC);
        drop(guest);
        drop(host);
        let mut host = Proc::spawn("host", &bin, &host_home, &host_args);
        host.wait_line("an indexed project after restart", START, files_reported);
        thread::sleep(Duration::from_millis(500));
        let mut guest = join(&bin, g1, m1, &addr, "it-guest1");
        wait_mount(&mut guest, m1);
        let live = host.wait_line("the resumed guest live", START, |l| {
            l.starts_with("peer ") && l.contains(" name=it-guest1 ") && l.contains(" state=live")
        });
        let g1_id = field(&live, "id").expect("peer id");

        // a guest the host rejects never mounts and leaves no trust behind
        let (g2, m2) = (&homes[1], &mnts[1]);
        let mut rejected = join(&bin, g2, m2, &addr, "it-guest2");
        pairing_codes(&mut host, &mut rejected);
        host.say("reject");
        assert_eq!(
            rejected.exit_code_unmounted(m2, RECONNECT),
            Some(EXIT_AUTH),
            "a rejected guest must exit with the auth code"
        );
        host.wait_line("the pairing prompt closed", SYNC, |l| {
            l == "pairing state=closed"
        });
        let g2f = fingerprint(&bin, g2);
        assert!(
            !trusts(&bin, &host_home, &g2f),
            "host trusts a rejected guest"
        );
        assert!(
            trusted(&bin, g2).is_empty(),
            "a rejected guest stored trust"
        );

        // a guest that declines the code, even after the host accepted, leaves no trust either side
        let (g3, m3) = (&homes[2], &mnts[2]);
        let mut declined = join(&bin, g3, m3, &addr, "it-guest3");
        pairing_codes(&mut host, &mut declined);
        host.say("accept");
        declined.say("confirm no");
        assert_eq!(
            declined.exit_code_unmounted(m3, RECONNECT),
            Some(EXIT_AUTH),
            "a declined pairing must exit with the auth code"
        );
        host.wait_line("the pairing prompt closed", SYNC, |l| {
            l == "pairing state=closed"
        });
        let g3f = fingerprint(&bin, g3);
        assert!(
            !trusts(&bin, &host_home, &g3f),
            "host trusts a declined guest"
        );
        assert!(
            trusted(&bin, g3).is_empty(),
            "a declined guest stored trust"
        );
        assert!(host.alive());

        // revoke from the host session drops the live guest and refuses its reconnect
        host.say(&format!("revoke {g1_id}"));
        assert_eq!(
            guest.exit_code(RECONNECT),
            Some(EXIT_AUTH),
            "a revoked guest must exit with the auth code"
        );
        eventually("unmounted after revoke", SYNC, || !is_mounted(m1));
        assert!(
            !trusts(&bin, &host_home, &g1f),
            "revoke left the guest trusted"
        );
        let mut again = join(&bin, g1, m1, &addr, "it-guest1");
        assert_eq!(
            again.exit_code_unmounted(m1, RECONNECT),
            Some(EXIT_AUTH),
            "a revoked guest must not reconnect"
        );

        // proj forget against the running host does the same
        let (g4, m4) = (&homes[3], &mnts[3]);
        let mut fourth = join(&bin, g4, m4, &addr, "it-guest4");
        pairing_codes(&mut host, &mut fourth);
        host.say("accept");
        fourth.say("confirm yes");
        wait_mount(&mut fourth, m4);
        let g4f = fingerprint(&bin, g4);
        assert!(trusts(&bin, &host_home, &g4f));
        run_proj(&bin, &host_home, &["forget", "it-guest4"]);
        assert_eq!(
            fourth.exit_code(RECONNECT),
            Some(EXIT_AUTH),
            "a forgotten guest must exit with the auth code"
        );
        eventually("unmounted after forget", SYNC, || !is_mounted(m4));
        assert!(
            !trusts(&bin, &host_home, &g4f),
            "forget left the guest trusted"
        );
        let mut again = join(&bin, g4, m4, &addr, "it-guest4");
        assert_eq!(
            again.exit_code_unmounted(m4, RECONNECT),
            Some(EXIT_AUTH),
            "a forgotten guest must not reconnect"
        );

        // proj forget on the guest ends its live session the same way
        let (g2, m2) = (&homes[1], &mnts[1]);
        let mut second = join(&bin, g2, m2, &addr, "it-guest2");
        pairing_codes(&mut host, &mut second);
        host.say("accept");
        second.say("confirm yes");
        wait_mount(&mut second, m2);
        assert!(trusts(&bin, g2, &hf));
        run_proj(&bin, g2, &["forget", &hf]);
        assert_eq!(
            second.exit_code(SYNC),
            Some(EXIT_AUTH),
            "a guest that forgot its host must exit with the auth code"
        );
        eventually("unmounted after the guest forgot", SYNC, || !is_mounted(m2));
        assert!(!trusts(&bin, g2, &hf), "forget left the host trusted");

        assert!(host.alive(), "host stopped during the pairing scenarios");
        host.quit(SYNC);
    }

    #[allow(unsafe_code)]
    mod inotify {
        use std::{
            ffi::CString,
            fs::File,
            io::{self, Read},
            os::{
                fd::{FromRawFd, OwnedFd},
                unix::ffi::OsStrExt,
            },
            path::Path,
            thread,
            time::{Duration, Instant},
        };

        const HDR: usize = 16;

        pub struct Watch {
            file: File,
        }

        impl Watch {
            pub fn new(dir: &Path) -> io::Result<Self> {
                // safety: inotify_init1 takes only flags and returns a new descriptor or -1.
                let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                // safety: fd was just returned by inotify_init1 and nothing else owns it.
                let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                let c = CString::new(dir.as_os_str().as_bytes())
                    .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
                let mask = libc::IN_CREATE
                    | libc::IN_MODIFY
                    | libc::IN_CLOSE_WRITE
                    | libc::IN_MOVED_TO
                    | libc::IN_ATTRIB
                    | libc::IN_DELETE;
                // safety: c is a valid nul-terminated path and fd is an open inotify descriptor owned above.
                let wd = unsafe { libc::inotify_add_watch(fd, c.as_ptr(), mask) };
                if wd < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Self {
                    file: File::from(owned),
                })
            }

            pub fn wait_for(&self, name: &str, mask: u32, timeout: Duration) -> bool {
                let end = Instant::now() + timeout;
                let mut buf = vec![0u8; 64 << 10];
                while Instant::now() < end {
                    match (&self.file).read(&mut buf) {
                        Ok(n) => {
                            let mut off = 0;
                            while off + HDR <= n {
                                let word = |at: usize| {
                                    u32::from_ne_bytes([
                                        buf[at],
                                        buf[at + 1],
                                        buf[at + 2],
                                        buf[at + 3],
                                    ])
                                };
                                let ev_mask = word(off + 4);
                                let len = word(off + 12) as usize;
                                let raw = &buf[off + HDR..(off + HDR + len).min(n)];
                                let ev_name = raw.split(|&b| b == 0).next().unwrap_or_default();
                                if ev_mask & mask != 0 && ev_name == name.as_bytes() {
                                    return true;
                                }
                                off += HDR + len;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(20))
                        }
                        Err(_) => return false,
                    }
                }
                false
            }
        }
    }
}
