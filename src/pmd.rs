//! `turbotap bootstrap` / `turbotap recover`: a pymobiledevice3 ("pmd") side path that
//! brings WebDriverAgent back when the normal xcodebuild/devicectl deploy cannot reach
//! the phone. Phase 1 of the HID work: only unlock, XCTest approval and runner launch;
//! the HID *action* backend (`--input hid`) is Phase 2 and refuses with
//! [`HID_PHASE2_ERROR`].
//!
//! Every pymobiledevice3 call runs on the host the iPhone is plugged into
//! (`--ssh-host`, else `pmd.ssh_host`, else `mac_host`; `local` runs it here) as
//! `python -m pymobiledevice3 ... --userspace`, under a time limit:
//! - sense: `developer dvt screenshot`, OCR'd locally, tells a dark screen, the lock
//!   screen, the passcode pad and the XCTest "Enable UI Automation" sheet apart;
//! - wake: `developer core-device hid button home` (only on a dark or lock screen);
//! - type: `developer core-device universal-hid-service type` through a virtual HID
//!   keyboard. The passcode reaches it over stdin and an in-process wrapper, never
//!   argv, logs, errors or the report. It is typed only into a recognised passcode pad
//!   or XCTest sheet, and at most once each per run (no retries toward a lockout);
//! - launch: `developer dvt xcuitest <runner_bundle>`, detached under `nohup`, its pid
//!   in `/var/tmp/turbotap-pmd/runner-<udid>.pid` on that host. Later runs reuse
//!   (bootstrap) or replace (recover) only that runner; nothing else is stopped.
//!
//! Config: a top-level `pmd` object, overridden key by key by `devices.<key>.pmd`:
//! `python` (default `python3`), `ssh_host`, `runner_bundle` (default
//! `<bundle_id>.xctrunner`), `launch_timeout_ms` (default 60000). The passcode comes
//! from `WDA_PASSCODE`, `WDA_PASSCODE_CMD` or `passcode_cmd`.
use crate::error::{Error, Result};
use crate::json;
use crate::ocr::{Reader, ReadOpts, ScreenReader};
use crate::wda::WdaClient;
use serde_json::{json as j, Value};

pub const DEFAULT_PYTHON: &str = "python3";
pub const DEFAULT_LAUNCH_TIMEOUT_MS: u64 = 60_000;
/// Directory on the pmd host for the runner pid file and log.
pub const STATE_DIR: &str = "/var/tmp/turbotap-pmd";
/// `--ssh-host` / `pmd.ssh_host` value that runs pymobiledevice3 on this machine.
pub const LOCAL_HOST: &str = "local";
const SSH_CONNECT_TIMEOUT_S: u32 = 10;
/// One pymobiledevice3 call, userspace tunnel setup included.
const CALL_TIMEOUT: f64 = 45.0;
/// Starting the detached runner (the pmd process itself keeps running).
const LAUNCH_CALL_TIMEOUT: f64 = 20.0;
const PASSCODE_CMD_TIMEOUT: f64 = 60.0;
/// How often the wait loop looks at the screen for the XCTest sheet.
const SENSE_EVERY: f64 = 3.0;

pub const HID_PHASE2_ERROR: &str = "--input hid: the HID action backend is Phase 2 and not available yet; \
     use `turbotap bootstrap` or `turbotap recover` to unlock the phone and (re)start WDA over pymobiledevice3, \
     then run this command with --input wda";

// ---------------------------------------------------------------------------
// --input backend
// ---------------------------------------------------------------------------

/// The input backend for device actions (`--input`, config `input`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputBackend {
    /// WebDriverAgent over HTTP (default).
    Wda,
    /// pymobiledevice3 virtual HID (Phase 2; refused for now).
    Hid,
    /// Pick per action; behaves as [`InputBackend::Wda`] until Phase 2.
    Auto,
}

pub const INPUT_BACKENDS: [&str; 3] = ["wda", "hid", "auto"];

impl InputBackend {
    pub fn parse(s: &str) -> Option<InputBackend> {
        match s.trim().to_ascii_lowercase().as_str() {
            "wda" => Some(InputBackend::Wda),
            "hid" => Some(InputBackend::Hid),
            "auto" => Some(InputBackend::Auto),
            _ => None,
        }
    }
}

/// `--input`, else the device's `input`, else top-level `input`, else `wda`.
pub fn resolve_input(arg: Option<&str>, raw: &Value, dev_key: Option<&str>) -> Result<InputBackend> {
    if let Some(a) = arg.filter(|s| !s.is_empty()) {
        return InputBackend::parse(a).ok_or_else(|| Error::value(format!("--input must be one of wda, hid, auto (got {})", json::py_repr_str(a))));
    }
    let dev = dev_key.and_then(|k| raw.get("devices").and_then(|d| d.get(k))).and_then(|r| r.get("input"));
    match dev.or_else(|| raw.get("input")) {
        None | Some(Value::Null) => Ok(InputBackend::Wda),
        Some(Value::String(s)) => InputBackend::parse(s)
            .ok_or_else(|| Error::value(format!("config 'input' must be one of wda, hid, auto (got {})", json::py_repr_str(s)))),
        Some(_) => Err(Error::value("config 'input' must be a string: wda, hid or auto")),
    }
}

