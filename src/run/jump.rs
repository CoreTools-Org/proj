// jumping from a problem to its source: a snippet read from the file, or the location in a GUI editor

use super::ansi;
use std::{
    fs,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

const FILE_MAX: u64 = 4 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snippet {
    pub file: PathBuf,
    // line number of lines[0]
    pub first: u32,
    pub lines: Vec<String>,
    pub hit: u32,
    pub col: Option<u32>,
}

fn resolve(base: &Path, file: &str) -> PathBuf {
    let f = file.strip_prefix("file://").unwrap_or(file);
    let p = Path::new(f);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

// `ctx` lines either side of `line`; paths are taken relative to `base`, the directory the command ran in
pub fn snippet(
    base: &Path,
    file: &str,
    line: u32,
    col: Option<u32>,
    ctx: u32,
) -> io::Result<Snippet> {
    let line = line.max(1);
    let path = resolve(base, file);
    let mut raw = Vec::new();
    // the path comes from command output: a fifo or device must not block or be read
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    f.take(FILE_MAX).read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let first = line.saturating_sub(ctx).max(1);
    let last = line.saturating_add(ctx);
    let lines: Vec<String> = text
        .lines()
        .enumerate()
        .skip(first as usize - 1)
        .take((last - first + 1) as usize)
        .map(|(_, l)| ansi::clean(l))
        .collect();
    if lines.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("{} has no line {line}", path.display()),
        ));
    }
    Ok(Snippet {
        file: path,
        first,
        lines,
        hit: line,
        col,
    })
}

// editors that open at a position, and the arguments that do it
pub fn editor_args(
    editor: &str,
    file: &str,
    line: u32,
    col: Option<u32>,
) -> Option<(String, Vec<String>)> {
    let mut words = editor.split_whitespace();
    let prog = words.next()?;
    let name = Path::new(prog).file_name().and_then(|n| n.to_str())?;
    let at = match col {
        Some(c) => format!("{file}:{line}:{c}"),
        None => format!("{file}:{line}"),
    };
    let mut args: Vec<String> = words.map(str::to_owned).collect();
    match name {
        "code" | "cursor" => args.extend(["-g".to_owned(), at]),
        "zed" | "subl" => args.push(at),
        "idea" | "fleet" => args.extend(["--line".to_owned(), line.to_string(), file.to_owned()]),
        _ => return None,
    }
    Some((prog.to_owned(), args))
}

// true when a GUI editor from $VISUAL or $EDITOR was started on the location
pub fn open_in_editor(base: &Path, file: &str, line: u32, col: Option<u32>) -> bool {
    let path = resolve(base, file).display().to_string();
    for var in ["VISUAL", "EDITOR"] {
        let Ok(editor) = std::env::var(var) else {
            continue;
        };
        let Some((prog, args)) = editor_args(&editor, &path, line, col) else {
            continue;
        };
        let child = Command::new(prog)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut c) = child {
            // reaped off-thread so the editor never lingers as a zombie
            let _ = thread::Builder::new()
                .name("proj-run-editor".into())
                .spawn(move || {
                    let _ = c.wait();
                });
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("proj-jump-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn snippet_shows_context_around_the_line() {
        let d = scratch("ctx");
        fs::write(d.join("a.rs"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n").unwrap();
        let s = snippet(&d, "a.rs", 5, Some(2), 2).unwrap();
        assert_eq!((s.first, s.hit, s.col), (3, 5, Some(2)));
        assert_eq!(s.lines, vec!["3", "4", "5", "6", "7"]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn snippet_clamps_at_both_ends_of_the_file() {
        let d = scratch("clamp");
        fs::write(d.join("a.rs"), "a\nb\nc\n").unwrap();
        let s = snippet(&d, "a.rs", 1, None, 2).unwrap();
        assert_eq!((s.first, s.lines.len()), (1, 3));
        let s = snippet(&d, "a.rs", 3, None, 2).unwrap();
        assert_eq!((s.first, s.lines.len()), (1, 3));
        assert!(snippet(&d, "a.rs", 40, None, 2).is_err());
        assert!(snippet(&d, "missing.rs", 1, None, 2).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_fifo_or_directory_is_refused_without_blocking() {
        let d = scratch("special");
        fs::create_dir_all(d.join("dir.rs")).unwrap();
        assert_eq!(
            snippet(&d, "dir.rs", 1, None, 2).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(
            Command::new("mkfifo")
                .arg(d.join("pipe.rs"))
                .status()
                .unwrap()
                .success()
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let base = d.clone();
        thread::spawn(move || {
            let _ = tx.send(snippet(&base, "pipe.rs", 1, None, 2).map_err(|e| e.kind()));
        });
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("reading a fifo blocked");
        assert_eq!(got.unwrap_err(), io::ErrorKind::InvalidInput);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn snippet_lines_are_cleaned_for_the_terminal() {
        let d = scratch("clean");
        fs::write(d.join("a.rs"), "\tindent\x1b[31m red\n").unwrap();
        let s = snippet(&d, "a.rs", 1, None, 0).unwrap();
        assert_eq!(s.lines, vec!["    indent[31m red"]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn absolute_and_file_url_paths_are_not_rebased() {
        let d = scratch("abs");
        fs::write(d.join("a.rs"), "x\n").unwrap();
        let url = format!("file://{}", d.join("a.rs").display());
        assert_eq!(
            snippet(Path::new("/elsewhere"), &url, 1, None, 0)
                .unwrap()
                .lines,
            vec!["x"]
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn gui_editors_get_their_position_syntax() {
        let args = |e: &str| editor_args(e, "/p/a.rs", 12, Some(5));
        assert_eq!(
            args("code"),
            Some(("code".into(), vec!["-g".into(), "/p/a.rs:12:5".into()]))
        );
        assert_eq!(
            args("/usr/bin/cursor --wait"),
            Some((
                "/usr/bin/cursor".into(),
                vec!["--wait".into(), "-g".into(), "/p/a.rs:12:5".into()]
            ))
        );
        assert_eq!(
            args("zed"),
            Some(("zed".into(), vec!["/p/a.rs:12:5".into()]))
        );
        assert_eq!(
            args("subl"),
            Some(("subl".into(), vec!["/p/a.rs:12:5".into()]))
        );
        assert_eq!(
            args("idea"),
            Some((
                "idea".into(),
                vec!["--line".into(), "12".into(), "/p/a.rs".into()]
            ))
        );
        assert_eq!(
            editor_args("code", "/p/a.rs", 3, None).unwrap().1,
            vec!["-g", "/p/a.rs:3"]
        );
    }

    #[test]
    fn terminal_editors_are_not_launched() {
        assert_eq!(editor_args("vim", "/p/a.rs", 1, None), None);
        assert_eq!(editor_args("nano", "/p/a.rs", 1, None), None);
        assert_eq!(editor_args("", "/p/a.rs", 1, None), None);
    }
}
