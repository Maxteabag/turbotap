//! WDA answers and connections that go wrong half way: trees deeper than the JSON
//! parser's default limit, a server that trickles or never ends its answer, a
//! connection that closed while idle, a hung OCR process, and a screen size that is
//! missing or changes during a flow.
use crate::ocr::{Reader, ScreenReader};
use crate::testutil::loopback::LoopbackWda;
use crate::testutil::{b64_image, isolated_cache, set_env, solid_img, MockState, MockWda, Seq, TempDir};
use crate::wda::WdaClient;
use serde_json::json;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

/// A `/source?format=json` answer: `depth` nested containers around one button.
fn deep_source(depth: usize) -> Vec<u8> {
    let node = r#"{"type":"Other","rect":{"x":0,"y":0,"width":430,"height":932},"children":["#;
    let button = r#"{"type":"Button","label":"Deep","rect":{"x":100,"y":200,"width":40,"height":20}}"#;
    let mut s = String::from(r#"{"value":{"type":"Application","name":"Example","children":["#);
    s.push_str(&node.repeat(depth));
    s.push_str(button);
    s.push_str(&"]}".repeat(depth));
    s.push_str("]}}");
    s.into_bytes()
}

/// Answer each connection with `serve` on its own thread.
fn server(mut serve: impl FnMut(usize, TcpStream) + Send + 'static) -> WdaClient {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for (n, s) in listener.incoming().flatten().enumerate() {
            serve(n, s);
        }
    });
    WdaClient::new(&format!("http://127.0.0.1:{port}"), "", None)
}

fn read_some(s: &mut TcpStream) {
    let mut buf = [0u8; 4096];
    let _ = s.read(&mut buf);
}

#[test]
fn trees_as_deep_as_the_snapshot_setting_are_read() {
    let _cache = isolated_cache();
    // `ensure_session` asks WDA for 150 levels (`snapshotMaxDepth`).
    let srv = LoopbackWda::start(|_, path, _| {
        if path.starts_with("/session/") && path.contains("/source") {
            (200, "application/json".into(), deep_source(148))
        } else {
            (404, "text/plain".into(), b"unknown route".to_vec())
        }
    });
    let mut client = WdaClient::new(&srv.url, "", None);
    client.sid = Some("S".into());
    let (controls, app, _) = crate::ui::fetch_ui_controls_full(&mut client, (430, 932), false, None, 0, true, Some(5.0));
    let controls = controls.expect("the tree was not read");
    assert_eq!((app.as_str(), controls.len()), ("Example", 1));
    assert_eq!((controls[0].label.as_str(), controls[0].x, controls[0].y), ("Deep", 120, 210));
    // The untyped reads behind `readfield:` and the keyboard check use the same tree.
    let raw = client.get("/session/S/source?format=json");
    assert!(!crate::json::has_err(&raw), "{}", raw["error"]);
    assert!(client.strict_get_value("/session/S/source?format=json").is_ok());
}

#[test]
fn an_endlessly_nested_answer_is_an_error_not_a_stack_overflow() {
    let _cache = isolated_cache();
    let srv = LoopbackWda::start(|_, _, _| (200, "application/json".into(), "[".repeat(1_000_000).into_bytes()));
    let mut client = WdaClient::new(&srv.url, "", None);
    assert!(crate::json::has_err(&client.get("/source")));
}

