//! Configuration: `~/.config/turbotap/config.json` (legacy
//! `~/.config/iphone-wda/config.json`), env overrides and cache locations.
//!
//! Env vars: `WDA_CONFIG`, `WDA_URL`, `WDA_DEVICE`, `WDA_UDID` (`IPHONE_UDID`),
//! `WDA_MAC_HOST`, `WDA_PASSCODE`, `WDA_PASSCODE_CMD`, `TURBOTAP_TYPING_FREQ`,
//! `TURBOTAP_DAEMON`, `TURBOTAP_ALLOWED_APPS`, `TURBOTAP_STOP_FILE`, `WDA_OCR`, `TESSDATA_PREFIX`, `WDA_TURBO`,
//! `WDA_CONDITIONAL_SHOT`, `WDA_OCR_WORKERS`.
//!
//! Everything is read at call time (or per [`reload`]) so the warm daemon applies
//! each caller's environment exactly as a fresh process would.
use crate::error::{Error, Result};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// Seconds before re-applying `/appium/settings` for the same WDA session.
pub const SESSION_SETTINGS_TTL: f64 = 1800.0;

/// Active per-request environment snapshot installed by the warm daemon while
/// holding its request execution lock, so worker/helper threads read the
/// caller's environment without mutating process-global `environ`.
static REQUEST_ENV: RwLock<Option<Arc<HashMap<String, String>>>> = RwLock::new(None);

pub(crate) struct RequestEnvGuard {
    prev: Option<Arc<HashMap<String, String>>>,
}

impl Drop for RequestEnvGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        *REQUEST_ENV.write().unwrap_or_else(|e| e.into_inner()) = prev;
    }
}

/// Install an isolated environment snapshot for one daemon request without
/// calling `std::env::set_var`. Restored on drop (including on panic).
pub(crate) fn push_request_env(env: HashMap<String, String>) -> RequestEnvGuard {
    let mut guard = REQUEST_ENV.write().unwrap_or_else(|e| e.into_inner());
    let prev = guard.replace(Arc::new(env));
    RequestEnvGuard { prev }
}

