use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Add,
    Del,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchLine {
    pub kind: LineKind,
    pub text: String,
    // a "\ No newline at end of file" marker follows this line
    pub no_eol: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub header: String,
    pub old_start: u32,
    pub old_len: u32,
    pub new_start: u32,
    pub new_len: u32,
    pub tail: String,
    pub lines: Vec<PatchLine>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub old_path: Option<String>,
    pub staged: bool,
    pub untracked: bool,
    pub binary: bool,
    // a merge-conflict diff: shown, never staged line by line
    pub combined: bool,
    // commit message lines of `git show`, before the first file
    pub meta: Vec<String>,
    // every header line up to and including the `+++` line
    pub header: Vec<String>,
    pub hunks: Vec<Hunk>,
    pub added: u32,
    pub removed: u32,
    pub note: Option<String>,
}

// which way a patch is applied: forward stages or applies, reverse unstages or discards
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Forward,
    Reverse,
}

impl FileDiff {
    pub fn has_changes(&self) -> bool {
        !self.hunks.is_empty()
    }

    fn marker(&self, prefix: &str) -> bool {
        self.header.iter().any(|l| l.starts_with(prefix))
    }

    pub fn is_new_file(&self) -> bool {
        self.marker("new file mode")
    }

    pub fn is_deleted_file(&self) -> bool {
        self.marker("deleted file mode")
    }
}

impl Hunk {
    // indices of the lines a user can select
    pub fn change_lines(&self) -> Vec<usize> {
        self.lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.kind != LineKind::Context)
            .map(|(i, _)| i)
            .collect()
    }
}

fn parse_range(s: &str) -> Option<(u32, u32)> {
    let s = s.trim_start_matches(['-', '+']);
    match s.split_once(',') {
        Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
        None => Some((s.parse().ok()?, 1)),
    }
}

fn parse_hunk_header(line: &str) -> Option<Hunk> {
    let rest = line.strip_prefix("@@ ")?;
    let (ranges, tail) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(' ')?;
    let (old_start, old_len) = parse_range(old)?;
    let (new_start, new_len) = parse_range(new)?;
    Some(Hunk {
        header: line.to_owned(),
        old_start,
        old_len,
        new_start,
        new_len,
        tail: tail.trim().to_owned(),
        lines: Vec::new(),
    })
}

// "diff --git a/p b/p" with a path that may hold spaces
fn git_header_path(rest: &str) -> String {
    let len = rest.len();
    if len > 5 && (len - 5).is_multiple_of(2) {
        let p = (len - 5) / 2;
        if let (Some(a), Some(b)) = (rest.get(2..2 + p), rest.get(len - p..))
            && a == b
            && rest.starts_with("a/")
        {
            return a.to_owned();
        }
    }
    match rest.split_once(" b/") {
        Some((_, b)) => b.to_owned(),
        None => rest.to_owned(),
    }
}

fn unquote(p: &str) -> &str {
    p.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(p)
}

struct Cur {
    file: FileDiff,
    in_hunk: bool,
    old_left: u32,
    new_left: u32,
}

impl Cur {
    fn new(line: &str) -> Self {
        let combined = !line.starts_with("diff --git ");
        let rest = line.splitn(3, ' ').nth(2).unwrap_or("");
        let path = if combined {
            rest.to_owned()
        } else {
            git_header_path(rest)
        };
        Self {
            file: FileDiff {
                path,
                combined,
                header: vec![line.to_owned()],
                ..FileDiff::default()
            },
            in_hunk: false,
            old_left: 0,
            new_left: 0,
        }
    }

