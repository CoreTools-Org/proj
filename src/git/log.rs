use super::{Branch, LogRow, Stash};

pub const LOG_FORMAT: &str = "--format=%x1f%h%x1f%an%x1f%ct%x1f%D%x1f%s";
pub const REF_FORMAT: &str = "--format=%(refname)%00%(objectname:short)%00%(upstream:short)%00%(upstream:track)%00%(committerdate:unix)%00%(HEAD)%00%(contents:subject)";
pub const STASH_FORMAT: &str = "--format=%gd%x1f%ct%x1f%s";

// `git log --graph` lines: a graph prefix, and on commit rows the formatted fields after it
pub fn parse_log(text: &str) -> Vec<LogRow> {
    text.lines()
        .filter(|l| !l.is_empty())
        .map(|line| {
            let mut f = line.splitn(6, '\x1f');
            let graph = f.next().unwrap_or("").trim_end().to_owned();
            let hash = f.next().unwrap_or("").to_owned();
            if hash.is_empty() {
                return LogRow {
                    graph,
                    ..LogRow::default()
                };
            }
            let author = f.next().unwrap_or("").to_owned();
            let when = f.next().and_then(|t| t.parse().ok()).unwrap_or(0);
            let refs = f
                .next()
                .unwrap_or("")
                .split(", ")
                .filter(|r| !r.is_empty())
                .map(str::to_owned)
                .collect();
            let subject = f.next().unwrap_or("").to_owned();
            LogRow {
                graph,
                hash,
                author,
                when,
                refs,
                subject,
            }
        })
        .collect()
}

fn track(s: &str) -> (u32, u32, bool) {
    let inner = s.trim().trim_start_matches('[').trim_end_matches(']');
    if inner == "gone" {
        return (0, 0, true);
    }
    let (mut a, mut b) = (0, 0);
    for part in inner.split(',') {
        let part = part.trim();
        if let Some(n) = part.strip_prefix("ahead ") {
            a = n.parse().unwrap_or(0);
        } else if let Some(n) = part.strip_prefix("behind ") {
            b = n.parse().unwrap_or(0);
        }
    }
    (a, b, false)
}

// local branches first (current on top), then remotes by name
pub fn parse_refs(text: &str) -> Vec<Branch> {
    let mut out: Vec<Branch> = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\0').collect();
        let [full, sha, upstream, tr, time, head, subject] = f[..] else {
            continue;
        };
        let (name, remote) = if let Some(n) = full.strip_prefix("refs/heads/") {
            (n, false)
        } else if let Some(n) = full.strip_prefix("refs/remotes/") {
            if n.ends_with("/HEAD") || !n.contains('/') {
                continue;
            }
            (n, true)
        } else {
            continue;
        };
        let (ahead, behind, gone) = track(tr);
        out.push(Branch {
            name: name.to_owned(),
            remote,
            sha: sha.to_owned(),
            upstream: (!upstream.is_empty()).then(|| upstream.to_owned()),
            ahead,
            behind,
            gone,
            current: head.trim() == "*",
            time: time.parse().unwrap_or(0),
            subject: subject.to_owned(),
        });
    }
    out.sort_by(|a, b| (a.remote, !a.current, &a.name).cmp(&(b.remote, !b.current, &b.name)));
    out
}

pub fn parse_stashes(text: &str) -> Vec<Stash> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.splitn(3, '\x1f');
            let name = f.next()?;
            let index = name
                .strip_prefix("stash@{")?
                .strip_suffix('}')?
                .parse()
                .ok()?;
            Some(Stash {
                index,
                name: name.to_owned(),
                when: f.next()?.parse().unwrap_or(0),
                message: f.next().unwrap_or("").to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_rows_split_into_prefix_and_fields() {
        let text = "* \x1fa1b2c3d\x1fAna\x1f1700000000\x1fHEAD -> main, origin/main, tag: v1\x1fAdd quic\n\
|\\  \n\
| * \x1fdeadbee\x1fBo\x1f1699990000\x1f\x1ffix: a \u{1f} b\n\
|/  \n\
* \x1f0000001\x1fCy\x1f1699900000\x1f\x1froot\n";
        let rows = parse_log(text);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].graph, "*");
        assert_eq!(rows[0].hash, "a1b2c3d");
        assert_eq!(rows[0].when, 1_700_000_000);
        assert_eq!(rows[0].refs, vec!["HEAD -> main", "origin/main", "tag: v1"]);
        assert_eq!(rows[0].subject, "Add quic");
        assert!(!rows[1].is_commit());
        assert_eq!(rows[1].graph, "|\\");
        assert_eq!(rows[2].graph, "| *");
        assert!(rows[2].refs.is_empty());
        assert_eq!(rows[2].subject, "fix: a \u{1f} b");
        assert_eq!(rows[3].graph, "|/");
        assert_eq!(rows[4].subject, "root");
    }

    #[test]
    fn refs_sort_local_first_with_track_counts() {
        let text = "refs/heads/zeta\0aaa\0\0\x001700000001\0 \0zeta work\n\
refs/heads/main\0bbb\0origin/main\0[ahead 2, behind 1]\x001700000002\0*\0Add quic\n\
refs/remotes/origin/HEAD\0bbb\0\0\x001700000002\0 \0Add quic\n\
refs/remotes/origin/main\0bbb\0\0\x001700000002\0 \0Add quic\n\
refs/heads/gone\0ccc\0origin/gone\0[gone]\x001700000003\0 \0\n\
refs/remotes/origin\0ddd\0\0\x001\0 \0x\n";
        let b = parse_refs(text);
        let names: Vec<&str> = b.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, vec!["main", "gone", "zeta", "origin/main"]);
        assert!(b[0].current);
        assert_eq!((b[0].ahead, b[0].behind), (2, 1));
        assert_eq!(b[0].upstream.as_deref(), Some("origin/main"));
        assert!(b[1].gone);
        assert!(b[3].remote);
        assert_eq!(b[2].upstream, None);
        assert_eq!(b[0].subject, "Add quic");
        assert_eq!(b[1].subject, "");
        assert_eq!(b[2].subject, "zeta work");
    }

    #[test]
    fn track_text_variants() {
        assert_eq!(track("[ahead 3]"), (3, 0, false));
        assert_eq!(track("[behind 4]"), (0, 4, false));
        assert_eq!(track(""), (0, 0, false));
    }

    #[test]
    fn stash_lines_parse_index_time_and_message() {
        let text = "stash@{0}\x1f1700000000\x1fWIP on main: abc subject\nstash@{1}\x1f1600000000\x1fOn dev: saved\nbogus\n";
        let s = parse_stashes(text);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].index, 0);
        assert_eq!(s[0].name, "stash@{0}");
        assert_eq!(s[1].message, "On dev: saved");
        assert_eq!(s[1].when, 1_600_000_000);
    }
}
