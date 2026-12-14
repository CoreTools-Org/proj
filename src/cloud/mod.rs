// proj cloud client: account storage, the /v1 api, device login, and the migratable transport

pub mod api;
pub mod buildcache;
pub mod dialer;
pub mod direct;
pub mod driver;
pub mod instabox;
pub mod login;
pub mod path;
pub mod push;
pub mod relay_host;
pub mod rt;
pub mod sandbox;
pub mod secret;
pub mod session;
pub mod shared;
pub mod uplink;

use crate::config::{self, Dirs};
use crate::settings::Source;
use serde::{Deserialize, Serialize};
use std::{env, fmt, fs, io, path::PathBuf};

pub const DEFAULT_URL: &str = "https://proj.sh";
pub const URL_ENV: &str = "PROJ_CLOUD_URL";
pub const ACCOUNT_FILE: &str = "cloud.json";
const ACCOUNT_MAX: u64 = 64 << 10;

// refuses `\`, percent escapes and more than one `@`, which the http crate and whatwg parsers split differently
fn plain_authority(rest: &str) -> Option<&str> {
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let safe = |c: char| {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~' | ':' | '[' | ']' | '@')
    };
    (auth.chars().all(safe) && auth.matches('@').count() <= 1).then_some(auth)
}

// whether the host of a scheme-less authority (userinfo, port and path allowed) is localhost, 127.0.0.0/8 or ::1
pub fn loopback_host(rest: &str) -> bool {
    let Some(auth) = plain_authority(rest) else {
        return false;
    };
    let auth = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
    let host = match auth.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => auth.split(':').next().unwrap_or(""),
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudCfg {
    pub url: String,
}

impl CloudCfg {
    // https url without a trailing slash; plain http only for a loopback host
    pub fn new(url: &str) -> Result<Self, String> {
        let u = url.trim().trim_end_matches('/');
        let (plain, rest) = match (u.strip_prefix("https://"), u.strip_prefix("http://")) {
            (Some(r), _) => (false, r),
            (None, Some(r)) => (true, r),
            _ => return Err(format!("'{url}' is not an http(s) url")),
        };
        if rest.is_empty() || rest.contains(char::is_whitespace) {
            return Err(format!("'{url}' is not an http(s) url"));
        }
        // the url is handed on to other tools, which must reach the same host
        if plain_authority(rest).is_none_or(str::is_empty) {
            return Err(format!(
                "'{url}' has a host that url parsers would read differently"
            ));
        }
        if plain && !loopback_host(rest) {
            return Err(format!(
                "'{url}' uses plain http; use https, or http only for localhost"
            ));
        }
        Ok(Self { url: u.to_owned() })
    }

    pub fn from_env() -> Result<Self, String> {
        Self::resolve(None, env::var(URL_ENV).ok().as_deref(), None).map(|(c, _)| c)
    }

    // --url flag, then PROJ_CLOUD_URL, then the config file's `server`, then the default
    pub fn resolve(
        flag: Option<&str>,
        env_url: Option<&str>,
        config: Option<&str>,
    ) -> Result<(Self, Source), String> {
        fn set(v: Option<&str>) -> Option<&str> {
            v.filter(|s| !s.trim().is_empty())
        }
        if let Some(u) = set(flag) {
            return Self::new(u)
                .map(|c| (c, Source::Flag))
                .map_err(|e| format!("--url: {e}"));
        }
        if let Some(u) = set(env_url) {
            return Self::new(u)
                .map(|c| (c, Source::Env))
                .map_err(|e| format!("{URL_ENV}: {e}"));
        }
        if let Some(u) = set(config) {
            return Self::new(u)
                .map(|c| (c, Source::Config))
                .map_err(|e| format!("config key 'server': {e}"));
        }
        Self::new(DEFAULT_URL).map(|c| (c, Source::Default))
    }

    pub fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.url)
    }

    pub fn pricing_url(&self) -> String {
        self.endpoint("/pricing")
    }

    // websocket url for a server path such as /ws/projects/<id>/guest
    pub fn ws_url(&self, path: &str) -> String {
        let rest = self
            .url
            .strip_prefix("https://")
            .map(|r| format!("wss://{r}"))
            .or_else(|| {
                self.url
                    .strip_prefix("http://")
                    .map(|r| format!("ws://{r}"))
            })
            .unwrap_or_else(|| self.url.clone());
        format!("{rest}{path}")
    }
}