    fn header_line(&mut self, line: &str) {
        self.file.header.push(line.to_owned());
        if let Some(p) = line.strip_prefix("+++ ") {
            let p = unquote(p);
            if p != "/dev/null" {
                self.file.path = p.strip_prefix("b/").unwrap_or(p).to_owned();
            }
        } else if let Some(p) = line.strip_prefix("--- ") {
            let p = unquote(p);
            if p == "/dev/null" {
                return;
            }
            let p = p.strip_prefix("a/").unwrap_or(p);
            if self.file.is_new_file() || self.file.is_deleted_file() || self.file.path.is_empty() {
                self.file.path = p.to_owned();
            }
        } else if let Some(p) = line.strip_prefix("rename from ") {
            self.file.old_path = Some(unquote(p).to_owned());
        } else if let Some(p) = line.strip_prefix("rename to ") {
            self.file.path = unquote(p).to_owned();
        } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            self.file.binary = true;
        }
    }

    fn body_line(&mut self, line: &str) -> bool {
        let Some(h) = self.file.hunks.last_mut() else {
            return false;
        };
        if line.starts_with('\\') {
            if let Some(l) = h.lines.last_mut() {
                l.no_eol = true;
            }
            return true;
        }
        let combined = self.file.combined;
        if combined && line.starts_with("@@@") {
            return false;
        }
        let done = self.old_left == 0 && self.new_left == 0 && !combined;
        if done {
            return false;
        }
        let (kind, text) = if combined {
            let cols = line.chars().take(2).collect::<String>();
            let kind = if cols.contains('+') {
                LineKind::Add
            } else if cols.contains('-') {
                LineKind::Del
            } else {
                LineKind::Context
            };
            (kind, line.chars().skip(2).collect::<String>())
        } else {
            match line.as_bytes().first() {
                Some(b'+') => {
                    self.new_left = self.new_left.saturating_sub(1);
                    self.file.added += 1;
                    (LineKind::Add, line[1..].to_owned())
                }
                Some(b'-') => {
                    self.old_left = self.old_left.saturating_sub(1);
                    self.file.removed += 1;
                    (LineKind::Del, line[1..].to_owned())
                }
                Some(b' ') => {
                    self.old_left = self.old_left.saturating_sub(1);
                    self.new_left = self.new_left.saturating_sub(1);
                    (LineKind::Context, line[1..].to_owned())
                }
                // an editor stripped the lone space of an empty context line
                None => {
                    self.old_left = self.old_left.saturating_sub(1);
                    self.new_left = self.new_left.saturating_sub(1);
                    (LineKind::Context, String::new())
                }
                _ => return false,
            }
        };
        if combined {
            match kind {
                LineKind::Add => self.file.added += 1,
                LineKind::Del => self.file.removed += 1,
                LineKind::Context => {}
            }
        }
        h.lines.push(PatchLine {
            kind,
            text,
            no_eol: false,
        });
        true
    }
}

// parses `git diff` / `git show` output; the first file also carries the commit lines before it
pub fn parse(text: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut meta: Vec<String> = Vec::new();
    let mut cur: Option<Cur> = None;
    let mut pieces: Vec<&str> = text.split('\n').collect();
    if pieces.last() == Some(&"") {
        pieces.pop();
    }
    for line in pieces {
        if line.starts_with("diff --git ")
            || line.starts_with("diff --cc ")
            || line.starts_with("diff --combined ")
        {
            if let Some(c) = cur.take() {
                files.push(c.file);
            }
            cur = Some(Cur::new(line));
            continue;
        }
        let Some(c) = cur.as_mut() else {
            meta.push(line.trim_end_matches('\r').to_owned());
            continue;
        };
        if c.in_hunk && c.body_line(line) {
            continue;
        }
        if line.starts_with("@@") {
            let hunk = if c.file.combined {
                Some(Hunk {
                    header: line.to_owned(),
                    old_start: 0,
                    old_len: 0,
                    new_start: 0,
                    new_len: 0,
                    tail: line.trim_matches('@').trim().to_owned(),
                    lines: Vec::new(),
                })
            } else {
                parse_hunk_header(line)
            };
            if let Some(h) = hunk {
                c.old_left = h.old_len;
                c.new_left = h.new_len;
                c.file.hunks.push(h);
                c.in_hunk = true;
                continue;
            }
        }
        if !c.in_hunk {
            c.header_line(line);
        }
    }
    if let Some(c) = cur.take() {
        files.push(c.file);
    }
    while meta.last().is_some_and(String::is_empty) {
        meta.pop();
    }
    if !meta.is_empty() {
        if files.is_empty() {
            files.push(FileDiff::default());
        }
        files[0].meta = meta;
    }
    for f in &mut files {
        if f.binary && f.hunks.is_empty() {
            f.note = Some("binary file".to_owned());
        } else if f.hunks.is_empty() && !f.combined && f.note.is_none() && !f.path.is_empty() {
            f.note = Some(if f.is_new_file() {
                "new empty file".to_owned()
            } else if f.is_deleted_file() {
                "empty file deleted".to_owned()
            } else if f.header.iter().any(|l| l.starts_with("rename ")) {
                "renamed".to_owned()
            } else if f.header.iter().any(|l| l.contains("mode")) {
                "mode change".to_owned()
            } else {
                "no content changes".to_owned()
            });
        }
    }
    files
}

