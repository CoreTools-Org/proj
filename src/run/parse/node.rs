use super::{Ev, Parser, Sev, Stream, count_word, diag};

#[derive(Default)]
pub struct Node;

// `Progress: resolved 120, reused 100, downloaded 20, added 90` into the number after each key
fn pnpm_counts(rest: &str) -> (u64, u64, u64, u64) {
    let (mut resolved, mut reused, mut downloaded, mut added) = (0, 0, 0, 0);
    for part in rest.split(',') {
        let part = part.trim();
        let Some((key, n)) = part.split_once(' ') else {
            continue;
        };
        let Ok(n) = n.trim().parse::<u64>() else {
            continue;
        };
        match key {
            "resolved" => resolved = n,
            "reused" => reused = n,
            "downloaded" => downloaded = n,
            "added" => added = n,
            _ => {}
        }
    }
    (resolved, reused, downloaded, added)
}

impl Parser for Node {
    fn line(&mut self, _stream: Stream, l: &str, out: &mut Vec<Ev>) {
        let t = l.trim();
        if let Some(rest) = t.strip_prefix("> ") {
            let mut w = rest.split_whitespace();
            if let (Some(pkg), Some(script)) = (w.next(), w.next())
                && pkg.contains('@')
            {
                out.push(Ev::Phase(format!("script {script}")));
            }
            return;
        }
        if let Some(rest) = t.strip_prefix("Progress: ") {
            let (resolved, reused, downloaded, added) = pnpm_counts(rest);
            out.push(Ev::Phase("Installing".into()));
            out.push(Ev::Progress {
                done: added,
                total: Some(resolved.max(added)),
            });
            out.push(Ev::Cache {
                tool: "pnpm",
                hits: reused,
                misses: downloaded,
            });
            return;
        }
        if t.starts_with("added ") && t.contains(" package") {
            out.push(Ev::Phase("Installed".into()));
            return;
        }
        if t.starts_with('[')
            && let Some((step, rest)) = t[1..].split_once("] ")
            && let Some((a, b)) = step.split_once('/')
            && let (Ok(done), Ok(total)) = (a.trim().parse::<u64>(), b.trim().parse::<u64>())
        {
            out.push(Ev::Phase(rest.trim().trim_end_matches('.').to_owned()));
            out.push(Ev::Progress {
                done,
                total: Some(total),
            });
            return;
        }
        if t.starts_with("Done in ") {
            out.push(Ev::Phase("Done".into()));
            return;
        }
        if t.starts_with("bun install ") || t.starts_with("bun add ") {
            out.push(Ev::Phase("Installing".into()));
            return;
        }
        if let Some((n, w)) = count_word(t.split(" [").next().unwrap_or(t))
            && matches!(w, "packages installed" | "package installed")
        {
            out.push(Ev::Phase(format!("Installed {n} packages")));
            return;
        }
        for prefix in ["npm ERR! code ", "npm error code "] {
            if let Some(code) = t.strip_prefix(prefix) {
                out.push(diag(Sev::Error, &format!("npm {code}"), None, None, None));
                return;
            }
        }
        if t.starts_with("ERR_PNPM_") {
            let msg = t.split_once(char::is_whitespace).map_or(t, |x| x.1.trim());
            out.push(diag(Sev::Error, msg, None, None, None));
            return;
        }
        if t.starts_with("error An unexpected error") || t.starts_with("error Command failed") {
            out.push(diag(
                Sev::Error,
                t.trim_start_matches("error "),
                None,
                None,
                None,
            ));
            return;
        }
        if let Some(msg) = l.strip_prefix("error: ") {
            out.push(diag(Sev::Error, msg, None, None, None));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture::{diags, run};
    use super::*;

    #[test]
    fn script_headers_name_the_phase() {
        let evs = run(&mut Node, "\n> web@1.0.0 build /work/web\n> vite build\n");
        assert_eq!(evs, vec![Ev::Phase("script build".into())]);
    }

    #[test]
    fn pnpm_progress_gives_a_bar_and_cache_counts() {
        let evs = run(
            &mut Node,
            "Progress: resolved 120, reused 100, downloaded 20, added 90\n",
        );
        assert_eq!(
            evs,
            vec![
                Ev::Phase("Installing".into()),
                Ev::Progress {
                    done: 90,
                    total: Some(120)
                },
                Ev::Cache {
                    tool: "pnpm",
                    hits: 100,
                    misses: 20
                },
            ]
        );
        let last = run(
            &mut Node,
            "Progress: resolved 120, reused 100, downloaded 20, added 120, done\n",
        );
        assert!(last.contains(&Ev::Progress {
            done: 120,
            total: Some(120)
        }));
    }

    #[test]
    fn yarn_steps_are_a_fraction() {
        let evs = run(
            &mut Node,
            "[1/4] Resolving packages...\n[3/4] Linking dependencies...\nDone in 3.20s.\n",
        );
        assert_eq!(
            evs,
            vec![
                Ev::Phase("Resolving packages".into()),
                Ev::Progress {
                    done: 1,
                    total: Some(4)
                },
                Ev::Phase("Linking dependencies".into()),
                Ev::Progress {
                    done: 3,
                    total: Some(4)
                },
                Ev::Phase("Done".into()),
            ]
        );
    }

    #[test]
    fn npm_and_bun_install_summaries() {
        let evs = run(
            &mut Node,
            "added 120 packages, and audited 121 packages in 3s\nbun install v1.1.0 (abc)\n 12 packages installed [1.20s]\n",
        );
        assert_eq!(
            evs,
            vec![
                Ev::Phase("Installed".into()),
                Ev::Phase("Installing".into()),
                Ev::Phase("Installed 12 packages".into()),
            ]
        );
    }

    #[test]
    fn errors_from_each_manager_are_reported_once() {
        let log = "npm ERR! code ENOENT\nnpm ERR! syscall open\nERR_PNPM_NO_MATCHING_VERSION  No matching version found for x@9\nerror Command failed with exit code 1.\nerror: Script not found \"nope\"\n";
        let d = diags(&run(&mut Node, log));
        let msgs: Vec<&str> = d.iter().map(|x| x.1.as_str()).collect();
        assert_eq!(
            msgs,
            vec![
                "npm ENOENT",
                "No matching version found for x@9",
                "Command failed with exit code 1.",
                "Script not found \"nope\"",
            ]
        );
    }
}
