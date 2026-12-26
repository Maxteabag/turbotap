//! Argument parsing and subcommands (Python `main`, `run_cli`, `_main`,
//! `_cli_subcommand`, `_daemon_requested`, `cmd_tree`, `cmd_screenshot`,
//! `cmd_otp_type`; v0.10.0 cli.py L5876-6078).
//!
//! The clap definition mirrors the Python argparse parser: global options before the
//! subcommand, the same subcommands, options, defaults and choices, usage errors on
//! stderr with exit 2, `--help` on stdout with exit 0, and unambiguous long-option
//! prefixes accepted (argparse `allow_abbrev`). Help and usage text go through
//! [`crate::out`] so the warm daemon streams them to its caller.
use crate::error::{Error, Result};
use crate::json;
use crate::wda::WdaClient;
use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{json as j, Value};

/// Process entry point: daemon forwarding, then [`run_cli`]. Returns the exit code.
pub fn main_entry() -> i32 {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    main_with(&argv)
}

/// Python `main(argv)`: forward to the warm daemon when requested and it confirms
/// the request, otherwise run here.
pub fn main_with(argv: &[String]) -> i32 {
    if daemon_requested(argv) {
        if let Some(code) = crate::daemon::forward(argv) {
            return code;
        }
    }
    run_cli(argv)
}

/// One CLI invocation in this process (the warm daemon calls this per request).
/// Errors print `turbotap: <message>` to stderr and return 1.
pub fn run_cli(argv: &[String]) -> i32 {
    let _redaction = crate::redaction::Invocation::begin();
    crate::stop::take_stopped();
    let r = main_inner(argv);
    // A stop file that appeared mid-run ends the command like one present at start.
    let stopped = crate::stop::take_stopped();
    match r {
        Ok(_) if stopped => crate::stop::STOP_EXIT,
        Ok(_) if crate::redaction::failed() => 1,
        Ok(code) => code,
        Err(e) => {
            crate::errln!("turbotap: {e}");
            if stopped {
                crate::stop::STOP_EXIT
            } else {
                1
            }
        }
    }
}

/// Subcommands that always run in the calling process (never in the daemon).
pub const DAEMON_LOCAL_CMDS: &[&str] = &["daemon", "install-skill", "deploy", "bootstrap", "recover"];
const GLOBAL_VALUE_OPTS: &[&str] = &[
    "--url",
    "--device",
    "--udid",
    "--allow-app",
    "--allow-label",
    "--allow-url-scheme",
    "--input",
];

/// `(subcommand, --daemon seen, --no-daemon seen, other option seen)` from the
/// global options before the subcommand.
pub fn cli_subcommand(argv: &[String]) -> (Option<String>, bool, bool, bool) {
    let (mut daemon, mut no_daemon, mut other) = (false, false, false);
    let mut i = 0;
    while i < argv.len() {
        let tok = argv[i].as_str();
        if tok == "--daemon" {
            daemon = true;
        } else if tok == "--no-daemon" {
            no_daemon = true;
        } else if GLOBAL_VALUE_OPTS.contains(&tok) {
            i += 1;
        } else if tok.starts_with('-') {
            if !GLOBAL_VALUE_OPTS.contains(&tok.split('=').next().unwrap_or(tok)) {
                other = true;
            }
        } else {
            return (Some(tok.to_string()), daemon, no_daemon, other);
        }
        i += 1;
    }
    (None, daemon, no_daemon, other)
}

/// L5989. True when this invocation should go through the warm daemon: `--daemon` or
/// `TURBOTAP_DAEMON=1`, not `--no-daemon`, and a device subcommand (daemon management,
/// install-skill, deploy and bare `--help` always run here).
pub fn daemon_requested(argv: &[String]) -> bool {
    daemon_requested_env(argv, crate::config::env("TURBOTAP_DAEMON").as_deref())
}

/// [`daemon_requested`] with an explicit `TURBOTAP_DAEMON` value.
pub(crate) fn daemon_requested_env(argv: &[String], turbotap_daemon: Option<&str>) -> bool {
    let (cmd, daemon, no_daemon, other) = cli_subcommand(argv);
    let env = turbotap_daemon.unwrap_or("").trim();
    let env = env == "1"
        || env.eq_ignore_ascii_case("true")
        || env.eq_ignore_ascii_case("yes")
        || env.eq_ignore_ascii_case("on");
    match cmd {
        Some(c) => (daemon || env) && !no_daemon && !other && !DAEMON_LOCAL_CMDS.contains(&c.as_str()),
        None => false,
    }
}