// what `proj login` stores in <config dir>/cloud.json
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Account {
    pub url: String,
    pub machine_id: String,
    pub token: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub user_id: String,
}

impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Account")
            .field("url", &self.url)
            .field("machine_id", &self.machine_id)
            .field("email", &self.email)
            .finish_non_exhaustive()
    }
}

impl Account {
    pub fn path(dirs: &Dirs) -> PathBuf {
        dirs.config.join(ACCOUNT_FILE)
    }

    pub fn load(dirs: &Dirs) -> io::Result<Option<Self>> {
        let raw = match config::read_private(&Self::path(dirs), ACCOUNT_MAX) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        serde_json::from_slice(&raw).map(Some).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is not valid: {e}", Self::path(dirs).display()),
            )
        })
    }

    // 0600 in the 0700 config dir, replaced atomically
    pub fn save(&self, dirs: &Dirs) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        config::write_private(&dirs.config, ACCOUNT_FILE, &json)
    }

    // false when there was nothing to remove
    pub fn remove(dirs: &Dirs) -> io::Result<bool> {
        match fs::remove_file(Self::path(dirs)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn cfg(&self) -> CloudCfg {
        CloudCfg {
            url: self.url.clone(),
        }
    }

    pub fn api(&self) -> api::Api {
        api::Api::new(&self.cfg(), Some(self.token.clone()))
    }
}

// the stored account, or the "run proj login" error every cloud command shares
pub fn require_account(dirs: &Dirs) -> Result<Account, api::ApiError> {
    match Account::load(dirs) {
        Ok(Some(a)) => Ok(a),
        Ok(None) => Err(api::ApiError::NotSignedIn),
        Err(e) => Err(api::ApiError::Local(format!(
            "cannot read the cloud account: {e}"
        ))),
    }
}

// test keys and payloads come from the os so no fixed secret sits in the tests
#[cfg(test)]
pub(crate) fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    getrandom::fill(&mut b).unwrap();
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn scratch(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        env::temp_dir().join(format!(
            "proj-cloud-{tag}-{}",
            crate::crypto::trust::hex(&r)
        ))
    }

    fn account() -> Account {
        Account {
            url: "https://proj.sh".into(),
            machine_id: "m1".into(),
            token: "pjm_secret".into(),
            email: "a@b.c".into(),
            user_id: "u1".into(),
        }
    }

    #[test]
    fn urls_are_normalised_and_validated() {
        assert_eq!(
            CloudCfg::new(" https://proj.sh/ ").unwrap().url,
            "https://proj.sh"
        );
        assert_eq!(
            CloudCfg::new("http://127.0.0.1:8080").unwrap().url,
            "http://127.0.0.1:8080"
        );
        assert!(CloudCfg::new("proj.sh").is_err());
        assert!(CloudCfg::new("https://").is_err());
        assert!(CloudCfg::new("ftp://x").is_err());
    }

    #[test]
    fn plain_http_is_for_loopback_hosts_only() {
        for ok in [
            "http://localhost",
            "http://localhost:3000",
            "http://LOCALHOST:3000/",
            "http://127.0.0.1",
            "http://127.9.8.7:80",
            "http://[::1]:3000",
            "https://build.example.com",
        ] {
            assert!(CloudCfg::new(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://build.example.com",
            "http://build.example.com:3000/localhost",
            "http://localhost@build.example.com",
            "http://localhost.example.com",
            "http://10.0.0.5",
            "http://[::2]",
            "http://128.0.0.1",
        ] {
            let e = CloudCfg::new(bad).unwrap_err();
            assert!(e.contains("plain http"), "{bad}: {e}");
        }
    }

    #[test]
    fn an_authority_url_parsers_read_differently_is_refused() {
        for bad in [
            "http://evil.com\\@localhost",
            "http://evil.com\\@127.0.0.1:3000",
            "http://localhost\\evil.com",
            "https://proj.sh\\@evil.com",
            "http://evil.com@@localhost",
            "http://user@evil.com@localhost",
            "http://local%68ost",
            "http://evil.com%40localhost",
            "http://evil.com;@localhost",
            "http://[::1]%2f@evil.com",
        ] {
            assert!(!loopback_host(bad.split_once("://").unwrap().1), "{bad}");
            assert!(CloudCfg::new(bad).is_err(), "{bad}");
        }
        for ok in [
            "http://user@localhost:3000/a\\b",
            "http://localhost/?q=a@b",
            "https://proj.sh/x\\y",
        ] {
            assert!(CloudCfg::new(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn the_server_url_follows_flag_then_env_then_config_then_default() {
        let r = |f, e, c| CloudCfg::resolve(f, e, c).map(|(c, s)| (c.url, s));
        let all = r(
            Some("http://localhost:1"),
            Some("http://localhost:2"),
            Some("http://localhost:3"),
        );
        assert_eq!(all, Ok(("http://localhost:1".into(), Source::Flag)));
        let no_flag = r(
            None,
            Some("http://localhost:2/"),
            Some("http://localhost:3"),
        );
        assert_eq!(no_flag, Ok(("http://localhost:2".into(), Source::Env)));
        assert_eq!(
            r(None, Some("  "), Some("http://localhost:3")),
            Ok(("http://localhost:3".into(), Source::Config))
        );
        assert_eq!(
            r(None, None, None),
            Ok((DEFAULT_URL.into(), Source::Default))
        );
        assert!(
            r(Some("proj.sh"), None, None)
                .unwrap_err()
                .starts_with("--url:")
        );
        assert!(
            r(None, Some("nope"), None)
                .unwrap_err()
                .starts_with(URL_ENV)
        );
        assert!(
            r(None, None, Some("nope"))
                .unwrap_err()
                .contains("'server'")
        );
    }

    #[test]
    fn websocket_urls_follow_the_http_scheme() {
        let s = CloudCfg::new("https://proj.sh").unwrap();
        assert_eq!(
            s.ws_url("/ws/projects/p/guest"),
            "wss://proj.sh/ws/projects/p/guest"
        );
        let l = CloudCfg::new("http://localhost:8080").unwrap();
        assert_eq!(l.ws_url("/ws/x"), "ws://localhost:8080/ws/x");
        assert_eq!(s.pricing_url(), "https://proj.sh/pricing");
    }

    #[cfg(unix)]
    #[test]
    fn account_is_stored_private_and_round_trips() {
        let base = scratch("acct");
        let dirs = Dirs::under(&base);
        assert!(Account::load(&dirs).unwrap().is_none());
        assert!(!Account::remove(&dirs).unwrap());
        account().save(&dirs).unwrap();
        let mode = crate::sys::mode_of(Account::path(&dirs)) & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(Account::load(&dirs).unwrap(), Some(account()));
        let mut next = account();
        next.token = "pjm_other".into();
        next.save(&dirs).unwrap();
        assert_eq!(Account::load(&dirs).unwrap().unwrap().token, "pjm_other");
        assert!(Account::remove(&dirs).unwrap());
        assert!(Account::load(&dirs).unwrap().is_none());
        assert!(matches!(
            require_account(&dirs),
            Err(api::ApiError::NotSignedIn)
        ));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn debug_output_hides_the_token() {
        assert!(!format!("{:?}", account()).contains("pjm_secret"));
    }
}