/// Refuse `hid` for every device command except bootstrap/recover (Phase 2).
pub fn check_input_backend(backend: InputBackend, cmd: &str) -> Result<()> {
    if backend == InputBackend::Hid && !matches!(cmd, "bootstrap" | "recover") {
        return Err(Error::runtime(HID_PHASE2_ERROR));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Settings and command construction
// ---------------------------------------------------------------------------

/// Where pymobiledevice3 runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PmdHost {
    Local,
    Ssh(String),
}

impl PmdHost {
    pub fn name(&self) -> &str {
        match self {
            PmdHost::Local => LOCAL_HOST,
            PmdHost::Ssh(h) => h,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PmdSettings {
    /// `pmd.python`, shell-split (e.g. `["python3"]` or `["/opt/venv/bin/python"]`).
    pub python: Vec<String>,
    pub host: PmdHost,
    pub runner_bundle: String,
    pub launch_timeout_ms: u64,
    pub udid: String,
}

/// `devices.<key>.pmd.<key>`, else `pmd.<key>`.
fn pmd_value<'a>(raw: &'a Value, dev_key: Option<&str>, key: &str) -> Option<&'a Value> {
    let dev = dev_key
        .and_then(|k| raw.get("devices").and_then(|d| d.get(k)))
        .and_then(|r| r.get("pmd"))
        .and_then(|p| p.get(key))
        .filter(|v| !v.is_null());
    dev.or_else(|| raw.get("pmd").and_then(|p| p.get(key)).filter(|v| !v.is_null()))
}

fn pmd_str(raw: &Value, dev_key: Option<&str>, key: &str) -> Result<Option<String>> {
    match pmd_value(raw, dev_key, key) {
        None => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_string())),
        Some(_) => Err(Error::value(format!("config pmd.{key} must be a string"))),
    }
}

fn plain_token(s: &str, extra: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && s.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

impl PmdSettings {
    /// Resolve from config.json (`raw`), the device record, CLI and env. `mac_host`
    /// is the configured Mac (`WDA_MAC_HOST` / `mac_host`); `bundle_env` is `WDA_BUNDLE`.
    pub fn resolve(
        raw: &Value,
        dev_key: Option<&str>,
        udid: &str,
        ssh_host_arg: Option<&str>,
        mac_host: &str,
        bundle_env: Option<&str>,
    ) -> Result<PmdSettings> {
        let udid = udid.trim();
        if udid.is_empty() {
            return Err(Error::runtime(
                "bootstrap/recover need the device UDID (devices.<key>.udid in config.json, --udid or WDA_UDID)",
            ));
        }
        if !plain_token(udid, "-") {
            return Err(Error::value(format!("device UDID {} is not a plain UDID", json::py_repr_str(udid))));
        }
        let python_s = pmd_str(raw, dev_key, "python")?.unwrap_or_else(|| DEFAULT_PYTHON.to_string());
        let python = shlex::split(&python_s)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| Error::value("config pmd.python cannot be parsed as a command"))?;
        let host_s = match ssh_host_arg.map(str::trim).filter(|s| !s.is_empty()) {
            Some(h) => h.to_string(),
            None => pmd_str(raw, dev_key, "ssh_host")?.unwrap_or_else(|| mac_host.trim().to_string()),
        };
        let host = if host_s.is_empty() || host_s == LOCAL_HOST {
            PmdHost::Local
        } else if plain_token(&host_s, "._-@:[]") {
            PmdHost::Ssh(host_s)
        } else {
            return Err(Error::value(format!("pmd ssh host {} is not a plain host name", json::py_repr_str(&host_s))));
        };
        let runner_bundle = match pmd_str(raw, dev_key, "runner_bundle")? {
            Some(b) => b,
            None => {
                let base = bundle_env
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .or_else(|| raw.get("bundle_id").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(String::from))
                    .ok_or_else(|| {
                        Error::runtime("no WDA runner bundle: set pmd.runner_bundle (e.g. com.example.wda.xctrunner) or bundle_id in config.json")
                    })?;
                if base.ends_with(".xctrunner") {
                    base
                } else {
                    format!("{base}.xctrunner")
                }
            }
        };
        if !plain_token(&runner_bundle, ".-_") {
            return Err(Error::value(format!("pmd.runner_bundle {} is not a bundle identifier", json::py_repr_str(&runner_bundle))));
        }
        let launch_timeout_ms = match pmd_value(raw, dev_key, "launch_timeout_ms") {
            None => DEFAULT_LAUNCH_TIMEOUT_MS,
            Some(v) => match v.as_u64() {
                Some(n) if n > 0 => n,
                _ => return Err(Error::value("config pmd.launch_timeout_ms must be a positive integer (milliseconds)")),
            },
        };
        Ok(PmdSettings { python, host, runner_bundle, launch_timeout_ms, udid: udid.to_string() })
    }

    /// Environment for every pymobiledevice3 call (shell words).
    fn env_prefix(&self) -> String {
        format!("PYMOBILEDEVICE3_UDID={} PYTHONWARNINGS=ignore NO_COLOR=1", q(&self.udid))
    }

    fn python_words(&self) -> String {
        self.python.iter().map(|w| q(w)).collect::<Vec<_>>().join(" ")
    }

    /// `PYMOBILEDEVICE3_UDID=<udid> ... <python> -m pymobiledevice3`.
    fn pmd(&self) -> String {
        format!("{} {} -m pymobiledevice3", self.env_prefix(), self.python_words())
    }

    fn pid_file(&self) -> String {
        format!("{STATE_DIR}/runner-{}.pid", self.udid)
    }

    fn log_file(&self) -> String {
        format!("{STATE_DIR}/runner-{}.log", self.udid)
    }

    /// Shell script: a DVT screenshot as PNG bytes on stdout.
    pub fn screenshot_script(&self) -> String {
        format!(
            "f=$(mktemp /var/tmp/turbotap-pmd-shot.XXXXXX) || exit 70\n\
             trap 'rm -f \"$f\"' EXIT\n\
             {} developer dvt screenshot --userspace \"$f\" 1>&2 && cat \"$f\"",
            self.pmd()
        )
    }

    /// Shell script: press the virtual Home button (wakes a dark lock screen).
    pub fn home_script(&self) -> String {
        format!("{} developer core-device hid button home --userspace 1>&2", self.pmd())
    }

    /// Shell script: type the first stdin line through the virtual HID keyboard. The
    /// text is handed to pymobiledevice3 in-process, so it never appears in argv.
    pub fn type_script(&self) -> String {
        format!("{} {} -c {} 1>&2", self.env_prefix(), self.python_words(), q(TYPE_WRAPPER))
    }

    /// Shell script: start the WDA runner over DVT xcuitest, detached, unless the runner
    /// this tool started earlier is still alive (`replace` stops that one first).
    /// Prints `reused <pid>` or `started <pid>`.
    pub fn launch_script(&self, replace: bool) -> String {
        format!(
            "umask 077\n\
             d={dir}; pidf={pidf}; log={log}\n\
             mkdir -p \"$d\" || exit 70\n\
             old=$(cat \"$pidf\" 2>/dev/null)\n\
             mine=0\n\
             case \"$old\" in ''|*[!0-9]*) ;; *) ps -p \"$old\" -o command= 2>/dev/null | grep -q 'dvt xcuitest' && mine=1 ;; esac\n\
             if [ \"$mine\" = 1 ] && [ {replace} = 0 ]; then echo \"reused $old\"; exit 0; fi\n\
             if [ \"$mine\" = 1 ]; then\n\
             \x20 kill \"$old\" 2>/dev/null; i=0\n\
             \x20 while kill -0 \"$old\" 2>/dev/null && [ $i -lt 20 ]; do sleep 0.25; i=$((i+1)); done\n\
             \x20 kill -0 \"$old\" 2>/dev/null && kill -9 \"$old\" 2>/dev/null\n\
             fi\n\
             {env} nohup {py} -m pymobiledevice3 developer dvt xcuitest {bundle} --userspace </dev/null >\"$log\" 2>&1 &\n\
             pid=$!\n\
             echo \"$pid\" >\"$pidf\"\n\
             echo \"started $pid\"",
            dir = q(STATE_DIR),
            pidf = q(&self.pid_file()),
            log = q(&self.log_file()),
            replace = if replace { 1 } else { 0 },
            env = self.env_prefix(),
            py = self.python_words(),
            bundle = q(&self.runner_bundle),
        )
    }

    /// Shell script: the last lines of the runner log (no secrets are ever written there).
    pub fn log_tail_script(&self) -> String {
        format!("tail -n 6 {} 2>/dev/null", q(&self.log_file()))
    }

    /// The process argv that runs `script` on the pmd host.
    pub fn argv(&self, script: &str) -> Vec<String> {
        match &self.host {
            PmdHost::Local => vec!["sh".into(), "-c".into(), script.to_string()],
            PmdHost::Ssh(h) => vec![
                "ssh".into(),
                "-o".into(),
                "BatchMode=yes".into(),
                "-o".into(),
                format!("ConnectTimeout={SSH_CONNECT_TIMEOUT_S}"),
                h.clone(),
                format!("sh -c {}", q(script)),
            ],
        }
    }
}