/// argparse treats `-1` / `-.5` as values (not options) because no turbotap option
/// looks like a negative number; clap needs that spelled out per argument. Float
/// options take any hyphen value (clap's negative-number check misses `-.5`); a
/// non-number such as `--scale --quiet` is still a usage error (exit 2) from
/// `parse_py_float`, as in argparse.
fn float_arg(name: &'static str) -> Arg {
    Arg::new(name).long(name).value_parser(parse_py_float).action(ArgAction::Set).allow_hyphen_values(true)
}

fn int_arg(name: &'static str) -> Arg {
    Arg::new(name).long(name).value_parser(parse_py_int).allow_negative_numbers(true)
}

/// Python `float()`: surrounding whitespace allowed, `inf`/`nan` accepted.
fn parse_py_float(s: &str) -> std::result::Result<f64, String> {
    s.trim().replace('_', "").parse::<f64>().map_err(|_| format!("invalid float value: {}", json::py_repr_str(s)))
}

/// Python `int()`.
fn parse_py_int(s: &str) -> std::result::Result<i64, String> {
    s.trim().replace('_', "").parse::<i64>().map_err(|_| format!("invalid int value: {}", json::py_repr_str(s)))
}

/// Repeatable `--allow-app BUNDLE_ID` (global and on the input subcommands).
fn allow_app_arg() -> Arg {
    Arg::new("allow-app").long("allow-app").value_name("BUNDLE_ID").action(ArgAction::Append).help(
        "also allow input into this app for this run (repeatable; extends allowed_apps / TURBOTAP_ALLOWED_APPS, never disables the app guard)",
    )
}

fn allow_label_arg() -> Arg {
    Arg::new("allow-label")
        .long("allow-label")
        .value_name("EXACT_LABEL")
        .action(ArgAction::Append)
        .hide(true)
        .help("deprecated compatibility option with no effect")
}

fn allow_url_scheme_arg() -> Arg {
    Arg::new("allow-url-scheme").long("allow-url-scheme").value_name("SCHEME").action(ArgAction::Append).help(
        "let url: open this exact custom scheme (e.g. myapp) for this run while the app guard is on, only together \
         with --allow-app and while that app is confirmed in front before and after (repeatable; never http, https, \
         tel, sms, mailto or other system schemes). On a shared test phone, get the phone owner's go before each use",
    )
}

/// `--deny-also` values plus config `deny_also` (the device's own, else top-level; a
/// string or a list): label patterns the caller adds, in their locale.
fn deny_also_values(m: &ArgMatches, sm: &ArgMatches, dev_key: Option<&str>) -> Vec<String> {
    let mut out = many_values(m, sm, "deny-also");
    let cfg = crate::config::current();
    let dev = dev_key.and_then(|k| cfg.raw.get("devices").and_then(|d| d.get(k))).and_then(|r| r.get("deny_also"));
    match dev.or_else(|| cfg.raw.get("deny_also")) {
        Some(Value::String(s)) if !s.trim().is_empty() => out.push(s.clone()),
        Some(Value::Array(a)) => out.extend(a.iter().filter_map(|e| e.as_str()).filter(|s| !s.trim().is_empty()).map(String::from)),
        _ => {}
    }
    out
}

fn many_values(m: &ArgMatches, sm: &ArgMatches, name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for mm in [m, sm] {
        if let Ok(Some(v)) = mm.try_get_many::<String>(name) {
            out.extend(v.cloned());
        }
    }
    out
}

fn flag(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name).long(name).action(ArgAction::SetTrue).help(help)
}

