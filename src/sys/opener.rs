// urls come from servers and forges: https anywhere, http only to this machine; xdg-open rejects `--`, so a url must start with a scheme
use std::{
    io,
    process::{Command, Stdio},
};

fn loopback(authority: &str) -> bool {
    let host = match authority.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((h, port)) if port.is_empty() || port.starts_with(':') => {
                return h == "::1" && port_ok(port);
            }
            _ => return false,
        },
        None => authority,
    };
    let (h, port) = match host.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (host, None),
    };
    matches!(h.to_ascii_lowercase().as_str(), "localhost" | "127.0.0.1")
        && port.is_none_or(|p| port_ok(&format!(":{p}")))
}

fn port_ok(p: &str) -> bool {
    p.is_empty()
        || p.strip_prefix(':')
            .is_some_and(|n| !n.is_empty() && n.len() <= 5 && n.bytes().all(|b| b.is_ascii_digit()))
}

pub fn safe_url(url: &str) -> bool {
    if url.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return false;
    }
    match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => !authority.contains('@') && loopback(authority),
        _ => false,
    }
}

pub fn open_url(url: &str) -> io::Result<()> {
    if !safe_url(url) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to open a url that is not https",
        ));
    }
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    Command::new(opener)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_pages_are_opened() {
        for ok in [
            "https://github.com/o/r/pull/1",
            "HTTPS://proj.example/x?y=1#z",
            "http://localhost:3000/login",
            "http://127.0.0.1/",
            "http://LOCALHOST",
            "http://[::1]:8080/a",
        ] {
            assert!(safe_url(ok), "{ok}");
        }
        for bad in [
            "",
            "-a Calculator",
            "--args",
            "file:///etc/passwd",
            "/Applications/Calculator.app",
            "javascript:alert(1)",
            "smb://host/share",
            "ftp://host/x",
            "x-apple.systempreferences:com.apple",
            "http://example.com/",
            "http://localhost@evil.example/",
            "http://localhost.evil.example/",
            "http://127.0.0.1:99999999/",
            "http://[::2]/",
            "https://",
            "https:///path",
            "https://a.example/\nb",
            "https://a.example/ b",
            "https://a.example/\u{1b}]0;x\u{7}",
        ] {
            assert!(!safe_url(bad), "{bad:?}");
        }
        assert_eq!(
            open_url("file:///etc/passwd").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
