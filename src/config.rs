use crate::crypto::trust::{self, Identity, PeerKey, PublicKeys, Trust};
use crate::net::conn::Dialer;
use crate::proto::Name;
use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

pub const DEFAULT_PORT: u16 = crate::host::DEFAULT_PORT;
pub const CACHE_CAP_MAX: u64 = 10 << 30;
pub const CACHE_CAP_MIN: u64 = 256 << 20;
pub const CACHE_FREE_PCT: u64 = 20;
pub const MACHINE_NAME_MAX: usize = 64;
// sun_path is 104 bytes on macos and 108 on linux, both include the nul
const SOCK_PATH_MAX: usize = 100;
const ID_HEX: usize = 12;

pub const GUEST_TREE_FILE: &str = "tree.rkyv";
pub const LRU_FILE: &str = "lru.bin";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dirs {
    pub config: PathBuf,
    pub state: PathBuf,
    pub cache: PathBuf,
}

pub(crate) fn abs_env(key: &str) -> Option<PathBuf> {
    let v = env::var_os(key)?;
    let p = PathBuf::from(v);
    p.is_absolute().then_some(p)
}

// baked in at build time so a development binary never shares an installed proj's identity
pub const BUILD_HOME: Option<&str> = option_env!("PROJ_BUILD_HOME");
const _: () = assert!(
    build_home_valid(BUILD_HOME),
    "PROJ_BUILD_HOME must be an absolute path or start with ~/"
);

const fn build_home_valid(raw: Option<&str>) -> bool {
    match raw {
        None => true,
        Some(s) => {
            let b = s.as_bytes();
            (b.len() > 1 && b[0] == b'/') || (b.len() > 2 && b[0] == b'~' && b[1] == b'/')
        }
    }
}

pub fn expand_build_home(raw: &str, home: Option<&Path>) -> Option<PathBuf> {
    match raw.strip_prefix("~/") {
        Some(rest) => home.map(|h| h.join(rest)),
        None => Some(PathBuf::from(raw)).filter(|p| p.is_absolute()),
    }
}

// PROJ_HOME wins over the build-time home
pub(crate) fn proj_home() -> Option<PathBuf> {
    abs_env("PROJ_HOME")
        .or_else(|| BUILD_HOME.and_then(|raw| expand_build_home(raw, user_home().as_deref())))
}

// the user's home: HOME on unix, the profile folder on windows, where HOME is a git bash convention
pub(crate) fn user_home() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        abs_env("HOME")
    }
    #[cfg(windows)]
    {
        crate::sys::paths::known_folder(crate::sys::paths::Known::Profile)
    }
}

pub(crate) fn home() -> io::Result<PathBuf> {
    user_home().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            if cfg!(windows) {
                "the user profile folder is unknown"
            } else {
                "HOME is not set to an absolute path"
            },
        )
    })
}

impl Dirs {
    // PROJ_HOME roots all three directories, which keeps several identities apart on one machine
    pub fn discover() -> io::Result<Self> {
        if let Some(base) = proj_home() {
            return Ok(Self::under(&base));
        }
        Self::platform(&home()?)
    }

    pub fn under(base: &Path) -> Self {
        Self {
            config: base.join("config"),
            state: base.join("state"),
            cache: base.join("cache"),
        }
    }

    #[cfg(target_os = "macos")]
    fn platform(home: &Path) -> io::Result<Self> {
        let support = home.join("Library/Application Support/proj");
        Ok(Self {
            state: support.join("state"),
            config: support,
            cache: home.join("Library/Caches/proj"),
        })
    }

