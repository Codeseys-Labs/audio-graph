use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::crash_handler::{RedactedPanicOp, catch_redacted_panic};
use crate::storage_roots::test_root;

const PANIC_PAYLOAD: &str = "private panic fixture payload";
const CHILD: &str = "AUDIOGRAPH_TEST_SENTRY_RECEIVER";

fn caught_panic(op: RedactedPanicOp) {
    assert!(catch_redacted_panic(op, || panic!("{PANIC_PAYLOAD}")).is_err());
}

// Runs in a separate process because Sentry's hubs and the panic hook are global.
fn exercise_desktop_transport(release_response: &Path) {
    crate::crash_handler::install();
    super::init_if_enabled(false);
    caught_panic(RedactedPanicOp::KeychainRead);
    assert!(super::flush_on_exit());

    super::init_if_enabled(true);
    super::set_analytics_enabled_runtime(true);
    caught_panic(RedactedPanicOp::CredentialBoundary);
    // The receiver holds the HTTP response until the actual exit hook times out.
    assert!(
        !super::flush_on_exit(),
        "flush reported an unacknowledged POST as drained"
    );
    std::fs::write(release_response, []).unwrap();
    assert!(super::flush_on_exit(), "acknowledged POST did not drain");

    super::set_analytics_enabled_runtime(false);
    caught_panic(RedactedPanicOp::KeychainDelete);
    assert!(super::flush_on_exit());
}

fn receive_event(stream: &mut TcpStream, target: &str) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert!(
            reader.read_line(&mut headers).unwrap() > 0,
            "incomplete request"
        );
    }
    assert_eq!(
        headers.lines().next().unwrap(),
        format!("POST {target} HTTP/1.1")
    );
    let header = |name| {
        headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value.trim()))
            .unwrap()
    };
    assert!(header("x-sentry-auth").contains("sentry_key=fixture"));
    let mut body = vec![0; header("content-length").parse().unwrap()];
    reader.read_exact(&mut body).unwrap();
    assert!(!String::from_utf8_lossy(&body).contains(PANIC_PAYLOAD));
    let envelope = sentry::Envelope::from_slice(&body).unwrap();
    let event = envelope.event().expect("crash envelope contains an event");
    assert_eq!(event.level, sentry::Level::Fatal);
    assert_eq!(event.tags["category"], "panic");
    assert_eq!(event.tags["event.name"], "credential.boundary");
}

fn check_transport(proxied: bool) {
    if let Some(marker) = std::env::var_os(CHILD) {
        let marker = Path::new(&marker);
        test_root::assert_owned(marker.parent().unwrap());
        exercise_desktop_transport(marker);
        return;
    }
    let receiver = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    receiver.set_nonblocking(true).unwrap();
    let address = receiver.local_addr().unwrap();
    let root = test_root::process_root().join(format!("sentry-{}", uuid::Uuid::new_v4()));
    let release_response = root.join("release-response");
    let mut command = test_root::child_command(&root);
    for var in ["http_proxy", "https_proxy", "all_proxy", "no_proxy"] {
        command.env_remove(var).env_remove(var.to_uppercase());
    }
    let host = if proxied {
        command.env("HTTP_PROXY", format!("http://{address}"));
        "127.0.0.1:1".to_owned()
    } else {
        command.env("NO_PROXY", "*");
        address.to_string()
    };
    let mut child = command
        .args([
            "--exact",
            std::thread::current().name().unwrap(),
            "--nocapture",
        ])
        .env("SENTRY_DSN", format!("http://fixture@{host}/42"))
        .env(crate::user_data::DATA_DIR_ENV, &root)
        .env(CHILD, &release_response)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut count = 0;
    let target = if proxied {
        format!("http://{host}/api/42/envelope/")
    } else {
        "/api/42/envelope/".to_owned()
    };
    loop {
        match receiver.accept() {
            Ok((mut stream, _)) => {
                // Winsock can inherit the listener's nonblocking mode on accept.
                stream.set_nonblocking(false).unwrap();
                count += 1;
                receive_event(&mut stream, &target);
                while !release_response.exists() && child.try_wait().unwrap().is_none() {
                    assert!(Instant::now() < deadline, "exit flush did not return");
                    std::thread::sleep(Duration::from_millis(5));
                }
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .unwrap();
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                assert!(Instant::now() < deadline, "fixture child did not exit");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("loopback receiver failed: {e}"),
        }
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(count, 1, "only the enabled panic should be sent");
}

#[test]
fn crash_delivery_exit_flush_and_opt_out() {
    check_transport(false);
}

#[test]
fn crash_delivery_through_http_proxy() {
    check_transport(true);
}