/// Reads one line from stdin and runs `universal-hid-service type` with it in-process.
const TYPE_WRAPPER: &str = concat!(
    "import sys\n",
    "s = sys.stdin.readline().rstrip('\\r\\n')\n",
    "if not s:\n",
    "    sys.stderr.write('turbotap-pmd: nothing to type on stdin\\n')\n",
    "    sys.exit(3)\n",
    "sys.argv = ['pymobiledevice3', 'developer', 'core-device', 'universal-hid-service', 'type', '--userspace', '--', s]\n",
    "from pymobiledevice3.__main__ import main\n",
    "main()\n",
);

fn q(s: &str) -> String {
    crate::apps::py_shlex_quote(s)
}

// ---------------------------------------------------------------------------
// Bounded subprocesses
// ---------------------------------------------------------------------------

pub(crate) struct Ran {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Run `argv` with optional stdin bytes; kill it after `timeout` seconds.
pub(crate) fn run_bounded(argv: &[String], stdin: Option<&[u8]>, timeout: f64) -> std::result::Result<Ran, String> {
    use std::io::{Read, Write};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let Some((prog, args)) = argv.split_first() else {
        return Err("empty command".into());
    };
    let mut cmd = Command::new(prog);
    crate::config::apply_command_env(&mut cmd);
    let mut child = cmd
        .args(args)
        .env_remove(crate::redaction::KEY_ENV)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group, so a timeout also ends what it started (sh -> python).
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot start {prog} ({:?})", e.kind()))?;
    if let (Some(bytes), Some(mut w)) = (stdin, child.stdin.take()) {
        // A short write (child exited early) shows up as a failed exit below.
        let _ = w.write_all(bytes);
    }
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let r_out = crate::clock::spawn(move || {
        let mut b = Vec::new();
        if let Some(s) = out.as_mut() {
            let _ = s.read_to_end(&mut b);
        }
        b
    });
    let r_err = crate::clock::spawn(move || {
        let mut b = Vec::new();
        if let Some(s) = err.as_mut() {
            let _ = s.take(64 * 1024).read_to_end(&mut b);
        }
        b
    });
    let deadline = crate::clock::real_now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if crate::clock::real_now() < deadline => crate::clock::real_sleep(0.02),
            _ => {
                // SAFETY: plain kill(2) on the group this child leads.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                // The readers end when the last pipe writer dies; never wait for them here.
                drop((r_out, r_err));
                return Err(format!("timed out after {timeout:.1} s"));
            }
        }
    };
    Ok(Ran { code: status.code(), stdout: r_out.join().unwrap_or_default(), stderr: r_err.join().unwrap_or_default() })
}