    // roaming settings, machine-local state and cache, as windows apps keep them
    #[cfg(windows)]
    fn platform(_home: &Path) -> io::Result<Self> {
        use crate::sys::paths::{Known, known_folder};
        let missing = |what: &str| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("the {what} folder is unknown"),
            )
        };
        let roaming =
            known_folder(Known::RoamingAppData).ok_or_else(|| missing("roaming app data"))?;
        let local = known_folder(Known::LocalAppData).ok_or_else(|| missing("local app data"))?;
        Ok(Self {
            config: roaming.join("proj"),
            state: local.join("proj").join("state"),
            cache: local.join("proj").join("cache"),
        })
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn platform(home: &Path) -> io::Result<Self> {
        let xdg = |key: &str, fallback: &str| {
            abs_env(key)
                .unwrap_or_else(|| home.join(fallback))
                .join("proj")
        };
        Ok(Self {
            config: xdg("XDG_CONFIG_HOME", ".config"),
            state: xdg("XDG_STATE_HOME", ".local/state"),
            cache: xdg("XDG_CACHE_HOME", ".cache"),
        })
    }

    pub fn ensure(&self) -> io::Result<()> {
        ensure_private_dir(&self.config)?;
        ensure_private_dir(&self.state)?;
        ensure_private_dir(&self.cache)?;
        crate::guest::retain::schedule(self);
        Ok(())
    }

    pub fn trust_dir(&self) -> &Path {
        &self.config
    }

    // one state dir per hosted root, so two projects never share an index
    pub fn project_dir(&self, root: &Path) -> PathBuf {
        self.state.join("projects").join(path_id(root))
    }

    pub fn host_state_root(&self) -> PathBuf {
        self.state.join("hosts")
    }

    pub fn host_state_dir(&self, host: &PeerKey) -> PathBuf {
        self.host_state_root().join(host.fpr_hex())
    }

    pub fn blob_cache_dir(&self, host: &PeerKey) -> PathBuf {
        self.cache.join(host.fpr_hex())
    }

    fn preferred_run_dir(&self) -> PathBuf {
        self.state.join("run")
    }

    fn fallback_run_dir() -> PathBuf {
        env::temp_dir().join(format!("proj-{}", crate::sys::capacity::user_tag()))
    }

    pub fn run_dirs(&self) -> [PathBuf; 2] {
        [self.preferred_run_dir(), Self::fallback_run_dir()]
    }

    // a socket path that fits sun_path; the private tmp fallback covers very long home dirs
    pub fn ctl_socket(&self, role: &str, id: &str) -> io::Result<PathBuf> {
        self.ctl_socket_candidates(role, id)?
            .into_iter()
            .next()
            .ok_or_else(|| io::Error::other("no control socket path"))
    }

    // every run dir whose socket path fits, in preference order
    pub fn ctl_socket_candidates(&self, role: &str, id: &str) -> io::Result<Vec<PathBuf>> {
        let file = format!("{role}-{id}.sock");
        let mut out = Vec::new();
        let mut err = None;
        for dir in self.run_dirs() {
            let p = dir.join(&file);
            if p.as_os_str().len() <= SOCK_PATH_MAX {
                match ensure_private_dir(&dir) {
                    Ok(()) => out.push(p),
                    Err(e) => err = Some(e),
                }
            }
        }
        if !out.is_empty() {
            return Ok(out);
        }
        Err(err.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "control socket path is too long; set PROJ_HOME to a shorter directory",
            )
        }))
    }

    pub fn ctl_sockets(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for dir in self.run_dirs() {
            if trust::check_private_dir(&dir).is_err() {
                continue;
            }
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "sock") && !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        out.sort();
        out
    }
}

pub fn path_id(p: &Path) -> String {
    let canon = crate::sys::paths::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let h = blake3::hash(canon.as_os_str().as_encoded_bytes());
    let mut s = trust::hex(&h.as_bytes()[..ID_HEX / 2]);
    s.truncate(ID_HEX);
    s
}

pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    trust::ensure_private_dir(dir)
}

pub fn check_private_dir(dir: &Path) -> io::Result<()> {
    trust::check_private_dir(dir)
}

pub fn open_private(p: &Path) -> io::Result<fs::File> {
    trust::open_private(p)
}

pub fn read_private(p: &Path, max: u64) -> io::Result<Vec<u8>> {
    let f = open_private(p)?;
    let mut out = Vec::new();
    f.take(max + 1).read_to_end(&mut out)?;
    if out.len() as u64 > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is larger than {max} bytes", p.display()),
        ));
    }
    Ok(out)
}

// 0600 file in a 0700 dir, replaced atomically
pub fn write_private(dir: &Path, name: &str, data: &[u8]) -> io::Result<()> {
    ensure_private_dir(dir)?;
    trust::write_atomic(dir, name, data)
}

pub fn free_bytes(path: &Path) -> io::Result<u64> {
    let mut p = path;
    // the cache dir may not exist yet; measure the filesystem it will live on
    loop {
        match crate::sys::capacity::avail_bytes(p) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::NotFound => match p.parent() {
                Some(parent) => p = parent,
                None => return Err(io::ErrorKind::NotFound.into()),
            },
            Err(e) => return Err(e),
        }
    }
}

pub fn cache_cap_for_free(free: u64) -> u64 {
    (free / 100)
        .saturating_mul(CACHE_FREE_PCT)
        .min(CACHE_CAP_MAX)
}

// what earlier sessions left in the cache, from the size index each host's cache keeps, so no blob is visited
fn cached_bytes(cache_dir: &Path) -> u64 {
    let Ok(hosts) = fs::read_dir(cache_dir) else {
        return 0;
    };
    hosts
        .flatten()
        .filter_map(|h| crate::index::persist::load_lru(&h.path().join(LRU_FILE)))
        .flatten()
        .fold(0, |sum, (_, size, _)| sum.saturating_add(size))
}

