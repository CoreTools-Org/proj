use super::{FileEntry, Status};
use std::collections::BTreeMap;

// `git status --porcelain=v2 --branch -z` records, NUL separated; a rename carries its origin as the next record
pub fn parse(raw: &[u8]) -> Status {
    let text = String::from_utf8_lossy(raw);
    let mut st = Status::default();
    let mut it = text.split('\0');
    while let Some(rec) = it.next() {
        if rec.is_empty() {
            continue;
        }
        if let Some(h) = rec.strip_prefix("# ") {
            header(&mut st, h);
            continue;
        }
        let Some((kind, rest)) = rec.split_once(' ') else {
            continue;
        };
        match kind {
            "1" => {
                let f: Vec<&str> = rest.splitn(8, ' ').collect();
                if let [xy, .., path] = f[..] {
                    entry(&mut st, xy, path, None);
                }
            }
            "2" => {
                let f: Vec<&str> = rest.splitn(9, ' ').collect();
                let orig = it.next().map(str::to_owned);
                if let [xy, .., path] = f[..] {
                    entry(&mut st, xy, path, orig);
                }
            }
            "u" => {
                if let Some(path) = rest.splitn(10, ' ').nth(9) {
                    st.conflicted.push(path.to_owned());
                }
            }
            "?" => st.untracked.push(rest.to_owned()),
            _ => {}
        }
    }
    st
}

fn entry(st: &mut Status, xy: &str, path: &str, orig: Option<String>) {
    let mut c = xy.chars();
    let (x, y) = (c.next().unwrap_or('.'), c.next().unwrap_or('.'));
    if x != '.' {
        st.staged.push(FileEntry {
            path: path.to_owned(),
            orig,
            code: x,
        });
    }
    if y != '.' {
        st.unstaged.push(FileEntry {
            path: path.to_owned(),
            orig: None,
            code: y,
        });
    }
}

fn header(st: &mut Status, h: &str) {
    let Some((key, val)) = h.split_once(' ') else {
        return;
    };
    match key {
        "branch.oid" => {
            if val != "(initial)" {
                st.head = Some(val.chars().take(7).collect());
            }
        }
        "branch.head" => st.branch = (val != "(detached)").then(|| val.to_owned()),
        "branch.upstream" => st.upstream = Some(val.to_owned()),
        "branch.ab" => {
            for part in val.split(' ') {
                if let Some(n) = part.strip_prefix('+') {
                    st.ahead = n.parse().unwrap_or(0);
                } else if let Some(n) = part.strip_prefix('-') {
                    st.behind = n.parse().unwrap_or(0);
                }
            }
        }
        _ => {}
    }
}