/// The last meaningful stderr line (rich box drawing stripped), capped.
fn stderr_hint(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text
        .lines()
        .map(|l| l.trim_matches(|c: char| c.is_whitespace() || "│╭╮╰╯─".contains(c)))
        .filter(|l| !l.is_empty() && !l.to_ascii_lowercase().contains("warning"))
        .last()
        .unwrap_or("")
        .to_string();
    let mut s: String = line.chars().take(240).collect();
    if s.len() < line.len() {
        s.push('…');
    }
    s
}

impl PmdSettings {
    /// Run one step on the pmd host. `show_stderr` false keeps the helper's stderr out
    /// of errors (the typing step: never echo anything near the passcode).
    fn run(&self, what: &str, script: &str, stdin: Option<&[u8]>, timeout: f64, show_stderr: bool) -> Result<Vec<u8>> {
        crate::config::guard_remote(&format!("pymobiledevice3 {what}"))?;
        let host = self.host.name();
        let ran = run_bounded(&self.argv(script), stdin, timeout)
            .map_err(|e| Error::runtime(format!("pymobiledevice3 {what} on {host}: {e}")))?;
        match ran.code {
            Some(0) => Ok(ran.stdout),
            Some(255) if matches!(self.host, PmdHost::Ssh(_)) => {
                Err(Error::runtime(format!("pymobiledevice3 {what}: cannot reach {host} over ssh")))
            }
            code => {
                let code = code.map(|c| c.to_string()).unwrap_or_else(|| "signal".into());
                let hint = if show_stderr { stderr_hint(&ran.stderr) } else { String::new() };
                Err(Error::runtime(if hint.is_empty() {
                    format!("pymobiledevice3 {what} on {host} failed (exit {code})")
                } else {
                    format!("pymobiledevice3 {what} on {host} failed (exit {code}): {hint}")
                }))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Screen sensing
// ---------------------------------------------------------------------------

/// What the phone shows, from a DVT screenshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// Black frame: display asleep.
    Dark,
    /// Lock screen without the keypad.
    LockScreen,
    /// Lock-screen passcode keypad.
    PasscodePad,
    /// XCTest "Enable UI Automation" passcode sheet.
    XctestSheet,
    /// Anything else (an app, the Home Screen): never typed into.
    Other,
}

impl Screen {
    pub fn name(self) -> &'static str {
        match self {
            Screen::Dark => "dark",
            Screen::LockScreen => "lock_screen",
            Screen::PasscodePad => "passcode_pad",
            Screen::XctestSheet => "xctest_sheet",
            Screen::Other => "other",
        }
    }
}

const KEYPAD_LETTERS: [&str; 8] = ["abc", "def", "ghi", "jkl", "mno", "pqrs", "tuv", "wxyz"];
const PASSCODE_PHRASES: [&str; 7] =
    ["enter passcode", "enter iphone passcode", "oppgi kode", "oppgi koden", "skriv inn kode", "angi kode", "touch id or enter passcode"];
const PASSCODE_PAD_WORDS: [&str; 4] = ["emergency", "nødsituasjon", "nodsituasjon", "sos"];
const LOCK_PHRASES: [&str; 5] = ["swipe up to open", "swipe up to unlock", "sveip opp", "skyv opp", "press home to open"];

/// Classify OCR text. Only [`Screen::PasscodePad`] and [`Screen::XctestSheet`] are ever
/// typed into, so both need specific evidence: the XCTest/UI Automation wording, or
/// the keypad letter groups together with passcode-pad wording (a phone dialer has the
/// letters but not the wording).
pub fn classify(lines: &[String], dark: bool) -> Screen {
    let norm: Vec<String> = lines
        .iter()
        .map(|l| {
            let f = crate::text::casefold(l);
            f.chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
        })
        .collect();
    let all = norm.join(" \n ");
    let has = |p: &str| all.contains(p);
    if has("xctest") || has("ui automation") || has("uiautomation") {
        return Screen::XctestSheet;
    }
    let words: std::collections::HashSet<&str> = norm.iter().flat_map(|l| l.split(' ')).collect();
    let letters = KEYPAD_LETTERS.iter().filter(|w| words.contains(*w)).count();
    let pad_wording = PASSCODE_PHRASES.iter().any(|p| has(p)) || PASSCODE_PAD_WORDS.iter().any(|w| words.contains(*w));
    if letters >= 4 && pad_wording {
        return Screen::PasscodePad;
    }
    if LOCK_PHRASES.iter().any(|p| has(p)) {
        return Screen::LockScreen;
    }
    if dark && norm.iter().all(|l| l.is_empty()) {
        return Screen::Dark;
    }
    Screen::Other
}

struct Sensor {
    reader: ScreenReader,
}

impl Sensor {
    fn new() -> Sensor {
        Sensor { reader: ScreenReader::new(1.5, None, 11, false) }
    }

    fn sense(&mut self, s: &PmdSettings, client: &mut WdaClient) -> Result<Screen> {
        let png = s.run("screenshot", &s.screenshot_script(), None, CALL_TIMEOUT, true)?;
        let img = crate::image::GrayImage::decode(&png).map_err(|e| Error::runtime(format!("pymobiledevice3 screenshot: {e}")))?;
        let dark = img.max_value() < 48;
        let (w, h) = img.size();
        // 3x Retina pixels -> ~1.5 px per point, the size turbotap's OCR is tuned for.
        let img = if w >= 900 { img.resize_box(w / 2, h / 2) } else { img };
        let lines = self.reader.read(client, ReadOpts::img(std::sync::Arc::new(img)))?;
        let texts: Vec<String> = lines.iter().map(|l| l.text.clone()).collect();
        Ok(classify(&texts, dark))
    }
}

// ---------------------------------------------------------------------------
// bootstrap / recover
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Bootstrap,
    Recover,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Bootstrap => "bootstrap",
            Mode::Recover => "recover",
        }
    }
}

/// The passcode, read once on first use (never printed).
struct Passcode(Option<String>);