// space the cache already holds counts as available, or a full disk would shrink the cap at every join
pub fn default_cache_cap(cache_dir: &Path) -> io::Result<u64> {
    Ok(cache_cap_for_free(
        free_bytes(cache_dir)?.saturating_add(cached_bytes(cache_dir)),
    ))
}

// the default ram tier is a quarter of the memory available at join, never below this
pub const RAM_DEFAULT_DIV: u64 = 4;
pub const RAM_DEFAULT_MIN: u64 = 64 << 20;

pub fn ram_cap_for_avail(avail: u64) -> u64 {
    (avail / RAM_DEFAULT_DIV).max(RAM_DEFAULT_MIN)
}

// None when the machine's available memory cannot be measured
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn default_ram_cap() -> Option<u64> {
    crate::guest::ramcache::available_memory().map(|m| ram_cap_for_avail(m.avail))
}

#[cfg(windows)]
pub fn default_ram_cap() -> Option<u64> {
    crate::sys::capacity::memory().map(|(avail, _)| ram_cap_for_avail(avail))
}

// a size such as "8G" for the ram tier
pub fn parse_ram_size(s: &str) -> Result<u64, String> {
    parse_size(s)
}

pub fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let split = t
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    if num.is_empty() {
        return Err(format!(
            "'{s}' is not a size (examples: 2G, 512M, 1073741824)"
        ));
    }
    let mult: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        u => return Err(format!("unknown size unit '{u}' (use K, M, G or T)")),
    };
    let bytes = if num.contains('.') {
        let v: f64 = num
            .parse()
            .map_err(|_| format!("'{num}' is not a number"))?;
        let b = v * mult as f64;
        if !b.is_finite() || b < 0.0 || b >= u64::MAX as f64 {
            return Err(format!("'{s}' is out of range"));
        }
        b as u64
    } else {
        num.parse::<u64>()
            .ok()
            .and_then(|v| v.checked_mul(mult))
            .ok_or_else(|| format!("'{s}' is out of range"))?
    };
    if bytes < CACHE_CAP_MIN {
        return Err(format!(
            "cache size must be at least {} MiB",
            CACHE_CAP_MIN >> 20
        ));
    }
    Ok(bytes)
}

fn clean_label(raw: &str) -> String {
    let s: String = raw
        .trim()
        .chars()
        .map(|c| if c.is_control() || c == '/' { '-' } else { c })
        .take(MACHINE_NAME_MAX)
        .collect();
    s.trim().to_string()
}

fn static_name(s: &'static str) -> Name {
    Name::new(s).expect("static names are valid")
}

pub fn project_name(root: &Path) -> Name {
    let base = root
        .file_name()
        .map(|n| clean_label(&n.to_string_lossy()))
        .unwrap_or_default();
    Name::new(&base).unwrap_or_else(|_| static_name("project"))
}

