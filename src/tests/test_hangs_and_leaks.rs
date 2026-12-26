//! External programs and servers that misbehave: helpers that leave a background
//! process holding their output, a hung ssh, a corrupt HTTP length, a cache path that
//! cannot be replaced, a missing `ping`.
use crate::testutil::{isolated_cache, set_env, MockState, MockWda, TempDir};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::time::Instant;

/// Exits at once, but its background child keeps stdout open for 6 s.
const LEAVES_A_CHILD: &str = "echo out; sleep 6 &";

fn script(dir: &TempDir, name: &str, body: &str) -> String {
    let p = dir.path().join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p.to_str().unwrap().to_string()
}

fn path_with(dir: &TempDir) -> String {
    format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap_or_default())
}

#[test]
fn credential_helper_timeout_covers_a_background_child_holding_stdout() {
    let dir = TempDir::new("tt-hang-cred-");
    let helper = script(&dir, "helper", LEAVES_A_CHILD);
    let t0 = Instant::now();
    let err = crate::config::check_output_bounded(&helper, Some(1.0)).unwrap_err().to_string();
    assert!(err.contains("timed out"), "{err}");
    assert!(t0.elapsed().as_secs_f64() < 4.0, "waited {:?}", t0.elapsed());
    // A helper that closes its output is still read in full.
    let ok = script(&dir, "ok", "echo 1234; sleep 6 >/dev/null 2>&1 &");
    assert_eq!(crate::config::check_output_bounded(&ok, Some(3.0)).unwrap(), "1234\n");
}

#[test]
fn bounded_command_timeout_covers_a_background_child_holding_output() {
    let argv = |s: &str| vec!["sh".to_string(), "-c".to_string(), s.to_string()];
    let t0 = Instant::now();
    let Err(err) = crate::pmd::run_bounded(&argv(LEAVES_A_CHILD), None, 1.0) else {
        panic!("returned a result after {:?}", t0.elapsed());
    };
    assert!(err.contains("timed out"), "{err}");
    assert!(t0.elapsed().as_secs_f64() < 4.0, "waited {:?}", t0.elapsed());
    let ran = crate::pmd::run_bounded(&argv("cat; echo err >&2; exit 3"), Some(b"in"), 5.0).unwrap();
    assert_eq!((ran.code, ran.stdout.as_slice(), ran.stderr.as_slice()), (Some(3), &b"in"[..], &b"err\n"[..]));
}

#[test]
fn app_list_command_timeout_covers_a_background_child_holding_stdout() {
    let _env = set_env(&[("TURBOTAP_TEST_ALLOW_REMOTE", Some("1"))]);
    let argv = |s: &str| vec!["sh".to_string(), "-c".to_string(), s.to_string()];
    let t0 = Instant::now();
    let err = crate::apps::run_capture(&argv(LEAVES_A_CHILD), 1.0).unwrap_err().to_string();
    assert!(err.contains("timed out after 1 seconds"), "{err}");
    assert!(t0.elapsed().as_secs_f64() < 4.0, "waited {:?}", t0.elapsed());
    assert_eq!(crate::apps::run_capture(&argv("echo hi"), 5.0).unwrap(), "hi\n");
}

#[test]
fn otp_type_gives_up_on_a_hung_ssh() {
    let _cache = isolated_cache();
    let dir = TempDir::new("tt-hang-ssh-");
    script(&dir, "ssh", "exec sleep 6");
    let path = path_with(&dir);
    let _env = set_env(&[("PATH", Some(path.as_str())), ("TURBOTAP_TEST_ALLOW_REMOTE", Some("1"))]);
    let mock = MockWda::start(MockState::default());
    let mut client = mock.client();
    let t0 = Instant::now();
    let err = crate::cli::cmd_otp_type(&mut client, None, "%code%", 0, 0.5, "mac.test").unwrap_err().to_string();
    assert!(err.contains("ssh to mac.test did not answer"), "{err}");
    assert!(t0.elapsed().as_secs_f64() < 4.0, "waited {:?}", t0.elapsed());
}

#[test]
fn an_absurd_response_length_is_an_error_not_an_abort() {
    for head in [
        "Content-Length: 9223372036854775000\r\n\r\n",
        "Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\nfffffffffffffffe\r\n",
    ] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let _ = s.write_all(format!("HTTP/1.1 200 OK\r\n{head}").as_bytes());
        });
        let mut conn = crate::wda::Conn::new("127.0.0.1", port);
        conn.connect(5.0).unwrap();
        let Err(err) = conn.request("GET", "/status", None, &[]) else { panic!("accepted {head:?}") };
        assert!(err.to_string().contains("too large"), "{err}");
        srv.join().unwrap();
    }
}

#[test]
fn a_failed_session_cache_write_leaves_no_temp_file() {
    let _cache = isolated_cache();
    let mut client = crate::wda::WdaClient::new("http://127.0.0.1:1", "", None);
    client.sid = Some("SID".into());
    let target = client.session_cache_file();
    // A directory in the way makes the final rename fail.
    std::fs::create_dir_all(target.join("x")).unwrap();
    client.save_session_cache(serde_json::Map::new());
    let left: Vec<_> = std::fs::read_dir(target.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_ping_that_cannot_start_does_not_hide_the_wda_error() {
    let _cache = isolated_cache();
    let dir = TempDir::new("tt-no-ping-");
    // A self-referencing link fails to start (ELOOP) without a search of the rest of PATH.
    std::os::unix::fs::symlink("ping", dir.path().join("ping")).unwrap();
    let path = path_with(&dir);
    let _env = set_env(&[("PATH", Some(path.as_str()))]);
    let mut client = crate::wda::WdaClient::new("http://127.0.0.1:1", "", None);
    let err = client.ensure_session_no_restart(None, false).unwrap_err().to_string();
    assert!(err.contains("WDA unreachable"), "{err}");
}