impl Passcode {
    fn get(&mut self) -> Result<&str> {
        if self.0.is_none() {
            let p = crate::config::get_passcode_bounded(Some(PASSCODE_CMD_TIMEOUT))?;
            if p.is_empty() {
                return Err(Error::runtime("the passcode source returned nothing"));
            }
            if !p.chars().all(|c| c.is_ascii_graphic()) {
                return Err(Error::runtime("the passcode has characters the virtual HID keyboard cannot type"));
            }
            self.0 = Some(p);
        }
        Ok(self.0.as_deref().unwrap_or(""))
    }
}

struct Run<'a> {
    mode: Mode,
    steps: Vec<String>,
    client: &'a mut WdaClient,
}

impl Run<'_> {
    fn step(&mut self, s: impl Into<String>) {
        let s = s.into();
        crate::errln!("turbotap {}: {s}", self.mode.name());
        self.steps.push(s);
    }

    fn stop_check(&self) -> Result<()> {
        self.client.stop_check().map_err(Error::runtime)
    }

    fn type_passcode(&mut self, s: &PmdSettings, pass: &mut Passcode, why: &str) -> Result<()> {
        self.stop_check()?;
        let code = pass.get()?.to_string();
        crate::redaction::before_input(&[&code])?;
        let mut line = code.into_bytes();
        line.push(b'\n');
        let r = s.run("HID type", &s.type_script(), Some(&line), CALL_TIMEOUT, false);
        line.iter_mut().for_each(|b| *b = 0);
        r.map_err(|_| Error::runtime(format!("typing the passcode over HID ({why}) failed")))?;
        self.step(format!("hid: typed the passcode ({why})"));
        Ok(())
    }
}

/// WDA answers `/status` (one ICMP ping wakes idle iOS Wi-Fi before a second try,
/// so a sleeping radio is never mistaken for a dead runner).
fn wda_up(client: &mut WdaClient) -> bool {
    if status_ok(client, 3.0) {
        return true;
    }
    let (host, _) = crate::wda::parse_host_port(&client.base_url);
    if !host.is_empty() {
        let _ = run_bounded(&["ping".into(), "-c".into(), "1".into(), "-W".into(), "2".into(), host], None, 5.0);
    }
    status_ok(client, 6.0)
}

fn status_ok(client: &mut WdaClient, timeout: f64) -> bool {
    let st = client.req("GET", "/status", None, timeout, None);
    st.is_object() && !json::truthy(json::get(&st, "error"))
}

/// Unlock over WDA if it reports the phone locked (the proven path once WDA is up).
fn unlock_over_wda(run: &mut Run) -> Result<()> {
    if run.client.confirm_locked_state(1)? {
        run.stop_check()?;
        run.client.unlock_phone()?;
        run.step("wda: unlocked the phone");
    }
    Ok(())
}

fn finish(run: Run, mut report: serde_json::Map<String, Value>) -> Result<i32> {
    let pf = crate::wda::preflight_value(run.client, false)?;
    let ready = pf.get("ready") == Some(&Value::Bool(true));
    report.insert("ok".into(), Value::Bool(ready));
    report.insert("steps".into(), j!(run.steps));
    report.insert("preflight".into(), pf.clone());
    crate::outln!("{}", json::dumps(&Value::Object(report)));
    if !ready {
        let why: Vec<String> = pf["not_ready"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|n| format!("{} ({})", json::py_str(&n["why"]), json::py_str(&n["recover"])))
            .collect();
        return Err(Error::flow(format!("not ready after {}: {}", run.mode.name(), why.join("; "))));
    }
    Ok(0)
}

/// What a run would do, without touching WDA, the host or the phone.
pub fn plan(mode: Mode, settings: Option<&PmdSettings>, base_url: &str) -> Value {
    let Some(s) = settings else {
        return j!({
            "ok": true, "dry_run": true, "action": mode.name(), "wda_url": base_url, "pmd": false,
            "plan": ["GET /status", "if down: deploy_wda_mac.sh --no-build (xcodebuild on the Mac)", "unlock over WDA if locked", "preflight"],
        });
    };
    let mut steps = vec!["GET /status (WDA up: unlock over WDA if locked, then preflight; nothing else)"];
    if mode == Mode::Bootstrap {
        steps.push("screenshot + OCR; dark or lock screen: HID home; passcode pad: type passcode once");
    }
    steps.push(if mode == Mode::Recover { "launch runner (replaces only the runner turbotap started)" } else { "launch runner (reuses the runner turbotap started)" });
    steps.push("until launch_timeout_ms: poll /status; XCTest sheet: type passcode once");
    steps.push("preflight");
    j!({
        "ok": true,
        "dry_run": true,
        "action": mode.name(),
        "wda_url": base_url,
        "pmd": true,
        "host": s.host.name(),
        "udid": s.udid,
        "runner_bundle": s.runner_bundle,
        "launch_timeout_ms": s.launch_timeout_ms,
        "plan": steps,
        "commands": {
            "screenshot": s.argv(&s.screenshot_script()),
            "hid_home": s.argv(&s.home_script()),
            "hid_type_passcode": s.argv(&s.type_script()),
            "hid_type_stdin": "<passcode from passcode_cmd, one line>",
            "launch_runner": s.argv(&s.launch_script(mode == Mode::Recover)),
        },
    })
}