/// The argparse parser of L5998, as a clap command.
pub fn build_command() -> Command {
    let vision_scale_help = format!(
        "direct CGImage capture at this fraction of each dimension, 0 < FACTOR <= 1 (default {})",
        json::py_float(crate::vision::VISION_DEFAULT_SCALE)
    );
    Command::new("turbotap")
        .about("Fast generic WebDriverAgent (WDA) controller for physical iOS devices")
        .version(crate::VERSION)
        .infer_long_args(true)
        .subcommand_required(true)
        .arg_required_else_help(false)
        .arg(Arg::new("url").long("url").value_name("URL").help("WDA base URL (or set WDA_URL / ~/.config/turbotap/config.json)"))
        .arg(Arg::new("device").long("device").value_name("DEVICE").help("device key from ~/.config/turbotap/config.json (or WDA_DEVICE)"))
        .arg(Arg::new("udid").long("udid").value_name("UDID").help("device UDID (or WDA_UDID / config.json)"))
        .arg(allow_app_arg())
        .arg(allow_label_arg())
        .arg(allow_url_scheme_arg())
        .arg(flag(
            "daemon",
            "run through the warm local daemon when it is running (or TURBOTAP_DAEMON=1); falls back to this process otherwise",
        ))
        .arg(flag("no-daemon", "never use the daemon, even with TURBOTAP_DAEMON=1"))
        .arg(
            Arg::new("input")
                .long("input")
                .value_name("BACKEND")
                .value_parser(crate::pmd::INPUT_BACKENDS)
                .help("input backend: wda (default, or config 'input'), auto (same as wda for now), hid (Phase 2: refused; use bootstrap/recover)"),
        )
        .subcommand(pmd_command(
            "bootstrap",
            "when WDA is down: unlock over pymobiledevice3 HID, launch the WDA runner over DVT, approve the XCTest UI Automation sheet, then preflight",
        )
        .arg(flag("no-pmd", "do not use pymobiledevice3: restart WDA with the xcodebuild deploy script, then unlock over WDA")))
        .subcommand(pmd_command(
            "recover",
            "relaunch the WDA runner over pymobiledevice3 DVT when xcodebuild/devicectl cannot reach the phone, approve the XCTest sheet, then preflight",
        ))
        .subcommand(
            Command::new("preflight")
                .about("session, lock state, foreground app, screen size, one small capture, and whether the phone is ready")
                .arg(flag("stock", "skip the combined wda-turbo v6 /wda/fastPreflight read and use the three stock reads"))
                .arg(flag("require-ready", "exit 1 after the JSON when not ready (locked, no answer, or an empty capture)")),
        )
        .subcommand(
            Command::new("daemon")
                .about("opt-in warm local daemon (private Unix socket) for repeated CLI calls")
                .arg(Arg::new("action").required(true).value_parser(["start", "stop", "status"]))
                .arg(
                    float_arg("idle")
                        .value_name("SECONDS")
                        .help("exit after this long without requests (default 900, or TURBOTAP_DAEMON_IDLE)"),
                )
                .arg(flag("foreground", "start: serve in this process (for a supervisor)")),
        )
        .subcommand(Command::new("unlock"))
        .subcommand(
            Command::new("timings")
                .about("summarize the per-step timing log: p50/p95/max per step or app, slowest and most retried steps")
                .long_about(
                    "Every flow step appends one JSON line to $XDG_STATE_HOME/turbotap/timings.jsonl \
                     (default ~/.local/state; TURBOTAP_TIMINGS=PATH moves it, TURBOTAP_TIMINGS=0 turns it off). \
                     Typed text and credentials are never logged.",
                )
                .arg(Arg::new("since").long("since").value_name("WHEN").help("30m, 2h, 1d, epoch seconds or YYYY-MM-DD[THH:MM] (UTC)"))
                .arg(Arg::new("by").long("by").value_name("KEY").default_value("step").value_parser(["step", "app", "step+app"]))
                .arg(Arg::new("file").long("file").value_name("PATH").help("read this log instead"))
                .arg(Arg::new("top").long("top").value_name("N").value_parser(clap::value_parser!(usize)).default_value("10"))
                .arg(flag(
                    "receipt",
                    "one run's wall clock split: helper/agent between steps, WDA, app wait, turbotap; retries, failures, longest gaps (with --since/--until and --device)",
                ))
                .arg(Arg::new("until").long("until").value_name("WHEN").help("with --receipt: end of the run (same forms as --since)")),
        )
        .subcommand(
            Command::new("install-skill")
                .about("install the turbotap agent skills (Claude Code, Codex, ...)")
                .long_about(
                    "Copy the turbotap and turbotap-retro skills into agent skill folders. \
                     Default: ~/.agents/skills and ~/.claude/skills where they exist, else ~/.agents/skills.",
                )
                .arg(flag("agents", "~/.agents/skills"))
                .arg(flag("claude", "~/.claude/skills"))
                .arg(flag("codex", "~/.codex/skills"))
                .arg(Arg::new("dir").long("dir").value_name("DIR").action(ArgAction::Append).help("any skills folder (repeatable)"))
                .arg(flag("force", "replace a different folder with the same name")),
        )
        .subcommand(
            Command::new("deploy")
                .about("build + start the wda-turbo patched WebDriverAgent on the Mac host")
                .arg(flag("no-build", "only restart the existing build")),
        )
        .subcommand(
            Command::new("ocr")
                .arg(float_arg("scale").default_value("1.5").help("OCR px per point"))
                .arg(int_arg("y0").default_value("0").help("crop band top (pt)"))
                .arg(int_arg("y1").help("crop band bottom (pt), default screen bottom")),
        )
        .subcommand(
            Command::new("vision-ocr")
                .about("on-device Apple Vision OCR of the full screen as JSON (wda-turbo v6)")
                .arg(
                    Arg::new("mode")
                        .long("mode")
                        .value_parser(crate::vision::VISION_MODES)
                        .default_value("accurate")
                        .help("accurate uses language correction (default); fast skips it"),
                )
                .arg(float_arg("scale").value_name("FACTOR").help(vision_scale_help)),
        )
        .subcommand(Command::new("tap-ocr").arg(Arg::new("text").required(true)).arg(allow_app_arg()))
        .subcommand(Command::new("tree"))
        .subcommand(Command::new("screenshot").arg(Arg::new("out").required(true)))
        .subcommand(
            Command::new("flow")
                .about("run many UI steps in one process")
                .after_help(crate::flow::FLOW_HELP)
                .arg(Arg::new("steps").value_name("STEP").required(true).num_args(1..).action(ArgAction::Append).allow_negative_numbers(true))
                .arg(float_arg("timeout").default_value("8.0").help("per waiting step (s)"))
                .arg(float_arg("scale").default_value("1.5").help("OCR px per point"))
                .arg(Arg::new("deny").long("deny").help("regex of target labels to refuse"))
                .arg(
                    Arg::new("deny-also")
                        .long("deny-also")
                        .value_name("REGEX")
                        .action(ArgAction::Append)
                        .help("additional regex of target labels to refuse (repeatable; also config deny_also); never relaxed, and used to refuse key:return or multi-line text when the keyboard's keys match"),
                )
                .arg(Arg::new("no-deny").long("no-deny").action(ArgAction::SetTrue).help("disable --deny and --deny-also, including configured deny_also"))
                .arg(flag("quiet", "no per-step progress on stderr"))
                .arg(allow_app_arg())
                .arg(allow_label_arg())
                .arg(allow_url_scheme_arg()),
        )
        .subcommand(
            Command::new("otp-type")
                .arg(Arg::new("code").long("code"))
                .arg(Arg::new("pattern").long("pattern").default_value("%code%"))
                .arg(int_arg("after-rowid").default_value("0"))
                .arg(float_arg("timeout").default_value("20.0"))
                .arg(Arg::new("mac-host").long("mac-host"))
                .arg(allow_app_arg()),
        )
}