/// Apply the active daemon request environment (if any) to a child `Command`
/// via `env_clear()` + `envs(...)`.
pub fn apply_command_env(cmd: &mut std::process::Command) {
    let map = REQUEST_ENV.read().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(map) = map {
        cmd.env_clear();
        cmd.envs(map.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
}

pub fn home() -> PathBuf {
    env_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

pub fn temp_dir() -> PathBuf {
    let guard = REQUEST_ENV.read().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_ref() {
        if let Some(dir) = map.get("TMPDIR").filter(|s| !s.is_empty()) {
            return PathBuf::from(dir);
        }
        return PathBuf::from("/tmp");
    }
    drop(guard);
    std::env::temp_dir()
}

/// `os.path.expanduser`.
pub fn expanduser(p: &str) -> PathBuf {
    if p == "~" {
        return home();
    }
    if let Some(rest) = p.strip_prefix("~/") {
        return home().join(rest);
    }
    PathBuf::from(p)
}

pub fn env(key: &str) -> Option<String> {
    let guard = REQUEST_ENV.read().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_ref() {
        return map.get(key).cloned();
    }
    drop(guard);
    std::env::var(key).ok()
}

pub fn env_os(key: &str) -> Option<std::ffi::OsString> {
    let guard = REQUEST_ENV.read().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_ref() {
        return map.get(key).map(std::ffi::OsString::from);
    }
    drop(guard);
    std::env::var_os(key)
}

/// Env var that is set and non-empty.
pub fn env_nonempty(key: &str) -> Option<String> {
    env(key).filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Default)]
pub struct Config {
    pub path: PathBuf,
    /// The parsed config.json (an empty object when missing or invalid).
    pub raw: Value,
    pub mac_host: String,
    /// `app_prefer` with casefolded keys.
    pub app_prefer: HashMap<String, String>,
    /// Why config.json exists but could not be used (unreadable, not a JSON object,
    /// or changing while read). None when it loaded or is genuinely absent. The app
    /// guard fails every input closed while this is set.
    pub load_error: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct FileMetaStamp {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) ctime: i64,
    pub(crate) ctime_nsec: i64,
    pub(crate) mtime: i64,
    pub(crate) mtime_nsec: i64,
    pub(crate) len: u64,
}

impl FileMetaStamp {
    pub(crate) fn from(m: &std::fs::Metadata) -> FileMetaStamp {
        FileMetaStamp {
            dev: m.dev(),
            ino: m.ino(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            len: m.len(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct FileStamp {
    pub(crate) path: PathBuf,
    pub(crate) meta: FileMetaStamp,
}

impl FileStamp {
    pub(crate) fn from_meta(path: &Path, m: &std::fs::Metadata) -> FileStamp {
        FileStamp {
            path: crate::skills::abspath(path),
            meta: FileMetaStamp::from(m),
        }
    }
}

/// How a read relates to concurrent changes of the file.
pub(crate) enum ReadStability {
    /// Same `(dev, ino, ctime, mtime, len)` before and after, old enough to cache.
    Stable(FileStamp),
    /// Unchanged during the read, but too recent to cache (see [`RACY_WINDOW`]).
    Racy,
    /// The file changed while it was read.
    Changed,
}

/// Read a UTF-8 file and say whether the contents are a consistent snapshot.
pub(crate) fn read_to_string_checked(path: &Path) -> std::io::Result<(String, ReadStability)> {
    use std::io::Read;
    let abs = crate::skills::abspath(path);
    let mut f = std::fs::File::open(path)?;
    let before = FileMetaStamp::from(&f.metadata()?);
    let mut s = String::new();
    f.read_to_string(&mut s)?;
    let after = std::fs::metadata(path).ok().map(|m| FileMetaStamp::from(&m));
    let st = if after.as_ref() != Some(&before) || s.len() as u64 != before.len {
        ReadStability::Changed
    } else if before.is_racy() {
        ReadStability::Racy
    } else {
        ReadStability::Stable(FileStamp { path: abs, meta: before })
    };
    Ok((s, st))
}

/// Read a UTF-8 file and return `(contents, Some(stamp))` only when the path
/// resolves to the same `(dev, ino, ctime, mtime, len)` before and after reading,
/// the byte count matches `len`, and the stamp is not racy. Otherwise
/// `Ok((contents, None))` so callers never cache an unstable or ambiguous snapshot.
pub(crate) fn read_to_string_stamped(path: &Path) -> std::io::Result<(String, Option<FileStamp>)> {
    let (s, st) = read_to_string_checked(path)?;
    Ok((s, if let ReadStability::Stable(stamp) = st { Some(stamp) } else { None }))
}

/// A stamp younger than this cannot be trusted: file timestamps come from a coarse
/// kernel clock (a few ms), so a same-length rewrite within the same tick would keep
/// an identical `(ctime, mtime, len)` and a cache would serve the old contents
/// forever (git's "racy" files). Such reads are used but never cached.
pub(crate) const RACY_WINDOW: f64 = 0.05;

impl FileMetaStamp {
    fn is_racy(&self) -> bool {
        let now = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_secs_f64(),
            Err(_) => return true,
        };
        let t = |secs: i64, nsec: i64| secs as f64 + nsec as f64 / 1e9;
        let newest = t(self.ctime, self.ctime_nsec).max(t(self.mtime, self.mtime_nsec));
        now - newest <= RACY_WINDOW
    }
}

/// Test helper: wait until files written so far are old enough to be cached.
#[cfg(test)]
pub(crate) fn settle_racy_window() {
    std::thread::sleep(std::time::Duration::from_secs_f64(RACY_WINDOW + 0.03));
}

/// An existing symlink among `p`'s ancestors whose target cannot be resolved.
fn broken_link_ancestor(p: &Path) -> Option<PathBuf> {
    p.ancestors().skip(1).filter(|a| !a.as_os_str().is_empty()).find_map(|a| {
        let lm = std::fs::symlink_metadata(a).ok()?;
        (lm.file_type().is_symlink() && std::fs::metadata(a).is_err()).then(|| a.to_path_buf())
    })
}

/// `metadata(p)`, telling a genuinely absent entry (Ok(None)) apart from one that
/// exists but cannot be resolved: a dangling or unreadable symlink at `p` or on its
/// path, permissions, I/O (Err). Only the former may mean "no config".
pub(crate) fn stat_config_entry(p: &Path) -> std::result::Result<Option<std::fs::Metadata>, String> {
    match std::fs::symlink_metadata(p) {
        Ok(lm) => match std::fs::metadata(p) {
            Ok(m) => Ok(Some(m)),
            Err(e) if lm.file_type().is_symlink() => Err(format!("{} is a link whose target cannot be read: {e}", p.display())),
            Err(e) => Err(format!("cannot stat {}: {e}", p.display())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match broken_link_ancestor(p) {
            Some(a) => Err(format!("{} cannot be resolved: {} is a link whose target is missing", p.display(), a.display())),
            None => Ok(None),
        },
        Err(e) => Err(format!("cannot stat {}: {e}", p.display())),
    }
}

/// Where config.json is: `(path, metadata, stat error)`. Metadata None and no error
/// means genuinely absent; an entry that exists but cannot be resolved (dangling
/// symlink, permissions, I/O) is reported so it is never mistaken for "no config".
fn resolve_config_path_and_meta() -> (PathBuf, Option<std::fs::Metadata>, Option<String>) {
    let stat = stat_config_entry;
    if let Some(p) = env_nonempty("WDA_CONFIG") {
        let ep = expanduser(&p);
        return match stat(&ep) {
            Ok(m) => (ep, m, None),
            Err(e) => (ep, None, Some(e)),
        };
    }
    let h = home();
    let primary = h.join(".config/turbotap/config.json");
    match stat(&primary) {
        Ok(Some(m)) => return (primary, Some(m), None),
        Ok(None) => {}
        Err(e) => return (primary, None, Some(e)),
    }
    let legacy = h.join(".config/iphone-wda/config.json");
    match stat(&legacy) {
        Ok(Some(m)) => return (legacy, Some(m), None),
        Ok(None) => {}
        Err(e) => return (legacy, None, Some(e)),
    }
    (primary, None, None)
}

/// Read and parse config.json, retrying a read that raced a writer. Ok(Some(stamp))
/// only for a stable read.
fn read_config_object(path: &Path) -> std::result::Result<(Value, Option<FileStamp>), String> {
    let mut last = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        let (text, st) = read_to_string_checked(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let stamp = match st {
            ReadStability::Stable(stamp) => Some(stamp),
            // A consistent but very recent snapshot: use it, never cache it.
            ReadStability::Racy => None,
            ReadStability::Changed => {
                last = format!("{} changed while being read", path.display());
                continue;
            }
        };
        return match serde_json::from_str::<Value>(&text) {
            Ok(v) if v.is_object() => Ok((v, stamp)),
            Ok(_) => Err(format!("{} is not a JSON object", path.display())),
            Err(e) => Err(format!("{} is not valid JSON: {e}", path.display())),
        };
    }
    Err(last)
}

fn load_config_from(
    path: PathBuf,
    exists: bool,
    stat_error: Option<String>,
    mac_host_env: Option<&str>,
) -> (Config, Option<String>, Option<FileStamp>) {
    let mut cache_stamp = None;
    let mut load_error = stat_error;
    let raw = if exists && load_error.is_none() {
        match read_config_object(&path) {
            Ok((v, stamp)) => {
                cache_stamp = stamp;
                v
            }
            Err(e) => {
                load_error = Some(e);
                Value::Object(Default::default())
            }
        }
    } else {
        Value::Object(Default::default())
    };
    let file_mac_host = raw.get("mac_host").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(String::from);
    let mac_host = mac_host_env
        .map(String::from)
        .or_else(|| file_mac_host.clone())
        .unwrap_or_else(|| "mac".to_string());
    let mut app_prefer = HashMap::new();
    if let Some(m) = raw.get("app_prefer").and_then(|v| v.as_object()) {
        for (k, v) in m {
            if let Some(s) = v.as_str() {
                app_prefer.insert(crate::text::casefold(k), s.to_string());
            }
        }
    }
    (Config { path, raw, mac_host, app_prefer, load_error }, file_mac_host, cache_stamp)
}

impl Config {
    pub fn load() -> Config {
        let (path, meta, stat_error) = resolve_config_path_and_meta();
        let mac_host_env = env_nonempty("WDA_MAC_HOST");
        load_config_from(path, meta.is_some(), stat_error, mac_host_env.as_deref()).0
    }

    pub fn get(&self, key: &str) -> &Value {
        crate::json::get(&self.raw, key)
    }
}

pub fn default_config_path() -> PathBuf {
    resolve_config_path_and_meta().0
}

struct CachedConfig {
    /// `Some(stamp)` only for verified, stable, valid-JSON reads; `None` for
    /// missing, unreadable, invalid, or concurrently modified files so they are
    /// never served from cache on the next `reload()`.
    stamp: Option<FileStamp>,
    mac_host_env: Option<String>,
    file_mac_host: Option<String>,
    config: Arc<Config>,
}

static CURRENT: RwLock<Option<CachedConfig>> = RwLock::new(None);

/// The active configuration (loaded on first use).
pub fn current() -> Arc<Config> {
    if let Some(c) = CURRENT.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return c.config.clone();
    }
    reload()
}

/// Re-read env-derived configuration (the daemon calls this per request).
/// Skips re-reading and re-parsing `config.json` only when the resolved path and
/// `(dev, ino, ctime, mtime, len)` match a previously verified stable read.
pub fn reload() -> Arc<Config> {
    let (path, meta, stat_error) = resolve_config_path_and_meta();
    let lookup_stamp = meta.as_ref().map(|m| FileStamp::from_meta(&path, m));
    let mac_host_env = env_nonempty("WDA_MAC_HOST");
    if let Some(ref cur_stamp) = lookup_stamp {
        let guard = CURRENT.read().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.as_ref() {
            if cached.stamp.as_ref() == Some(cur_stamp) {
                if cached.mac_host_env == mac_host_env && cached.config.path == path {
                    return cached.config.clone();
                }
                // Only WDA_MAC_HOST or the unnormalized display path changed;
                // reuse the parsed JSON without disk I/O.
                let mut cfg = (*cached.config).clone();
                cfg.path = path;
                cfg.mac_host = mac_host_env
                    .clone()
                    .or_else(|| cached.file_mac_host.clone())
                    .unwrap_or_else(|| "mac".to_string());
                let file_mac_host = cached.file_mac_host.clone();
                let stamp = cached.stamp.clone();
                drop(guard);
                let arc = Arc::new(cfg);
                *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some(CachedConfig {
                    stamp,
                    mac_host_env,
                    file_mac_host,
                    config: arc.clone(),
                });
                return arc;
            }
        }
    }
    let (cfg, file_mac_host, cache_stamp) = load_config_from(path, meta.is_some(), stat_error, mac_host_env.as_deref());
    let mut guard = CURRENT.write().unwrap_or_else(|e| e.into_inner());
    if let (Some(ref stamp), Some(cached)) = (&cache_stamp, guard.as_ref()) {
        if cached.stamp.as_ref() == Some(stamp)
            && cached.mac_host_env == mac_host_env
            && cached.config.path == cfg.path
        {
            return cached.config.clone();
        }
    }
    let arc = Arc::new(cfg);
    *guard = Some(CachedConfig {
        stamp: cache_stamp,
        mac_host_env,
        file_mac_host,
        config: arc.clone(),
    });
    arc
}

thread_local! {
    static CACHE_DIR_OVERRIDE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// `~/.cache/turbotap` (tests redirect it per thread with [`override_cache_dir`]).
pub fn cache_dir() -> PathBuf {
    if let Some(p) = CACHE_DIR_OVERRIDE.with(|c| c.borrow().clone()) {
        return p;
    }
    expanduser("~/.cache/turbotap")
}

pub struct CacheDirGuard(Option<PathBuf>);

impl Drop for CacheDirGuard {
    fn drop(&mut self) {
        let prev = self.0.take();
        CACHE_DIR_OVERRIDE.with(|c| *c.borrow_mut() = prev);
    }
}

/// Redirect [`cache_dir`] on this thread until the guard drops.
pub fn override_cache_dir(p: &Path) -> CacheDirGuard {
    let prev = CACHE_DIR_OVERRIDE.with(|c| c.borrow_mut().replace(p.to_path_buf()));
    CacheDirGuard(prev)
}

/// Which device-identity sources outrank config.json for this invocation:
/// `(url override, udid override, device chosen explicitly)` from CLI args and env
/// (same precedence as [`resolve_device_settings`]). The app guard uses them to pick
/// the policy of the device actually addressed.
pub fn device_overrides(url_arg: Option<&str>, device_arg: Option<&str>, udid_arg: Option<&str>) -> (Option<String>, Option<String>, bool) {
    let url = url_arg.filter(|s| !s.is_empty()).map(String::from).or_else(|| env_nonempty("WDA_URL"));
    let udid = udid_arg
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| env_nonempty("WDA_UDID"))
        .or_else(|| env_nonempty("IPHONE_UDID"));
    let explicit = device_arg.is_some_and(|s| !s.is_empty()) || env_nonempty("WDA_DEVICE").is_some();
    (url, udid, explicit)
}

/// The device key named by `--device`, `WDA_DEVICE` or `default_device` (same
/// precedence as [`resolve_device_settings`]).
pub fn selected_device_key(device_arg: Option<&str>) -> Option<String> {
    device_arg
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| env_nonempty("WDA_DEVICE"))
        .or_else(|| current().get("default_device").as_str().filter(|s| !s.is_empty()).map(String::from))
}

/// The device one invocation talks to, resolved once so the WDA endpoint, UDID,
/// device key, allowlist and stop file all describe the same phone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceTarget {
    /// WDA base URL (None: nothing configured; the caller reports it).
    pub url: Option<String>,
    pub udid: String,
    /// The config.json device key the endpoint belongs to (or the unconfigured name
    /// given with `--device`/`WDA_DEVICE`).
    pub dev_key: Option<String>,
    /// Set when the selected device and the `--url`/`--udid` overrides contradict
    /// each other or match several records ([`crate::guard::policy_device`]). Then
    /// nothing may act on a phone; `url`/`udid` fall back to the plain precedence
    /// (override, else the selected record) so read-only commands still work.
    pub identity_error: Option<String>,
    /// The socket addresses `url` resolved to while the identity was checked; the
    /// client connects only to these ([`crate::wda::WdaClient::pin_addrs`]).
    pub addrs: Vec<std::net::SocketAddr>,
}

/// Resolve the target device from CLI args, env and config.json. Overrides
/// (`--url`/`WDA_URL`, `--udid`/`WDA_UDID`/`IPHONE_UDID`) pick the configured
/// device they describe, and its other fields come from that same record: a
/// URL-only override for device B uses B's UDID and key, a UDID-only override for B
/// connects to B's URL.
pub fn resolve_target(url_arg: Option<&str>, device_arg: Option<&str>, udid_arg: Option<&str>) -> DeviceTarget {
    let cfg = current();
    let (url_ov, udid_ov, explicit) = device_overrides(url_arg, device_arg, udid_arg);
    let selected = selected_device_key(device_arg);
    let devices = cfg.get("devices");
    let rec = |k: &str| crate::json::get(devices, k);
    let str_of = |v: &Value| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let fields = |r: &Value| {
        (
            url_ov.clone().or_else(|| str_of(crate::json::get(r, "url"))),
            udid_ov.clone().or_else(|| str_of(crate::json::get(r, "udid"))).unwrap_or_default(),
        )
    };
    let mut ids = crate::guard::EndpointIds::default();
    let resolved = crate::guard::policy_device_with(
        &cfg.raw,
        selected.as_deref(),
        explicit,
        url_ov.as_deref(),
        udid_ov.as_deref(),
        &mut ids,
    );
    let mut t = match resolved {
        Ok(Some(k)) => {
            let (url, udid) = fields(rec(&k));
            DeviceTarget { url, udid, dev_key: Some(k), identity_error: None, addrs: Vec::new() }
        }
        Ok(None) => {
            // No configured record: only overrides (or an unconfigured --device name).
            let (url, udid) = fields(&crate::json::NULL);
            DeviceTarget { url, udid, dev_key: selected, identity_error: None, addrs: Vec::new() }
        }
        Err(e) => {
            let (url, udid) = fields(selected.as_deref().map(rec).unwrap_or(&crate::json::NULL));
            DeviceTarget { url, udid, dev_key: selected, identity_error: Some(e), addrs: Vec::new() }
        }
    };
    // The same resolution the identity check used (cached), so the transport can be
    // bound to exactly the addresses that were checked.
    if let Some(u) = t.url.as_deref() {
        t.addrs = ids.addrs(u).unwrap_or_default();
    }
    t
}

/// `(url, udid, device_key)` of [`resolve_target`]; Err when no WDA URL is configured.
pub fn resolve_device_settings(
    url_arg: Option<&str>,
    device_arg: Option<&str>,
    udid_arg: Option<&str>,
) -> Result<(String, String, Option<String>)> {
    let t = resolve_target(url_arg, device_arg, udid_arg);
    let url = t.url.ok_or_else(no_url_error)?;
    Ok((url, t.udid, t.dev_key))
}

pub fn no_url_error() -> Error {
    Error::runtime(format!(
        "No WDA URL configured. Pass --url http://<iphone-ip>:8100, set WDA_URL, or configure {}",
        current().path.display()
    ))
}

/// Read a child's pipe to its end on another thread. A background process the child
/// left behind can hold the pipe open long after the child exits, so callers take the
/// bytes with [`pipe_bytes`] and a deadline instead of joining the thread.
pub(crate) fn read_pipe<R: std::io::Read + Send + 'static>(pipe: Option<R>) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    crate::clock::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut buf);
        }
        let _ = tx.send(buf);
    });
    rx
}

/// The bytes of a [`read_pipe`] reader, or None when the pipe is still open at
/// `deadline` ([`crate::clock::real_now`] time).
pub(crate) fn pipe_bytes(reader: &std::sync::mpsc::Receiver<Vec<u8>>, deadline: f64) -> Option<Vec<u8>> {
    let left = (deadline - crate::clock::real_now()).max(0.0);
    match reader.recv_timeout(std::time::Duration::from_secs_f64(left)) {
        Ok(b) => Some(b),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Some(Vec::new()),
    }
}

/// Run a shell-split credential command and return its stdout (Python
/// `subprocess.check_output(shlex.split(cmd), text=True)`).
///
/// Used for `passcode_cmd`, `WDA_PASSCODE_CMD` and `cmd:` step values, so it never
/// echoes the command line in errors (it may embed a secret) and discards the
/// command's stderr instead of passing it through to the caller's output.
pub fn check_output(cmd: &str) -> Result<String> {
    check_output_bounded(cmd, None)
}

/// [`check_output`] that kills the helper and fails once `timeout` seconds pass.
pub fn check_output_bounded(cmd: &str, timeout: Option<f64>) -> Result<String> {
    use std::os::unix::process::ExitStatusExt;
    let parts = shlex::split(cmd).ok_or_else(|| Error::value("cannot parse the credential command (unbalanced quotes?)"))?;
    let Some((prog, args)) = parts.split_first() else {
        return Err(Error::value("empty command"));
    };
    // Never name the helper in errors: its path or arguments may embed the secret.
    let mut command = std::process::Command::new(prog);
    apply_command_env(&mut command);
    let mut child = command
        .args(args)
        .env_remove(crate::redaction::KEY_ENV)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| Error::runtime(format!("credential helper could not be started ({:?})", e.kind())))?;
    let reader = read_pipe(child.stdout.take());
    let deadline = timeout.map(|t| crate::clock::real_now() + t);
    let timed_out = || Error::timeout(format!("credential helper timed out after {:.0} s", timeout.unwrap_or_default()));
    let status = match deadline {
        None => child.wait().map_err(|e| Error::runtime(format!("credential helper failed ({:?})", e.kind())))?,
        Some(deadline) => loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) if crate::clock::real_now() < deadline => crate::clock::real_sleep(0.02),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(timed_out());
                }
            }
        },
    };
    let out = match deadline {
        None => reader.recv().unwrap_or_default(),
        // Never hand on what may be half a secret.
        Some(deadline) => pipe_bytes(&reader, deadline).ok_or_else(timed_out)?,
    };
    if !status.success() {
        return Err(Error::runtime(match (status.code(), status.signal()) {
            (Some(code), _) => format!("credential helper failed (exit {code})"),
            (None, Some(sig)) => format!("credential helper was terminated (signal {sig})"),
            _ => "credential helper failed".to_string(),
        }));
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// The lock-screen passcode from `WDA_PASSCODE` or `WDA_PASSCODE_CMD` / config
/// `passcode_cmd`. Never logged or echoed.
pub fn get_passcode() -> Result<String> {
    get_passcode_bounded(None)
}

/// [`get_passcode`] with a time limit on `passcode_cmd` / `WDA_PASSCODE_CMD`.
pub fn get_passcode_bounded(timeout: Option<f64>) -> Result<String> {
    let direct = env("WDA_PASSCODE").unwrap_or_default();
    let direct = direct.trim();
    if !direct.is_empty() {
        return Ok(direct.to_string());
    }
    let cfg = current();
    let cmd = env_nonempty("WDA_PASSCODE_CMD")
        .or_else(|| cfg.get("passcode_cmd").as_str().filter(|s| !s.is_empty()).map(String::from))
        .unwrap_or_default();
    if cmd.is_empty() {
        return Err(Error::runtime(format!(
            "No passcode source configured. Set WDA_PASSCODE, WDA_PASSCODE_CMD, or 'passcode_cmd' in {}",
            cfg.path.display()
        )));
    }
    Ok(check_output_bounded(&cmd, timeout)?.trim().to_string())
}

/// Optional keys/sec override from `TURBOTAP_TYPING_FREQ` (None keeps WDA's pace).
pub fn typing_freq() -> Option<i64> {
    let raw = env("TURBOTAP_TYPING_FREQ").unwrap_or_default();
    let raw = raw.trim();
    if !raw.is_empty() {
        if let Ok(v) = raw.parse::<i64>() {
            if v > 0 {
                return Some(v);
            }
        }
    }
    None
}

/// Test builds never reach a real Mac host or iPhone: deploy, devicectl app refresh
/// and OTP polling (everything that runs `ssh` or the deploy script) refuse unless
/// `TURBOTAP_TEST_ALLOW_REMOTE=1` is set. Release builds always allow.
pub fn guard_remote(what: &str) -> Result<()> {
    if cfg!(test) && env("TURBOTAP_TEST_ALLOW_REMOTE").as_deref() != Some("1") {
        return Err(Error::runtime(format!("{what} is disabled in test builds (offline only)")));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn overwrite_preserving_inode_and_mtime(path: &Path, body: &str) {
    use std::ffi::CString;
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    let before = std::fs::metadata(path).unwrap();
    let mut f = std::fs::OpenOptions::new().write(true).truncate(true).open(path).unwrap();
    f.write_all(body.as_bytes()).unwrap();
    f.flush().unwrap();
    drop(f);
    let cpath = CString::new(path.as_os_str().as_bytes()).unwrap();
    let times = [
        libc::timespec { tv_sec: before.atime(), tv_nsec: before.atime_nsec() },
        libc::timespec { tv_sec: before.mtime(), tv_nsec: before.mtime_nsec() },
    ];
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0) };
    assert_eq!(rc, 0, "utimensat failed: {}", std::io::Error::last_os_error());
    let after = std::fs::metadata(path).unwrap();
    assert_eq!(before.ino(), after.ino(), "inode changed during in-place overwrite");
    assert_eq!(before.len(), after.len(), "length must match for same-size test");
    assert_eq!(
        (before.mtime(), before.mtime_nsec()),
        (after.mtime(), after.mtime_nsec()),
        "mtime was not preserved"
    );
}

#[cfg(test)]
mod unit {
    use super::*;
    use crate::testutil::{set_env, TempDir};

    /// Set `path`'s mtime to now + `secs` (ctime becomes now).
    fn set_mtime_offset(path: &Path, secs: i64) {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
        let t = libc::timespec { tv_sec: now.as_secs() as i64 + secs, tv_nsec: 0 };
        let cpath = CString::new(path.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), [t, t].as_ptr(), 0) };
        assert_eq!(rc, 0, "utimensat failed: {}", std::io::Error::last_os_error());
    }

    #[test]
    fn reload_caches_unchanged_file_and_tracks_mac_host_override() {
        let tmp = TempDir::new("tt-cfg-cache-");
        let cfg_path = tmp.path().join("config.json");
        std::fs::write(&cfg_path, r#"{"mac_host":"mini-1","app_prefer":{"Mail":"com.apple.mobilemail"}}"#).unwrap();
        let p = cfg_path.to_string_lossy().into_owned();
        let _e = set_env(&[("WDA_CONFIG", Some(p.as_str())), ("WDA_MAC_HOST", None)]);
        // A racy stamp (changed within RACY_WINDOW, here deterministically: mtime in the
        // future) is never cached, however slowly this test runs; once older, it is.
        set_mtime_offset(&cfg_path, 10);
        let c0 = reload();
        assert!(!Arc::ptr_eq(&c0, &reload()), "a racy config.json must not be cached");
        set_mtime_offset(&cfg_path, -10);
        settle_racy_window();
        let c1 = reload();
        let c2 = reload();
        assert!(Arc::ptr_eq(&c1, &c2), "unchanged config.json should reuse cached Arc<Config>");
        assert_eq!(c1.mac_host, "mini-1");
        assert_eq!(c1.app_prefer.get("mail").map(String::as_str), Some("com.apple.mobilemail"));

        // Env override updates mac_host without needing file changes.
        std::env::set_var("WDA_MAC_HOST", "mini-override");
        let c3 = reload();
        assert_eq!(c3.mac_host, "mini-override");
        assert_eq!(c3.app_prefer.get("mail").map(String::as_str), Some("com.apple.mobilemail"));

        // In-place overwrite with identical inode, length and nanosecond mtime invalidates cache via ctime.
        std::env::remove_var("WDA_MAC_HOST");
        overwrite_preserving_inode_and_mtime(
            &cfg_path,
            r#"{"mac_host":"mini-2","app_prefer":{"Mail":"com.apple.mobilemail"}}"#,
        );
        let c4 = reload();
        assert_eq!(c4.mac_host, "mini-2");
        assert!(!Arc::ptr_eq(&c1, &c4));

        // Corrupt JSON is never cached: repairing it with the same length and mtime reloads cleanly.
        std::fs::write(&cfg_path, r#"{"mac_host":"mini-3", BROKEN_JSON_PAD_123456}"#).unwrap();
        let c_bad = reload();
        assert_eq!(c_bad.mac_host, "mac");
        overwrite_preserving_inode_and_mtime(&cfg_path, r#"{"mac_host":"mini-3","extra":"1234567890123"}"#);
        let c_fixed = reload();
        assert_eq!(c_fixed.mac_host, "mini-3");
    }
}