fn rewritten_header(f: &FileDiff, partial: bool, dir: Dir) -> Vec<String> {
    // a partial patch of a created or removed file must describe a modification of what exists
    let rewrite = partial
        && ((dir == Dir::Reverse && f.is_new_file())
            || (dir == Dir::Forward && f.is_deleted_file()));
    f.header
        .iter()
        .filter(|l| {
            !(rewrite && (l.starts_with("new file mode") || l.starts_with("deleted file mode")))
        })
        .map(|l| {
            if rewrite && l.as_str() == "--- /dev/null" {
                format!("--- a/{}", f.path)
            } else if rewrite && l.as_str() == "+++ /dev/null" {
                format!("+++ b/{}", f.path)
            } else {
                l.clone()
            }
        })
        .collect()
}

// the patch for hunk `h` of `f`, limited to the selected line indices (None = the whole hunk)
pub fn build(f: &FileDiff, h: usize, sel: Option<&BTreeSet<usize>>, dir: Dir) -> Option<String> {
    if f.combined || f.binary {
        return None;
    }
    let hunk = f.hunks.get(h)?;
    let mut body = String::new();
    let (mut old_len, mut new_len, mut changes) = (0u32, 0u32, 0u32);
    let mut partial = false;
    for (i, l) in hunk.lines.iter().enumerate() {
        let picked = sel.is_none_or(|s| s.contains(&i));
        let prefix = match (l.kind, picked, dir) {
            (LineKind::Context, _, _) => ' ',
            (LineKind::Add, true, _) => '+',
            (LineKind::Del, true, _) => '-',
            (LineKind::Add, false, Dir::Forward) | (LineKind::Del, false, Dir::Reverse) => {
                partial = true;
                continue;
            }
            (LineKind::Add, false, Dir::Reverse) | (LineKind::Del, false, Dir::Forward) => {
                partial = true;
                ' '
            }
        };
        match prefix {
            ' ' => {
                old_len += 1;
                new_len += 1;
            }
            '+' => {
                new_len += 1;
                changes += 1;
            }
            _ => {
                old_len += 1;
                changes += 1;
            }
        }
        body.push(prefix);
        body.push_str(&l.text);
        body.push('\n');
        if l.no_eol {
            body.push_str("\\ No newline at end of file\n");
        }
    }
    if changes == 0 {
        return None;
    }
    let (old_start, new_start) = match dir {
        Dir::Forward => (hunk.old_start, hunk.old_start),
        Dir::Reverse => (hunk.new_start, hunk.new_start),
    };
    let mut out = String::new();
    for l in rewritten_header(f, partial, dir) {
        out.push_str(&l);
        out.push('\n');
    }
    out.push_str(&format!(
        "@@ -{old_start},{old_len} +{new_start},{new_len} @@{}{}\n",
        if hunk.tail.is_empty() { "" } else { " " },
        hunk.tail
    ));
    out.push_str(&body);
    Some(out)
}