/// `turbotap bootstrap` / `turbotap recover`. `settings` None = `--no-pmd` (bootstrap
/// only): restart WDA through the xcodebuild deploy script instead.
pub fn cmd_run(client: &mut WdaClient, mode: Mode, settings: Option<&PmdSettings>, dry_run: bool) -> Result<i32> {
    if dry_run {
        crate::outln!("{}", json::dumps(&plan(mode, settings, &client.base_url)));
        return Ok(0);
    }
    let t0 = crate::clock::real_now();
    let mut report = serde_json::Map::new();
    report.insert("action".into(), j!(mode.name()));
    report.insert("wda_url".into(), j!(client.base_url));
    let mut run = Run { mode, steps: Vec::new(), client };
    let was_up = wda_up(run.client);
    report.insert("wda_was_up".into(), Value::Bool(was_up));
    if was_up {
        run.step("wda: up; runner left alone");
        if mode == Mode::Bootstrap {
            unlock_over_wda(&mut run)?;
        }
        return finish(run, report);
    }
    run.step("wda: not answering");
    let Some(s) = settings else {
        run.stop_check()?;
        run.step("deploy: restarting WDA with xcodebuild (--no-pmd)");
        run.client.start_wda_on_mac(false)?;
        if !wait_status(run.client, 30.0) {
            return Err(Error::runtime(format!("WDA did not answer at {} after the deploy script", run.client.base_url)));
        }
        unlock_over_wda(&mut run)?;
        return finish(run, report);
    };
    report.insert("pmd_host".into(), j!(s.host.name()));
    let mut pass = Passcode(None);
    let mut sensor = Sensor::new();
    let (mut typed_lock, mut typed_sheet) = (false, false);
    let mut sense_note: Option<String> = None;
    if mode == Mode::Bootstrap {
        match sensor.sense(s, run.client) {
            Ok(mut scr) => {
                run.step(format!("screen: {}", scr.name()));
                if matches!(scr, Screen::Dark | Screen::LockScreen) {
                    run.stop_check()?;
                    s.run("HID home", &s.home_script(), None, CALL_TIMEOUT, true)?;
                    run.step("hid: pressed home");
                    crate::clock::real_sleep(1.2);
                    scr = sensor.sense(s, run.client)?;
                    run.step(format!("screen: {}", scr.name()));
                }
                if scr == Screen::PasscodePad {
                    run.type_passcode(s, &mut pass, "lock screen")?;
                    typed_lock = true;
                    crate::clock::real_sleep(1.5);
                    scr = sensor.sense(s, run.client)?;
                    run.step(format!("screen: {}", scr.name()));
                    if scr == Screen::PasscodePad {
                        return Err(Error::runtime(
                            "the passcode pad is still shown after typing the passcode once; not retrying (avoids a passcode lockout)",
                        ));
                    }
                }
                if scr == Screen::XctestSheet {
                    run.type_passcode(s, &mut pass, "XCTest UI Automation sheet")?;
                    typed_sheet = true;
                    crate::clock::real_sleep(1.0);
                }
            }
            // Without a reliable read nothing is typed; launching may still work on an
            // unlocked phone.
            Err(e) => {
                run.step(format!("screen: unknown ({e})"));
                sense_note = Some(e.to_string());
            }
        }
    }
    run.stop_check()?;
    let launched = s.run("launch runner", &s.launch_script(mode == Mode::Recover), None, LAUNCH_CALL_TIMEOUT, true)?;
    let launched = String::from_utf8_lossy(&launched).trim().to_string();
    let (state, pid) = launched.split_once(' ').unwrap_or((launched.as_str(), ""));
    report.insert("runner".into(), j!({"state": state, "pid": pid.parse::<u64>().ok(), "bundle": s.runner_bundle}));
    run.step(format!("runner: {launched}"));
    let deadline = crate::clock::real_now() + s.launch_timeout_ms as f64 / 1000.0;
    let mut next_sense = crate::clock::real_now() + 1.5;
    let mut sheet_after_typing = 0;
    let up = loop {
        if status_ok(run.client, 2.0) {
            break true;
        }
        let now = crate::clock::real_now();
        if now >= deadline {
            break false;
        }
        if now >= next_sense {
            next_sense = now + SENSE_EVERY;
            match sensor.sense(s, run.client) {
                Ok(Screen::XctestSheet) if !typed_sheet => {
                    run.step("screen: xctest_sheet");
                    run.type_passcode(s, &mut pass, "XCTest UI Automation sheet")?;
                    typed_sheet = true;
                }
                Ok(Screen::XctestSheet) => {
                    sheet_after_typing += 1;
                    if sheet_after_typing >= 3 {
                        return Err(Error::runtime(
                            "the XCTest UI Automation sheet is still shown after typing the passcode once; not retrying",
                        ));
                    }
                }
                Ok(Screen::PasscodePad) if mode == Mode::Bootstrap && !typed_lock => {
                    run.step("screen: passcode_pad");
                    run.type_passcode(s, &mut pass, "lock screen")?;
                    typed_lock = true;
                }
                Ok(_) => {}
                Err(e) => {
                    if sense_note.is_none() {
                        run.step(format!("screen: unknown ({e})"));
                        sense_note = Some(e.to_string());
                    }
                }
            }
        }
        crate::clock::real_sleep(0.5);
    };
    if !up {
        let tail = s
            .run("runner log", &s.log_tail_script(), None, CALL_TIMEOUT, true)
            .map(|b| String::from_utf8_lossy(&b).lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" | "))
            .unwrap_or_default();
        let mut msg = format!(
            "WDA did not answer at {} within {} ms after launching {} over pymobiledevice3",
            run.client.base_url, s.launch_timeout_ms, s.runner_bundle
        );
        if mode == Mode::Recover {
            msg.push_str("; if the phone is locked, run `turbotap bootstrap`");
        }
        if !tail.is_empty() {
            msg.push_str(&format!("; runner log ({}:{}): {}", s.host.name(), s.log_file(), tail.chars().take(600).collect::<String>()));
        }
        return Err(Error::runtime(msg));
    }
    let secs = crate::clock::real_now() - t0;
    run.step(format!("wda: up after {secs:.1} s"));
    report.insert("xctest_sheet_approved".into(), Value::Bool(typed_sheet));
    report.insert("unlocked_via_hid".into(), Value::Bool(typed_lock));
    if mode == Mode::Bootstrap {
        unlock_over_wda(&mut run)?;
    }
    finish(run, report)
}