/// `bootstrap` / `recover` (they also take `--device` after the subcommand).
fn pmd_command(name: &'static str, about: &'static str) -> Command {
    Command::new(name)
        .about(about)
        .arg(Arg::new("device").long("device").value_name("DEVICE").help("device key from ~/.config/turbotap/config.json (same as the global --device)"))
        .arg(
            Arg::new("ssh-host")
                .long("ssh-host")
                .value_name("HOST")
                .help("host the iPhone is plugged into, where pymobiledevice3 runs (default pmd.ssh_host, else mac_host; 'local' runs it here)"),
        )
        .arg(flag("dry-run", "print the plan and the pymobiledevice3 commands; touch nothing"))
}

fn s<'a>(m: &'a ArgMatches, k: &str) -> Option<&'a str> {
    m.get_one::<String>(k).map(String::as_str)
}

fn f(m: &ArgMatches, k: &str) -> Option<f64> {
    m.get_one::<f64>(k).copied()
}

fn i(m: &ArgMatches, k: &str) -> Option<i64> {
    m.get_one::<i64>(k).copied()
}

fn b(m: &ArgMatches, k: &str) -> bool {
    m.get_flag(k)
}

fn parse_cli(argv: &[String]) -> std::result::Result<ArgMatches, clap::Error> {
    static CMD: std::sync::Mutex<Option<Command>> = std::sync::Mutex::new(None);
    let mut guard = CMD.lock().unwrap_or_else(|e| e.into_inner());
    let cmd = guard.get_or_insert_with(build_command);
    cmd.try_get_matches_from_mut(std::iter::once("turbotap").chain(argv.iter().map(String::as_str)))
}