// a rename leaves the path empty and sends the old and new name as the next two records; binary files count `-`
pub fn parse_numstat(raw: &[u8]) -> BTreeMap<String, (u32, u32)> {
    let text = String::from_utf8_lossy(raw);
    let mut out = BTreeMap::new();
    let mut it = text.split('\0');
    while let Some(rec) = it.next() {
        let mut f = rec.trim_start_matches('\n').splitn(3, '\t');
        let (Some(a), Some(d), Some(p)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let path = if p.is_empty() {
            let _old = it.next();
            match it.next() {
                Some(n) => n.to_owned(),
                None => continue,
            }
        } else {
            p.to_owned()
        };
        if let (Ok(a), Ok(d)) = (a.parse(), d.parse()) {
            out.insert(path, (a, d));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numstat_counts_lines_follows_renames_and_skips_binaries() {
        let n = parse_numstat(b"3\t1\tsrc/a.rs\0-\t-\tlogo.png\x000\t2\t\0old name.rs\0new name.rs\x0010\t0\tdir/naive \xe2\x98\x83.txt\0");
        assert_eq!(n.get("src/a.rs"), Some(&(3, 1)));
        assert_eq!(n.get("logo.png"), None);
        assert_eq!(n.get("new name.rs"), Some(&(0, 2)));
        assert_eq!(n.get("old name.rs"), None);
        assert_eq!(n.get("dir/naive ☃.txt"), Some(&(10, 0)));
        assert!(parse_numstat(b"").is_empty());
    }

    fn raw(recs: &[&str]) -> Vec<u8> {
        let mut v = Vec::new();
        for r in recs {
            v.extend_from_slice(r.as_bytes());
            v.push(0);
        }
        v
    }

    #[test]
    fn branch_headers_give_name_upstream_and_counts() {
        let st = parse(&raw(&[
            "# branch.oid 0123456789abcdef",
            "# branch.head main",
            "# branch.upstream origin/main",
            "# branch.ab +2 -5",
        ]));
        assert_eq!(st.branch.as_deref(), Some("main"));
        assert_eq!(st.head.as_deref(), Some("0123456"));
        assert_eq!(st.upstream.as_deref(), Some("origin/main"));
        assert_eq!((st.ahead, st.behind), (2, 5));
    }

    #[test]
    fn a_detached_head_has_no_branch_and_no_upstream_means_no_counts() {
        let st = parse(&raw(&[
            "# branch.oid abcdef0123",
            "# branch.head (detached)",
        ]));
        assert_eq!(st.branch, None);
        assert_eq!(st.head.as_deref(), Some("abcdef0"));
        assert_eq!(st.upstream, None);
        assert_eq!((st.ahead, st.behind), (0, 0));
    }

    #[test]
    fn an_unborn_branch_has_no_head() {
        let st = parse(&raw(&["# branch.oid (initial)", "# branch.head main"]));
        assert_eq!(st.head, None);
        assert_eq!(st.branch.as_deref(), Some("main"));
    }

    #[test]
    fn staged_and_unstaged_halves_split_by_the_xy_code() {
        let h = "1 MM N... 100644 100644 100644 aaaa bbbb";
        let st = parse(&raw(&[
            &format!("{h} src/a.rs"),
            "1 .D N... 100644 100644 000000 aaaa bbbb gone.txt",
            "1 A. N... 000000 100644 100644 aaaa bbbb new.txt",
        ]));
        assert_eq!(st.staged.len(), 2);
        assert_eq!(st.staged[0].path, "src/a.rs");
        assert_eq!(st.staged[0].code, 'M');
        assert_eq!(st.staged[1].code, 'A');
        assert_eq!(st.unstaged.len(), 2);
        assert_eq!(st.unstaged[1].path, "gone.txt");
        assert_eq!(st.unstaged[1].code, 'D');
    }

    #[test]
    fn names_with_spaces_unicode_and_newlines_survive() {
        let st = parse(&raw(&[
            "1 .M N... 100644 100644 100644 aaaa bbbb my file.rs",
            "1 .M N... 100644 100644 100644 aaaa bbbb dir/naïve ☃.txt",
            "? line\nbreak.txt",
            "? plain.txt",
        ]));
        assert_eq!(st.unstaged[0].path, "my file.rs");
        assert_eq!(st.unstaged[1].path, "dir/naïve ☃.txt");
        assert_eq!(st.untracked, vec!["line\nbreak.txt", "plain.txt"]);
    }

    #[test]
    fn a_rename_takes_its_origin_from_the_next_record() {
        let st = parse(&raw(&[
            "2 R. N... 100644 100644 100644 aaaa bbbb R100 new name.rs",
            "old name.rs",
            "? after.txt",
        ]));
        assert_eq!(st.staged.len(), 1);
        assert_eq!(st.staged[0].path, "new name.rs");
        assert_eq!(st.staged[0].orig.as_deref(), Some("old name.rs"));
        assert_eq!(st.staged[0].code, 'R');
        assert_eq!(st.untracked, vec!["after.txt"]);
    }

    #[test]
    fn a_copy_is_parsed_like_a_rename() {
        let st = parse(&raw(&[
            "2 C. N... 100644 100644 100644 aaaa bbbb C75 b.rs",
            "a.rs",
        ]));
        assert_eq!(st.staged[0].code, 'C');
        assert_eq!(st.staged[0].orig.as_deref(), Some("a.rs"));
    }

    #[test]
    fn unmerged_records_are_conflicts() {
        let st = parse(&raw(&[
            "u UU N... 100644 100644 100644 100644 aaaa bbbb cccc both mod.rs",
            "1 .M N... 100644 100644 100644 aaaa bbbb ok.rs",
        ]));
        assert_eq!(st.conflicted, vec!["both mod.rs"]);
        assert!(st.staged.is_empty());
        assert_eq!(st.unstaged.len(), 1);
    }

    #[test]
    fn submodule_and_ignored_records_do_not_break_parsing() {
        let st = parse(&raw(&[
            "1 .M S.M. 160000 160000 160000 aaaa bbbb vendor/sub",
            "! target/",
            "garbage",
        ]));
        assert_eq!(st.unstaged[0].path, "vendor/sub");
        assert!(st.untracked.is_empty());
    }

    #[test]
    fn empty_output_is_a_clean_default() {
        assert_eq!(parse(b""), Status::default());
    }
}
