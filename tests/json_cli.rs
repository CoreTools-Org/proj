// `--json` end to end: a command prints objects on stdout and nothing else

#![cfg(unix)]

use proj::{cloud::Account, config::Dirs};
use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Output, Stdio},
    thread,
};

const BIN: &str = env!("CARGO_BIN_EXE_proj");

struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("proj-js-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        Self(fs::canonicalize(base).unwrap())
    }

    fn signed_in(self, url: &str) -> Self {
        Account {
            url: url.to_owned(),
            machine_id: "m1".into(),
            token: "tok-secret".into(),
            email: String::new(),
            user_id: "u1".into(),
        }
        .save(&Dirs::under(&self.0.join("h")))
        .unwrap();
        self
    }

    fn proj(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .env("PROJ_HOME", self.0.join("h"))
            .env_remove("PROJ_CLOUD_URL")
            .env_remove("PROJ_ENROLL_TOKEN")
            .current_dir(&self.0)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// answers every request with what `reply` says for its path
fn server(reply: impl Fn(&str) -> (u16, String) + Send + 'static) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    thread::spawn(move || {
        for c in l.incoming() {
            let Ok(c) = c else { return };
            let mut r = BufReader::new(c);
            let mut first = String::new();
            let _ = r.read_line(&mut first);
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let _ = r.by_ref().take(len as u64).read_to_end(&mut Vec::new());
            let (status, body) = reply(first.split(' ').nth(1).unwrap_or(""));
            let _ = write!(
                r.get_mut(),
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

// the one error object stdout holds
fn error_of(o: &Output) -> Value {
    let text = String::from_utf8_lossy(&o.stdout);
    let v: Value = serde_json::from_str(text.trim())
        .unwrap_or_else(|e| panic!("not one object ({e}): {text:?}"));
    assert_eq!(v.as_object().map(|m| m.len()), Some(1), "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()),
        "{v}"
    );
    v["error"].clone()
}

#[test]
fn a_refused_token_a_rate_limit_and_an_unreachable_server_each_say_what_they_are() {
    let refused = server(|_| (401, r#"{"error":"unauthorized","message":"no"}"#.into()));
    let home = Home::new("401").signed_in(&refused);
    let o = home.proj(&["whoami", "--json"]);
    let e = error_of(&o);
    assert_eq!(
        (o.status.code(), e["code"].as_str()),
        (Some(3), Some("not_signed_in"))
    );
    assert_eq!(e["retryable"], false);

    let limited = server(|_| {
        (
            429,
            r#"{"error":"rate_limited","message":"slow down"}"#.into(),
        )
    });
    let home = Home::new("429").signed_in(&limited);
    let o = home.proj(&["whoami", "--json"]);
    let e = error_of(&o);
    assert_eq!(
        (o.status.code(), e["code"].as_str()),
        (Some(1), Some("rate_limited"))
    );
    assert_eq!(e["retryable"], true);

    // nothing listens once the listener is dropped
    let gone = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let home = Home::new("down").signed_in(&gone);
    let o = home.proj(&["whoami", "--json"]);
    let e = error_of(&o);
    assert_eq!(
        (o.status.code(), e["code"].as_str()),
        (Some(3), Some("network"))
    );
    assert_eq!(e["retryable"], true);

    // without --json nothing goes to stdout
    let o = home.proj(&["whoami"]);
    assert_eq!(o.status.code(), Some(3));
    assert!(
        o.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
}

#[test]
fn a_refused_command_line_has_the_same_shape() {
    let home = Home::new("usage");
    for args in [
        &["stop", "--bogus", "--json"][..],
        &["logout", "--json"],
        &["--json"],
    ] {
        let o = home.proj(args);
        assert_eq!(o.status.code(), Some(2), "{args:?}");
        assert_eq!(error_of(&o)["code"], "usage", "{args:?}");
    }
    for args in [&["sync", "--json"][..], &["pending", "--json"]] {
        let o = home.proj(args);
        assert_eq!(o.status.code(), Some(5), "{args:?}");
        assert_eq!(error_of(&o)["code"], "no_session", "{args:?}");
    }
}

#[test]
fn login_prints_the_code_as_one_object_then_how_it_ended() {
    let url = server(|path| {
        match path {
        "/api/auth/device/code" => (
            200,
            r#"{"device_code":"dev-secret","user_code":"WXYZ-1234","verification_uri":"https://proj.test/device","expires_in":600,"interval":1}"#.into(),
        ),
        _ => (400, r#"{"error":"access_denied"}"#.into()),
    }
    });
    let home = Home::new("login");
    let o = home.proj(&["login", "--url", &url, "--json"]);
    let text = String::from_utf8_lossy(&o.stdout);
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {text:?}")))
        .collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert_eq!(lines[0]["url"], "https://proj.test/device");
    assert_eq!(lines[0]["code"], "WXYZ-1234");
    assert_eq!(lines[0]["expires_in"], 600);
    assert_eq!(lines[1]["error"]["code"], "refused");
    assert_eq!(o.status.code(), Some(4));
    assert!(!text.contains("dev-secret"), "{text}");
}