/// Python `_main` (L5998): parse, then dispatch. Returns the exit code.
fn main_inner(argv: &[String]) -> Result<i32> {
    let m = match parse_cli(argv) {
        Ok(m) => m,
        Err(e) => {
            let text = e.render().to_string();
            if e.use_stderr() {
                crate::out::print_err(&text);
            } else {
                crate::out::print_out(&text);
            }
            return Ok(e.exit_code());
        }
    };
    let Some((cmd, sm)) = m.subcommand() else {
        return Ok(2);
    };
    match cmd {
        "install-skill" => {
            let dirs: Vec<String> = sm.get_many::<String>("dir").map(|v| v.cloned().collect()).unwrap_or_default();
            crate::skills::cmd_install_skill(b(sm, "agents"), b(sm, "claude"), b(sm, "codex"), &dirs, b(sm, "force"))?;
            return Ok(0);
        }
        "timings" => {
            let top = sm.get_one::<usize>("top").copied().unwrap_or(10);
            if b(sm, "receipt") {
                return crate::timings::cmd_timings_receipt(s(sm, "since"), s(sm, "until"), s(&m, "device"), s(sm, "file"), top);
            }
            return crate::timings::cmd_timings(s(sm, "since"), s(sm, "by").unwrap_or("step"), s(sm, "file"), top);
        }
        "daemon" => {
            return crate::daemon::cmd_daemon(s(sm, "action").unwrap_or("status"), f(sm, "idle"), b(sm, "foreground"));
        }
        _ => {}
    }
    crate::config::reload();
    // bootstrap/recover also accept --device after the subcommand.
    let sub_device = sm.try_get_one::<String>("device").ok().flatten().map(String::as_str);
    let device_arg = match (s(&m, "device"), sub_device) {
        (Some(a), Some(b)) if a != b => {
            return Err(Error::value(format!("--device given twice with different values ({} and {})", json::py_repr_str(a), json::py_repr_str(b))))
        }
        (a, b) => a.or(b),
    };
    // One resolution for endpoint, UDID, device key, allowlist and stop file.
    let target = crate::config::resolve_target(s(&m, "url"), device_arg, s(&m, "udid"));
    if crate::stop::STOP_CMDS.contains(&cmd) {
        // Before anything touches WDA, the Mac or the phone: an unresolvable device
        // means its stop file is unknown too.
        if let Some(e) = target.identity_error.as_ref() {
            crate::errln!("turbotap: device identity unresolved ({e}); its stop_file is unknown; refusing {cmd}");
            return Ok(crate::stop::STOP_EXIT);
        }
        let keys: Vec<&str> = target.dev_key.iter().map(String::as_str).collect();
        if let Some(msg) = crate::stop::refusal(cmd, &keys) {
            crate::errln!("turbotap: {msg}");
            return Ok(crate::stop::STOP_EXIT);
        }
    }
    let input = crate::pmd::resolve_input(s(&m, "input"), &crate::config::current().raw, target.dev_key.as_deref())?;
    crate::pmd::check_input_backend(input, cmd)?;
    crate::skills::sync_skills_if_stale();
    let url = target.url.clone().ok_or_else(crate::config::no_url_error)?;
    let allowed = match target.identity_error.as_ref() {
        Some(e) => Err(e.clone()),
        None => crate::guard::resolve_allowlist(target.dev_key.as_deref(), &many_values(&m, sm, "allow-app")),
    };
    crate::redaction::configure(&url, &target.udid)?;
    let mut client = WdaClient::new(&url, &target.udid, target.dev_key.as_deref());
    // Connect only to the addresses the identity, allowlist and stop file were
    // resolved for; the host name is not resolved again.
    client.pin_addrs(target.addrs.clone());
    client.set_run_allow(many_values(&m, sm, "allow-app"));
    if !many_values(&m, sm, "allow-label").is_empty() {
        crate::errln!("turbotap: warning: --allow-label is deprecated and has no effect");
    }
    client.set_allow_url_schemes(many_values(&m, sm, "allow-url-scheme"));
    if crate::stop::STOP_CMDS.contains(&cmd) {
        let keys: Vec<&str> = target.dev_key.iter().map(String::as_str).collect();
        // Resolved by the start gate just above (an error there already refused).
        client.stop_paths = crate::stop::paths_for(&keys).unwrap_or_default();
    } else {
        // Read-only commands must never SSH to the Mac to restart WDA.
        client.allow_wda_restart = false;
    }
    client.deny_also = deny_also_values(&m, sm, target.dev_key.as_deref());
    match allowed {
        Ok(list) => client.set_allowed_apps(list),
        // A broken config.json or an unresolvable device never means "no guard".
        Err(reason) => client.set_guard_policy_error(reason),
    }
    match cmd {
        "preflight" | "unlock" | "ocr" | "vision-ocr" | "tree" | "screenshot" => {
            let (t0, req0) = (crate::clock::real_now(), client.stats);
            client.req_kinds.clear();
            let r = match cmd {
                "preflight" => crate::wda::cmd_preflight(&mut client, b(sm, "stock"), b(sm, "require-ready")),
                "unlock" => crate::wda::cmd_unlock(&mut client),
                "ocr" => crate::ocr::cmd_ocr(&mut client, f(sm, "scale").unwrap_or(1.5), i(sm, "y0").unwrap_or(0), i(sm, "y1")),
                "vision-ocr" => crate::vision::cmd_vision_ocr(
                    &mut client,
                    s(sm, "mode").unwrap_or("accurate"),
                    f(sm, "scale").unwrap_or(crate::vision::VISION_DEFAULT_SCALE),
                ),
                "tree" => cmd_tree(&mut client),
                _ => cmd_screenshot(&mut client, s(sm, "out").unwrap_or("")),
            };
            crate::timings::record_command(&client, cmd, t0, req0, r.as_ref().err());
            r?
        }
        "deploy" => crate::deploy::cmd_deploy(&mut client, b(sm, "no-build"))?,
        "bootstrap" | "recover" => {
            let mode = if cmd == "bootstrap" { crate::pmd::Mode::Bootstrap } else { crate::pmd::Mode::Recover };
            let no_pmd = sm.try_get_one::<bool>("no-pmd").ok().flatten().copied().unwrap_or(false);
            let settings = if no_pmd {
                None
            } else {
                let cfg = crate::config::current();
                let bundle_env = crate::config::env_nonempty("WDA_BUNDLE");
                Some(crate::pmd::PmdSettings::resolve(
                    &cfg.raw,
                    target.dev_key.as_deref(),
                    &target.udid,
                    s(sm, "ssh-host"),
                    &cfg.mac_host,
                    bundle_env.as_deref(),
                )?)
            };
            return crate::pmd::cmd_run(&mut client, mode, settings.as_ref(), b(sm, "dry-run"));
        }
        "tap-ocr" => crate::flow::cmd_tap_ocr(client, s(sm, "text").unwrap_or(""))?,
        "flow" => {
            let steps: Vec<String> = sm.get_many::<String>("steps").map(|v| v.cloned().collect()).unwrap_or_default();
            let mut deny = s(sm, "deny");
            let disabled_by = if b(sm, "no-deny") {
                Some("--no-deny")
            } else if deny == Some("") {
                Some("empty --deny")
            } else {
                None
            };
            if let Some(flag) = disabled_by {
                if !client.deny_also.is_empty() {
                    crate::errln!(
                        "turbotap: warning: {flag}: ignoring {} deny_also pattern(s) from --deny-also/config",
                        client.deny_also.len()
                    );
                    client.deny_also.clear();
                }
                deny = None;
            }
            return crate::flow::cmd_flow(
                client,
                &steps,
                f(sm, "timeout").unwrap_or(8.0),
                f(sm, "scale").unwrap_or(1.5),
                deny,
                b(sm, "quiet"),
            );
        }
        "otp-type" => {
            let mac_host = match s(sm, "mac-host") {
                Some(h) => h.to_string(),
                None => crate::config::current().mac_host.clone(),
            };
            cmd_otp_type(
                &mut client,
                s(sm, "code"),
                s(sm, "pattern").unwrap_or("%code%"),
                i(sm, "after-rowid").unwrap_or(0),
                f(sm, "timeout").unwrap_or(20.0),
                &mac_host,
            )?
        }
        other => return Err(Error::runtime(format!("unknown command {}", json::py_repr_str(other)))),
    }
    Ok(0)
}