fn wait_status(client: &mut WdaClient, secs: f64) -> bool {
    let deadline = crate::clock::real_now() + secs;
    loop {
        if status_ok(client, 2.0) {
            return true;
        }
        if crate::clock::real_now() >= deadline {
            return false;
        }
        crate::clock::real_sleep(0.5);
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    fn settings(raw: &Value) -> PmdSettings {
        PmdSettings::resolve(raw, Some("17"), "00008150-001210A93E88C01C", None, "mac", None).unwrap()
    }

    #[test]
    fn input_backend_resolves_cli_then_device_then_top_level() {
        let raw = j!({"input": "auto", "devices": {"17": {"input": "hid"}, "15": {}}});
        assert_eq!(resolve_input(Some("wda"), &raw, Some("17")).unwrap(), InputBackend::Wda);
        assert_eq!(resolve_input(None, &raw, Some("17")).unwrap(), InputBackend::Hid);
        assert_eq!(resolve_input(None, &raw, Some("15")).unwrap(), InputBackend::Auto);
        assert_eq!(resolve_input(None, &j!({}), None).unwrap(), InputBackend::Wda);
        assert!(resolve_input(Some("bogus"), &raw, None).is_err());
        assert!(resolve_input(None, &j!({"input": "touch"}), None).is_err());
        assert!(resolve_input(None, &j!({"input": 3}), None).is_err());
    }

    #[test]
    fn hid_backend_is_refused_except_for_bootstrap_and_recover() {
        let e = check_input_backend(InputBackend::Hid, "flow").unwrap_err().to_string();
        assert!(e.contains("Phase 2") && e.contains("bootstrap"), "{e}");
        assert!(check_input_backend(InputBackend::Hid, "bootstrap").is_ok());
        assert!(check_input_backend(InputBackend::Hid, "recover").is_ok());
        assert!(check_input_backend(InputBackend::Auto, "flow").is_ok());
        assert!(check_input_backend(InputBackend::Wda, "flow").is_ok());
    }

    #[test]
    fn settings_defaults_and_overrides() {
        let s = settings(&j!({"bundle_id": "com.example.wda"}));
        assert_eq!(s.python, vec!["python3"]);
        assert_eq!(s.host, PmdHost::Ssh("mac".into()));
        assert_eq!(s.runner_bundle, "com.example.wda.xctrunner");
        assert_eq!(s.launch_timeout_ms, DEFAULT_LAUNCH_TIMEOUT_MS);

        let raw = j!({
            "bundle_id": "com.example.wda",
            "pmd": {"python": "/opt/pmd/bin/python -I", "ssh_host": "mini", "launch_timeout_ms": 90000},
            "devices": {"17": {"pmd": {"ssh_host": "local", "runner_bundle": "com.other.Runner.xctrunner"}}},
        });
        let s = settings(&raw);
        assert_eq!(s.python, vec!["/opt/pmd/bin/python", "-I"]);
        assert_eq!(s.host, PmdHost::Local);
        assert_eq!(s.runner_bundle, "com.other.Runner.xctrunner");
        assert_eq!(s.launch_timeout_ms, 90000);

        // --ssh-host wins over config; WDA_BUNDLE over bundle_id.
        let s = PmdSettings::resolve(&raw, None, "U-1", Some("bench-mac"), "mac", None).unwrap();
        assert_eq!(s.host, PmdHost::Ssh("bench-mac".into()));
        let s = PmdSettings::resolve(&j!({"bundle_id": "a.b"}), None, "U-1", None, "mac", Some("c.d.xctrunner")).unwrap();
        assert_eq!(s.runner_bundle, "c.d.xctrunner");
    }

    #[test]
    fn settings_reject_bad_values() {
        let ok = j!({"bundle_id": "com.example.wda"});
        let r = |raw: &Value, udid: &str, host: Option<&str>| PmdSettings::resolve(raw, None, udid, host, "mac", None);
        assert!(r(&ok, "", None).unwrap_err().to_string().contains("UDID"));
        assert!(r(&ok, "U; rm -rf /", None).is_err());
        assert!(r(&ok, "U-1", Some("-oProxyCommand=x")).is_err());
        assert!(r(&ok, "U-1", Some("mac; id")).is_err());
        assert!(r(&j!({}), "U-1", None).unwrap_err().to_string().contains("runner bundle"));
        assert!(r(&j!({"bundle_id": "x", "pmd": {"launch_timeout_ms": 0}}), "U-1", None).is_err());
        assert!(r(&j!({"bundle_id": "x", "pmd": {"launch_timeout_ms": "60s"}}), "U-1", None).is_err());
        assert!(r(&j!({"bundle_id": "x", "pmd": {"python": 3}}), "U-1", None).is_err());
        assert!(r(&j!({"pmd": {"runner_bundle": "a b"}}), "U-1", None).is_err());
    }

    #[test]
    fn commands_use_userspace_udid_env_and_ssh_batch_mode() {
        let s = settings(&j!({"bundle_id": "com.example.wda"}));
        let argv = s.argv(&s.home_script());
        assert_eq!(&argv[..6], ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "mac"]);
        assert!(argv[6].starts_with("sh -c '"), "{}", argv[6]);
        let home = s.home_script();
        assert!(home.contains("PYMOBILEDEVICE3_UDID=00008150-001210A93E88C01C"), "{home}");
        assert!(home.contains("python3 -m pymobiledevice3 developer core-device hid button home --userspace"), "{home}");
        assert!(s.screenshot_script().contains("developer dvt screenshot --userspace \"$f\""));
        let launch = s.launch_script(false);
        assert!(launch.contains("nohup python3 -m pymobiledevice3 developer dvt xcuitest com.example.wda.xctrunner --userspace"), "{launch}");
        assert!(launch.contains("[ 0 = 0 ]") && s.launch_script(true).contains("[ 1 = 0 ]"));
        assert!(launch.contains("/var/tmp/turbotap-pmd/runner-00008150-001210A93E88C01C.pid"));

        let local = PmdSettings { host: PmdHost::Local, ..s.clone() };
        assert_eq!(&local.argv("true")[..2], ["sh", "-c"]);
    }

    #[test]
    fn typing_never_puts_the_text_in_argv() {
        let s = settings(&j!({"bundle_id": "com.example.wda"}));
        let script = s.type_script();
        assert!(script.contains("-c "), "{script}");
        assert!(script.contains("universal-hid-service"), "{script}");
        assert!(script.contains("sys.stdin.readline()"), "{script}");
        // The planned command shows a placeholder for stdin, never digits.
        let p = plan(Mode::Bootstrap, Some(&s), "http://x:8100");
        assert_eq!(p["commands"]["hid_type_stdin"], j!("<passcode from passcode_cmd, one line>"));
        assert_eq!(p["dry_run"], j!(true));
        assert_eq!(plan(Mode::Bootstrap, None, "http://x:8100")["pmd"], j!(false));
    }

    #[test]
    fn local_type_wrapper_feeds_the_secret_over_stdin() {
        // A stand-in "python" records its argv and stdin; the secret reaches stdin only.
        let tmp = crate::testutil::TempDir::new("tt-pmd-type-");
        let fake = tmp.path().join("fakepy");
        let argv_log = tmp.path().join("argv");
        let stdin_log = tmp.path().join("stdin");
        std::fs::write(
            &fake,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\ncat > {}\n", argv_log.display(), stdin_log.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let raw = j!({"bundle_id": "com.example.wda", "pmd": {"python": fake.to_string_lossy(), "ssh_host": "local"}});
        let s = settings(&raw);
        let secret = "424242";
        let ran = run_bounded(&s.argv(&s.type_script()), Some(format!("{secret}\n").as_bytes()), 10.0).unwrap();
        assert_eq!(ran.code, Some(0));
        let argv = std::fs::read_to_string(&argv_log).unwrap();
        assert!(!argv.contains(secret), "secret leaked into argv: {argv}");
        assert!(argv.contains("universal-hid-service"), "{argv}");
        assert_eq!(std::fs::read_to_string(&stdin_log).unwrap(), format!("{secret}\n"));
    }

    #[test]
    fn bounded_runner_kills_on_timeout() {
        let t0 = std::time::Instant::now();
        let e = run_bounded(&["sh".into(), "-c".into(), "sleep 5".into()], None, 0.3).err().unwrap();
        assert!(e.contains("timed out"), "{e}");
        assert!(t0.elapsed().as_secs_f64() < 3.0);
    }

    #[test]
    fn remote_steps_are_offline_in_test_builds() {
        let _e = crate::testutil::set_env(&[("TURBOTAP_TEST_ALLOW_REMOTE", None)]);
        let s = settings(&j!({"bundle_id": "com.example.wda"}));
        let e = s.run("screenshot", "true", None, 1.0, true).unwrap_err().to_string();
        assert!(e.contains("disabled in test builds"), "{e}");
    }

    #[test]
    fn stderr_hint_strips_rich_boxes_and_warnings() {
        let err = "UserWarning: urllib3 v2\n╭─ Error ─╮\n│ No such option: --udid  │\n╰─────────╯\n";
        assert_eq!(stderr_hint(err.as_bytes()), "No such option: --udid");
    }

    fn lines(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn classify_recognises_only_specific_typing_targets() {
        assert_eq!(classify(&lines(&["Oppgi iPhone-koden for XCTest", "Enable UI Automation"]), false), Screen::XctestSheet);
        let pad = ["Oppgi kode", "1", "2 ABC", "3 DEF", "4 GHI", "5 JKL", "6 MNO", "7 PQRS", "8 TUV", "9 WXYZ", "0", "Nødsituasjon", "Avbryt"];
        assert_eq!(classify(&lines(&pad), false), Screen::PasscodePad);
        assert_eq!(classify(&lines(&["Enter Passcode", "ABC", "DEF", "GHI", "JKL", "Emergency", "Cancel"]), false), Screen::PasscodePad);
        // A phone dialer has the keypad letters but no passcode wording: never typed into.
        let dialer = ["1", "2 ABC", "3 DEF", "4 GHI", "5 JKL", "6 MNO", "7 PQRS", "8 TUV", "9 WXYZ", "Favorites", "Recents", "Keypad"];
        assert_eq!(classify(&lines(&dialer), false), Screen::Other);
        assert_eq!(classify(&lines(&["11:45", "Sveip opp for å åpne"]), false), Screen::LockScreen);
        assert_eq!(classify(&[], true), Screen::Dark);
        assert_eq!(classify(&lines(&["Calculator", "AC", "7", "8"]), true), Screen::Other);
        assert_eq!(classify(&lines(&["Settings"]), false), Screen::Other);
    }

    #[test]
    fn type_wrapper_parses_and_refuses_empty_stdin() {
        use std::process::{Command, Stdio};
        if Command::new("python3").arg("--version").output().is_err() {
            return; // no Python in this test image
        }
        let mut child = Command::new("python3")
            .arg("-c")
            .arg(TYPE_WRAPPER)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn python3");
        drop(child.stdin.take());
        let out = child.wait_with_output().expect("python3 output");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "empty stdin must fail");
        assert!(!err.contains("IndentationError") && !err.contains("SyntaxError"), "wrapper must be valid Python: {err}");
        assert!(err.contains("nothing to type on stdin"), "{err}");
    }
}