pub fn machine_name(arg: Option<&str>) -> Result<Name, String> {
    if let Some(a) = arg {
        let t = a.trim();
        if t.is_empty()
            || t.chars().count() > MACHINE_NAME_MAX
            || t.chars().any(|c| c.is_control() || c == '/')
        {
            return Err(format!(
                "'{a}' is not a usable name: no control characters or '/', at most {MACHINE_NAME_MAX} characters"
            ));
        }
        return Name::new(t).map_err(|e| format!("'{a}' is not a usable name: {e:?}"));
    }
    let detected = std::process::Command::new("hostname")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| clean_label(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default();
    let short = detected.split('.').next().unwrap_or("").to_string();
    Ok(Name::new(&short).unwrap_or_else(|_| static_name("proj")))
}

// what a padded session calls with the folder its project got in the base
#[cfg(windows)]
pub type MountHook = Arc<dyn Fn(&Path) + Send + Sync>;

pub struct GuestCfg {
    pub mount: PathBuf,
    pub dialer: Arc<dyn Dialer>,
    pub host_key: Option<PublicKeys>,
    pub repair: bool,
    // a viewer: the host refuses its writes, and the mount refuses them before they are sent
    pub read_only: bool,
    pub allow_other: bool,
    pub cache_cap: u64,
    // the memory read tier in front of the disk cache: None is off, Some is its byte cap
    pub ram: Option<u64>,
    pub name: Name,
    pub identity: Arc<Identity>,
    pub trust: Arc<Trust>,
    pub dirs: Dirs,
    // a padded volume this session attaches to as one project folder, instead of mounting at `mount`
    #[cfg(windows)]
    pub base: Option<Arc<crate::guest::base::Base>>,
    // told where a padded project shows once it is mounted there, which only the base's table decides
    #[cfg(windows)]
    pub on_mount: Option<MountHook>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_build_home_expands_tilde_and_rejects_relative_paths() {
        let home = Path::new("/Users/me");
        assert_eq!(
            expand_build_home("~/.proj-dev", Some(home)),
            Some(PathBuf::from("/Users/me/.proj-dev"))
        );
        assert_eq!(
            expand_build_home("/srv/proj-dev", None),
            Some(PathBuf::from("/srv/proj-dev"))
        );
        assert_eq!(expand_build_home("~/.proj-dev", None), None);
        assert_eq!(expand_build_home("proj-dev", Some(home)), None);
        assert!(build_home_valid(None));
        assert!(build_home_valid(Some("~/x")));
        assert!(build_home_valid(Some("/x")));
        assert!(!build_home_valid(Some("~")));
        assert!(!build_home_valid(Some("x")));
        assert!(!build_home_valid(Some("")));
    }

    #[test]
    fn sizes_parse_with_units_and_reject_garbage() {
        assert_eq!(parse_size("2G"), Ok(2 << 30));
        assert_eq!(parse_size("512mib"), Ok(512 << 20));
        assert_eq!(parse_size("1.5G"), Ok(3 << 29));
        assert_eq!(parse_size("1073741824"), Ok(1 << 30));
        assert!(parse_size("1M").is_err());
        assert!(parse_size("G").is_err());
        assert!(parse_size("5X").is_err());
        assert!(parse_size("99999999999T").is_err());
        assert!(parse_size("-1G").is_err());
    }

    #[test]
    fn ram_sizes_parse_like_cache_sizes_and_the_default_is_a_quarter_of_available() {
        assert_eq!(parse_ram_size("8G"), Ok(8 << 30));
        assert_eq!(parse_ram_size("512M"), Ok(512 << 20));
        assert!(parse_ram_size("8X").is_err());
        assert!(parse_ram_size("").is_err());
        assert_eq!(ram_cap_for_avail(16 << 30), 4 << 30);
        assert_eq!(ram_cap_for_avail(100 << 20), RAM_DEFAULT_MIN);
        assert_eq!(ram_cap_for_avail(0), RAM_DEFAULT_MIN);
    }

    #[test]
    fn the_default_ram_cap_is_measured_from_this_machine() {
        let cap = default_ram_cap().expect("memory is measurable");
        assert!(cap >= RAM_DEFAULT_MIN);
    }

    #[test]
    fn cache_cap_is_bounded_by_free_space_and_ceiling() {
        assert_eq!(cache_cap_for_free(1 << 40), CACHE_CAP_MAX);
        assert_eq!(cache_cap_for_free(10 << 30), (10u64 << 30) / 100 * 20);
        assert_eq!(cache_cap_for_free(100 << 20), (100u64 << 20) / 100 * 20);
        assert_eq!(cache_cap_for_free(0), 0);
    }

    #[test]
    fn what_the_cache_holds_is_summed_from_each_hosts_index() {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let base = std::env::temp_dir().join(format!("proj-cap-{}", crate::crypto::trust::hex(&r)));
        assert_eq!(cached_bytes(&base), 0);
        for (host, size) in [("a", 3u64), ("b", 4)] {
            fs::create_dir_all(base.join(host)).unwrap();
            let entry = ([size as u8; 32], size << 20, 1);
            crate::index::persist::save_lru(&base.join(host).join(LRU_FILE), &[entry]).unwrap();
        }
        fs::create_dir_all(base.join("empty")).unwrap();
        assert_eq!(cached_bytes(&base), 7 << 20);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn socket_paths_fit_and_names_are_clean() {
        let d = Dirs::under(Path::new("/tmp/x"));
        assert_eq!(d.config, Path::new("/tmp/x/config"));
        assert_eq!(project_name(Path::new("/a/my proj")).as_str(), "my proj");
        assert_eq!(project_name(Path::new("/")).as_str(), "project");
        assert!(machine_name(Some("bad\x1bname")).is_err());
        assert_eq!(machine_name(Some(" vm1 ")).unwrap().as_str(), "vm1");
        let long = Dirs::under(&PathBuf::from(format!("/{}", "d".repeat(200))));
        let p = long.ctl_socket("host", "0123456789ab").unwrap();
        assert!(p.as_os_str().len() <= SOCK_PATH_MAX);
        let _ = fs::remove_file(&p);
    }
}