/// Python `OSError` text: `[Errno N] <strerror>: '<path>'`.
pub(crate) fn py_os_error(e: &std::io::Error, path: &str) -> Error {
    let msg = e.to_string();
    let strerror = match msg.rfind(" (os error ") {
        Some(i) => msg[..i].to_string(),
        None => msg,
    };
    match e.raw_os_error() {
        Some(n) => Error::Os(format!("[Errno {n}] {strerror}: {}", json::py_repr_str(path))),
        None => Error::Os(format!("{strerror}: {}", json::py_repr_str(path))),
    }
}

/// L5876.
pub fn cmd_tree(client: &mut WdaClient) -> Result<()> {
    client.ensure_session_no_restart(None, true)?;
    let t0 = crate::clock::now();
    let res = client.req("GET", &client.spath("/wda/accessibleSource"), None, crate::wda::DEFAULT_TIMEOUT, None);
    let dt = (crate::clock::now() - t0) * 1000.0;
    let value = json::get(&res, "value");
    let empty = j!({});
    let node = if json::truthy(value) { value } else { &empty };
    let mut lines = Vec::new();
    crate::ui::walk_accessible(node, &mut lines, 0);
    let cap: usize = lines.iter().map(|l| l.len() + 1).sum::<usize>() + 48;
    let mut out = String::with_capacity(cap);
    use std::fmt::Write;
    let _ = writeln!(out, "# accessibleSource ({} items, {dt:.0} ms)", lines.len());
    for line in &lines {
        out.push_str(line);
        out.push('\n');
    }
    crate::out::print_out(&out);
    Ok(())
}

/// Python `base64.b64decode` (non-alphabet characters are discarded).
fn b64decode_lenient(s: &str) -> Result<Vec<u8>> {
    use base64::Engine;
    if s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')) {
        let trimmed = s.trim_end_matches('=');
        return base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(trimmed)
            .map_err(|e| Error::value(format!("Incorrect base64 data: {e}")));
    }
    let mut clean: Vec<u8> = s
        .bytes()
        .filter(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
        .collect();
    while clean.last() == Some(&b'=') {
        clean.pop();
    }
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(&clean)
        .map_err(|e| Error::value(format!("Incorrect base64 data: {e}")))
}