pub fn build_hunk(f: &FileDiff, h: usize, dir: Dir) -> Option<String> {
    build(f, h, None, dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_HUNKS: &str = "\
diff --git a/src/a.rs b/src/a.rs
index 111..222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,4 +1,4 @@ fn one
 a
-b
+B
 c
 d
@@ -20,3 +20,4 @@ fn two
 x
 y
+z
 w
";

    #[test]
    fn parses_headers_hunks_and_counts() {
        let fs = parse(TWO_HUNKS);
        assert_eq!(fs.len(), 1);
        let f = &fs[0];
        assert_eq!(f.path, "src/a.rs");
        assert_eq!((f.added, f.removed), (2, 1));
        assert_eq!(f.hunks.len(), 2);
        assert_eq!(f.hunks[0].old_start, 1);
        assert_eq!(f.hunks[0].tail, "fn one");
        assert_eq!(f.hunks[1].new_len, 4);
        assert_eq!(f.hunks[1].lines.len(), 4);
        assert_eq!(f.header.len(), 4);
    }

    #[test]
    fn a_hunk_header_without_lengths_means_one_line() {
        let h = parse_hunk_header("@@ -3 +3 @@").unwrap();
        assert_eq!((h.old_len, h.new_len), (1, 1));
    }

    #[test]
    fn several_files_and_commit_lines_are_separated() {
        let text = "commit abc\nAuthor: x\n\n    subject\n\ndiff --git a/one b/one\n--- a/one\n+++ b/one\n@@ -1 +1 @@\n-a\n+b\ndiff --git a/two b/two\nnew file mode 100644\n--- /dev/null\n+++ b/two\n@@ -0,0 +1 @@\n+hi\n";
        let fs = parse(text);
        assert_eq!(fs.len(), 2);
        assert_eq!(fs[0].meta[0], "commit abc");
        assert_eq!(fs[0].meta.last().unwrap(), "    subject");
        assert_eq!(fs[1].path, "two");
        assert!(fs[1].is_new_file());
        assert!(fs[1].meta.is_empty());
    }

    #[test]
    fn a_dash_dash_content_line_is_not_a_header() {
        let text = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,2 +1,1 @@\n--- old\n+++ new\n";
        let f = &parse(text)[0];
        assert_eq!(f.hunks[0].lines.len(), 2);
        assert_eq!(f.hunks[0].lines[0].text, "-- old");
        assert_eq!(f.path, "f");
    }

    #[test]
    fn paths_with_spaces_come_from_the_plus_line() {
        let text =
            "diff --git a/my file b/my file\n--- a/my file\n+++ b/my file\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(parse(text)[0].path, "my file");
        assert_eq!(git_header_path("a/my file b/my file"), "my file");
    }

    #[test]
    fn binary_and_rename_only_diffs_get_notes() {
        let bin = parse(
            "diff --git a/x.png b/x.png\nindex 1..2 100644\nBinary files a/x.png and b/x.png differ\n",
        );
        assert!(bin[0].binary);
        assert_eq!(bin[0].note.as_deref(), Some("binary file"));
        let ren = parse("diff --git a/o b/n\nsimilarity index 100%\nrename from o\nrename to n\n");
        assert_eq!(ren[0].path, "n");
        assert_eq!(ren[0].old_path.as_deref(), Some("o"));
        assert_eq!(ren[0].note.as_deref(), Some("renamed"));
    }

    #[test]
    fn no_newline_markers_attach_to_the_previous_line() {
        let text = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+b\n\\ No newline at end of file\n";
        let h = &parse(text)[0].hunks[0];
        assert!(h.lines[0].no_eol && h.lines[1].no_eol);
    }

    #[test]
    fn crlf_is_kept_in_the_line_text() {
        let text = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\r\n+b\r\n";
        let h = &parse(text)[0].hunks[0];
        assert_eq!(h.lines[0].text, "a\r");
        let p = build_hunk(&parse(text)[0], 0, Dir::Forward).unwrap();
        assert!(p.contains("-a\r\n+b\r\n"));
    }

    #[test]
    fn a_combined_conflict_diff_is_parsed_but_never_patchable() {
        let text = "diff --cc f\nindex 1,2..3\n--- a/f\n+++ b/f\n@@@ -1,3 -1,3 +1,5 @@@\n  a\n++<<<<<<< HEAD\n +x\n- y\n";
        let f = &parse(text)[0];
        assert!(f.combined);
        assert_eq!(f.hunks[0].lines.len(), 4);
        assert_eq!(f.hunks[0].lines[1].kind, LineKind::Add);
        assert_eq!(f.hunks[0].lines[3].kind, LineKind::Del);
        assert!(build_hunk(f, 0, Dir::Forward).is_none());
    }

    #[test]
    fn a_whole_hunk_patch_keeps_the_header_and_recomputes_counts() {
        let f = &parse(TWO_HUNKS)[0];
        let p = build_hunk(f, 1, Dir::Forward).unwrap();
        assert!(p.starts_with("diff --git a/src/a.rs b/src/a.rs\nindex 111..222 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n"));
        assert!(p.contains("@@ -20,3 +20,4 @@ fn two\n x\n y\n+z\n w\n"));
        assert!(!p.contains("+B"));
    }

    fn mixed() -> FileDiff {
        parse(
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -5,5 +5,5 @@\n k1\n-d1\n-d2\n+a1\n+a2\n k2\n",
        )
        .remove(0)
    }

    #[test]
    fn selecting_added_lines_forward_drops_the_others_and_keeps_unselected_deletions_as_context() {
        let f = mixed();
        let sel: BTreeSet<usize> = [3].into();
        let p = build(&f, 0, Some(&sel), Dir::Forward).unwrap();
        assert!(
            p.contains("@@ -5,4 +5,5 @@\n k1\n d1\n d2\n+a1\n k2\n"),
            "{p}"
        );
        assert!(!p.contains("a2"));
    }

    #[test]
    fn selecting_deleted_lines_forward_drops_unselected_additions() {
        let f = mixed();
        let sel: BTreeSet<usize> = [1].into();
        let p = build(&f, 0, Some(&sel), Dir::Forward).unwrap();
        assert!(p.contains("@@ -5,4 +5,3 @@\n k1\n-d1\n d2\n k2\n"), "{p}");
    }

    #[test]
    fn reverse_keeps_unselected_additions_as_context_and_drops_unselected_deletions() {
        let f = mixed();
        let sel: BTreeSet<usize> = [3].into();
        let p = build(&f, 0, Some(&sel), Dir::Reverse).unwrap();
        assert!(p.contains("@@ -5,3 +5,4 @@\n k1\n+a1\n a2\n k2\n"), "{p}");
        assert!(!p.contains("d1") && !p.contains("d2"));
    }

    #[test]
    fn a_selection_with_no_changes_builds_nothing() {
        let f = mixed();
        let sel: BTreeSet<usize> = [0].into();
        assert!(build(&f, 0, Some(&sel), Dir::Forward).is_none());
        assert!(build(&f, 0, Some(&BTreeSet::new()), Dir::Forward).is_none());
        assert!(build_hunk(&f, 9, Dir::Forward).is_none());
    }

    #[test]
    fn a_partial_unstage_of_a_new_file_becomes_a_modification() {
        let f = parse("diff --git a/n b/n\nnew file mode 100644\nindex 000..111\n--- /dev/null\n+++ b/n\n@@ -0,0 +1,2 @@\n+one\n+two\n").remove(0);
        let sel: BTreeSet<usize> = [0].into();
        let p = build(&f, 0, Some(&sel), Dir::Reverse).unwrap();
        assert!(!p.contains("new file mode"));
        assert!(p.contains("--- a/n\n+++ b/n\n"));
        let whole = build_hunk(&f, 0, Dir::Reverse).unwrap();
        assert!(whole.contains("new file mode 100644"));
    }

    #[test]
    fn no_newline_markers_follow_kept_lines_only() {
        let f = parse("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+b\n\\ No newline at end of file\n").remove(0);
        let sel: BTreeSet<usize> = [1].into();
        let p = build(&f, 0, Some(&sel), Dir::Forward).unwrap();
        assert!(
            p.contains(" a\n\\ No newline at end of file\n+b\n\\ No newline at end of file\n"),
            "{p}"
        );
        let sel: BTreeSet<usize> = [0].into();
        let p = build(&f, 0, Some(&sel), Dir::Forward).unwrap();
        assert!(p.ends_with("-a\n\\ No newline at end of file\n"), "{p}");
    }

    #[test]
    fn change_lines_lists_only_additions_and_deletions() {
        assert_eq!(mixed().hunks[0].change_lines(), vec![1, 2, 3, 4]);
    }
}