#[test]
fn a_deadline_ends_an_answer_that_only_trickles_in() {
    let _cache = isolated_cache();
    let mut client = server(|_, mut s| {
        std::thread::spawn(move || {
            read_some(&mut s);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 60\r\n\r\n");
            for _ in 0..60 {
                if s.write_all(b" ").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
    });
    for method in ["GET", "POST"] {
        let t0 = Instant::now();
        let r = client.req_with_deadline(method, "/x", None, 25.0, Some(crate::clock::now() + 0.5));
        assert!(crate::json::has_err(&r), "{method}: {r}");
        assert!(t0.elapsed().as_secs_f64() < 2.0, "{method} waited {:?}", t0.elapsed());
    }
}

#[test]
fn an_endless_header_line_is_refused() {
    let _cache = isolated_cache();
    let mut client = server(|_, mut s| {
        std::thread::spawn(move || {
            read_some(&mut s);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nX: ");
            let _ = s.write_all(&vec![b'a'; 300_000]);
            std::thread::sleep(Duration::from_secs(3));
        });
    });
    let r = client.req("POST", "/x", None, 2.0, None);
    assert!(crate::json::py_str(&r["error"]).contains("too long"), "{r}");
}

#[test]
fn a_connection_closed_while_idle_does_not_fail_the_next_post() {
    let _cache = isolated_cache();
    // The first connection answers once and closes, as when the runner restarts
    // during a `sleep:`.
    let mut client = server(|_, mut s| {
        read_some(&mut s);
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 14\r\n\r\n{\"value\":null}");
    });
    assert!(!crate::json::has_err(&client.post("/wda/keys", &json!({}))));
    std::thread::sleep(Duration::from_millis(200));
    let r = client.post("/wda/keys", &json!({}));
    assert!(!crate::json::has_err(&r), "{r}");
}

#[test]
fn a_timeout_beyond_the_clock_range_does_not_panic() {
    let _cache = isolated_cache();
    let mock = MockWda::start(MockState::default());
    let mut client = mock.client();
    let deadline = crate::clock::now() + 1e20; // `--timeout 1e20 gone:TEXT`
    let r = client.req_with_deadline("GET", "/wda/locked", None, 1e20, Some(deadline));
    assert_eq!(r["value"], json!(false));
}

#[test]
fn large_answers_count_towards_the_byte_total() {
    let _cache = isolated_cache();
    let srv = LoopbackWda::start(|_, _, _| (200, "application/json".into(), format!("\"{}\"", "a".repeat(400_000)).into_bytes()));
    let mut client = WdaClient::new(&srv.url, "", None);
    client.get("/source");
    assert_eq!(client.stats.bytes_in, 400_002);
}

#[test]
fn a_hung_tesseract_process_is_stopped() {
    let dir = TempDir::new("tt-hang-ocr-");
    let path = format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap_or_default());
    let fake = |body: &str| {
        let p = dir.path().join("tesseract");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let _env = set_env(&[("PATH", Some(path.as_str()))]);
    let run = || crate::ocr::tesseract_tsv_binary_within(&[255; 64], 8, 8, 11, false, 1.0);
    for hang in ["exec sleep 6", "echo out; sleep 6 &"] {
        fake(hang);
        let t0 = Instant::now();
        let r = run();
        assert!(t0.elapsed().as_secs_f64() < 4.0, "{hang}: waited {:?}", t0.elapsed());
        assert!(r.unwrap_err().to_string().contains("timed out"), "{hang}");
    }
    fake("cat >/dev/null; echo tsv");
    assert_eq!(run().unwrap(), "tsv\n");
    fake("exit 3");
    assert!(matches!(run(), Err(crate::error::Error::Subprocess { code: 3, .. })));
}

#[test]
fn a_failed_screen_size_read_is_not_replaced_by_another_phones_size() {
    let _cache = isolated_cache();
    let mock = MockWda::start(MockState { screen_pt: Seq::one((390, 844)), ..Default::default() });
    let mut failures = 1;
    mock.set_custom_handler(move |_, _, p, _| {
        if p.ends_with("/window/size") && failures > 0 {
            failures -= 1;
            return Some(json!({"error": 500, "body": "busy"}));
        }
        None
    });
    let mut client = mock.client();
    let mut reader = ScreenReader::new(1.0, None, 11, false);
    let first = reader.pt_size(&mut client, false, None);
    assert!(first.is_err(), "taps would be scaled to {first:?}");
    assert_eq!(reader.pt_size(&mut client, false, None).unwrap(), (390, 844));
}

#[test]
fn a_rotation_during_a_flow_updates_the_screen_size() {
    let _cache = isolated_cache();
    let shot = |size| Some(Seq::one(b64_image(&solid_img(200, size), "JPEG", 85)));
    let sizes = |m: &MockWda| m.paths().iter().filter(|p| p.ends_with("/window/size")).count();
    let mock = MockWda::start(MockState { screenshot_b64: shot((430, 932)), ..Default::default() });
    let mut client = mock.client();
    let mut reader = ScreenReader::new(1.0, None, 11, false);
    assert_eq!(reader.grab(&mut client, 0, None, None, None).unwrap().size(), (430, 932));
    {
        let mut st = mock.state();
        st.screen_pt = Seq::one((932, 430));
        st.screenshot_b64 = shot((932, 430));
    }
    assert_eq!(reader.grab(&mut client, 0, None, None, None).unwrap().size(), (932, 430));
    assert_eq!(sizes(&mock), 2);
    // An image whose shape never matches the reported size asks once, not every frame.
    mock.state().screenshot_b64 = shot((500, 500));
    for _ in 0..3 {
        assert_eq!(reader.grab(&mut client, 0, None, None, None).unwrap().size(), (932, 430));
    }
    assert_eq!(sizes(&mock), 3);
}