/// L5888.
pub fn cmd_screenshot(client: &mut WdaClient, out: &str) -> Result<()> {
    client.ensure_session_no_restart(None, true)?;
    let t0 = crate::clock::now();
    let res = client.req("GET", "/screenshot", None, crate::wda::DEFAULT_TIMEOUT, None);
    let b64 = json::get(&res, "value");
    if !json::truthy(b64) {
        return Err(crate::wda::empty_shot_error(client));
    }
    let Some(b64) = b64.as_str() else {
        return Err(Error::value(format!("argument should be a bytes-like object or ASCII string, not {}", json::py_repr(b64))));
    };
    crate::redaction::before_image_export()?;
    // Python opens the file before decoding: an unwritable path wins over bad data.
    let mut file = std::fs::File::create(out).map_err(|e| py_os_error(&e, out))?;
    let bytes = b64decode_lenient(b64)?;
    std::io::Write::write_all(&mut file, &bytes).map_err(|e| py_os_error(&e, out))?;
    drop(file);
    let dt = (crate::clock::now() - t0) * 1000.0;
    crate::outln!("{}", json::dumps(&j!({"ok": true, "path": out, "elapsed_ms": json::round_to(dt, 1)})));
    Ok(())
}

/// L5901.
pub fn cmd_otp_type(
    client: &mut WdaClient,
    code: Option<&str>,
    pattern: &str,
    after_rowid: i64,
    timeout: f64,
    mac_host: &str,
) -> Result<()> {
    client.ensure_session(None, true)?;
    client.guard_action = Some("otp-type".into());
    client.ensure_allowed_app("otp-type", None)?;
    let r = otp_type_inner(client, code, pattern, after_rowid, timeout, mac_host);
    client.guard_result(r)
}

/// Build the SQLite query for `otp-type` using a hex blob literal so `--pattern`
/// is never interpolated into SQL or remote shell syntax.
pub(crate) fn otp_sqlite_query(pattern: &str) -> Result<String> {
    if pattern.contains('\0') {
        return Err(Error::value("otp-type --pattern must not contain NUL bytes"));
    }
    let mut hex = String::with_capacity(pattern.len() * 2);
    for b in pattern.as_bytes() {
        use std::fmt::Write;
        let _ = write!(hex, "{b:02x}");
    }
    Ok(format!(
        "select ROWID, text from message where text like CAST(X'{hex}' AS TEXT) order by ROWID desc limit 1;\n"
    ))
}

/// The least time one `otp-type` ssh lookup gets, however little of `--timeout` is left.
const OTP_POLL_MIN_S: f64 = if cfg!(test) { 0.5 } else { 5.0 };

/// `child`'s exit status and stdout, or None (child killed) when it has not finished
/// within `limit` real seconds.
fn wait_output(
    child: &mut std::process::Child,
    limit: f64,
) -> std::io::Result<Option<(std::process::ExitStatus, Vec<u8>)>> {
    let deadline = crate::clock::real_now() + limit;
    let reader = crate::config::read_pipe(child.stdout.take());
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(crate::config::pipe_bytes(&reader, deadline).map(|out| (status, out)));
        }
        if crate::clock::real_now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        crate::clock::real_sleep(0.02);
    }
}

fn otp_type_inner(
    client: &mut WdaClient,
    code: Option<&str>,
    pattern: &str,
    after_rowid: i64,
    timeout: f64,
    mac_host: &str,
) -> Result<()> {
    let mut code: Option<String> = code.filter(|c| !c.is_empty()).map(String::from);
    if code.is_none() {
        if mac_host.trim().is_empty() || mac_host.starts_with('-') {
            return Err(Error::value(format!("invalid --mac-host: {}", json::py_repr_str(mac_host))));
        }
        let sql = otp_sqlite_query(pattern)?;
        let six = regex::Regex::new(r"\b(\d{6})\b").map_err(|e| Error::runtime(e.to_string()))?;
        let deadline = crate::clock::wall() + timeout;
        while crate::clock::wall() < deadline {
            crate::config::guard_remote("polling Messages over ssh")?;
            let mut cmd = std::process::Command::new("ssh");
            crate::config::apply_command_env(&mut cmd);
            let mut child = cmd
                .arg("--")
                .arg(mac_host)
                .arg("sqlite3 -readonly \"$HOME/Library/Messages/chat.db\"")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::inherit())
                .spawn()
                .map_err(|e| py_os_error(&e, "ssh"))?;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = std::io::Write::write_all(&mut stdin, sql.as_bytes());
            }
            // A lookup already under way gets a few seconds past --timeout, a hung ssh no more.
            let limit = (deadline - crate::clock::wall()).max(OTP_POLL_MIN_S);
            let Some((status, stdout)) = wait_output(&mut child, limit).map_err(|e| py_os_error(&e, "ssh"))? else {
                return Err(Error::timeout(format!("otp-type: ssh to {mac_host} did not answer within {limit:.0} s")));
            };
            if !status.success() {
                // CalledProcessError -> run_cli shows basename(cmd[1]) = the Mac host.
                let name = std::path::Path::new(mac_host)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| mac_host.to_string());
                return Err(Error::Subprocess { cmd: name, code: crate::deploy::exit_code_of(status) });
            }
            let row = String::from_utf8_lossy(&stdout).trim().to_string();
            if !row.is_empty() {
                let (rowid_str, text) = row.split_once('|').unwrap_or((row.as_str(), ""));
                let rowid: i64 = rowid_str.trim().parse().map_err(|_| {
                    Error::value(format!("invalid literal for int() with base 10: {}", json::py_repr_str(rowid_str)))
                })?;
                if rowid > after_rowid {
                    if let Some(m) = six.captures(text) {
                        code = Some(m[1].to_string());
                        break;
                    }
                }
            }
            crate::clock::sleep(0.8);
        }
    }
    let Some(code) = code else {
        return Err(Error::runtime("No 6-digit OTP code found"));
    };
    let res = client.req(
        "POST",
        &client.spath("/elements"),
        Some(&j!({"using": "class name", "value": "XCUIElementTypeTextField"})),
        crate::wda::DEFAULT_TIMEOUT,
        None,
    );
    let tfs = json::get(&res, "value");
    if let Some(first) = tfs.as_array().and_then(|a| a.first()) {
        let eid = match json::get(first, "ELEMENT") {
            Value::Null => return Err(Error::value("KeyError: 'ELEMENT'")),
            v => json::py_str(v),
        };
        client.req("POST", &client.spath(&format!("/element/{eid}/click")), Some(&j!({})), crate::wda::DEFAULT_TIMEOUT, None);
        crate::clock::sleep(0.25);
    }
    crate::redaction::before_input(&[&code])?;
    for d in code.chars() {
        let r = client.fast_keys_redacted(&d.to_string(), None, true);
        if r.is_object() && json::truthy(json::get(&r, "error")) {
            return Err(Error::runtime(format!("otp-type failed (error {})", json::py_str(json::get(&r, "error")))));
        }
        crate::clock::sleep(0.35);
    }
    crate::outln!("{}", json::dumps(&j!({"ok": true, "digits_typed": code.chars().count()})));
    Ok(())
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn reused_cli_parser_matches_across_subcommands_help_and_errors() {
        let s = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let m1 = parse_cli(&s(&["--url", "http://127.0.0.1:8100", "preflight", "--stock"])).unwrap();
        assert_eq!(m1.subcommand_name(), Some("preflight"));
        assert!(parse_cli(&s(&["--help"])).is_err());
        assert!(parse_cli(&s(&["flow"])).is_err());
        let m2 = parse_cli(&s(&["flow", "--no-deny", "--scale", "2.0", "ui", "tap:Settings"])).unwrap();
        let (cmd, sm) = m2.subcommand().unwrap();
        assert_eq!(cmd, "flow");
        assert!(sm.get_flag("no-deny"));
        assert_eq!(sm.get_one::<f64>("scale").copied(), Some(2.0));
        let m3 = parse_cli(&s(&["ocr", "--y0", "100", "--y1", "400"])).unwrap();
        assert_eq!(m3.subcommand_name(), Some("ocr"));
    }

    #[test]
    fn otp_sqlite_query_hex_encodes_pattern_and_rejects_nul() {
        let evil = "'; DROP TABLE message; -- $(id) \"`uname`\"";
        let q = otp_sqlite_query(evil).unwrap();
        assert!(q.contains("CAST(X'"), "{q}");
        assert!(!q.contains("DROP TABLE"), "{q}");
        assert!(!q.contains("$(id)"), "{q}");
        assert!(!q.contains("uname"), "{q}");
        assert!(otp_sqlite_query("bad\0pat").is_err());
    }

    #[test]
    fn daemon_forwarding_recognizes_all_global_value_options() {
        let s = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(daemon_requested_env(
            &s(&["--daemon", "--allow-url-scheme", "myapp", "--allow-app", "com.ex", "flow", "read"]),
            None
        ));
        assert!(daemon_requested_env(&s(&["--daemon", "--allow-url-scheme=myapp", "flow", "read"]), None));
        assert!(daemon_requested_env(&s(&["--daemon", "--allow-label", "Foo", "flow", "read"]), None));
        assert!(daemon_requested_env(&s(&["--daemon", "--input", "wda", "preflight"]), None));
    }
}

#[cfg(test)]
mod version_flag {
    use crate::testutil::capture::Capture;

    #[test]
    fn version_flag_prints_the_crate_version_and_exits_0() {
        for flag in ["--version", "-V"] {
            let cap = Capture::start();
            let code = super::run_cli(&[flag.to_string()]);
            assert_eq!(code, 0, "{flag}");
            assert!(cap.stdout().contains(crate::VERSION), "{flag}: {}", cap.stdout());
        }
    }
}
