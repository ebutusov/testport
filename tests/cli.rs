//! End-to-end tests: run the real `testport` binary against local servers.
//!
//! Files in `tests/` are *integration tests*: each one is compiled as a
//! separate crate that can only see the program from the outside, exactly like
//! a user would. Cargo builds the binary first and tells us where it is through
//! the `CARGO_BIN_EXE_<name>` environment variable.
//!
//! Every server binds to port 0 ("any free port"), so tests never collide with
//! real services or with each other when cargo runs them in parallel.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Runs testport with the given arguments and waits for it to finish.
fn testport(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_testport"))
        .args(args)
        .stdin(Stdio::null()) // never wait for keyboard input in tests
        .output()
        .expect("failed to run testport")
}

/// Runs testport, feeding `input` to its stdin.
fn testport_with_input(args: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_testport"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start testport");
    // `take()` moves stdin out of the child; dropping it at the end of the
    // statement closes the pipe, which the program sees as EOF.
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().expect("testport did not finish")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Starts a TCP server that runs `handler` for every connection. Returns the port.
///
/// Each connection gets its own thread, so latency probes (which connect and
/// immediately hang up) never block the real session. `Clone` gives every one
/// of those threads its own copy of the handler.
fn serve(handler: impl Fn(TcpStream) + Clone + Send + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let handler = handler.clone();
            thread::spawn(move || handler(stream));
        }
    });
    port
}

/// A tiny line-based server: sends a greeting, answers each line with
/// "ECHO <line>", and says "bye" and closes on "quit". Returns the port.
fn tcp_server() -> u16 {
    serve(|stream| {
        let mut writer = stream.try_clone().unwrap();
        let _ = writer.write_all(b"220 test server\r\n");
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { break };
            if line == "quit" {
                let _ = writer.write_all(b"bye\r\n");
                break;
            }
            let _ = writer.write_all(format!("ECHO {line}\r\n").as_bytes());
        }
        // Dropping `writer` closes the connection.
    })
}

/// A silent server that records what it receives, one item per `read()`.
fn recording_server() -> (u16, mpsc::Receiver<Vec<u8>>) {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut stream| {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = stream.read(&mut buf) {
            let _ = tx.send(buf[..n].to_vec());
        }
    });
    (port, rx)
}

/// A port that nothing listens on: bind to a free port, then release it.
fn closed_tcp_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

// ---------------------------------------------------------------- TCP

#[test]
fn tcp_open_port_reports_latency() {
    let port = tcp_server().to_string();
    let out = testport(&["127.0.0.1", "-p", &port, "-c", "3", "-w", "1000"]);
    let text = stdout(&out);

    assert!(
        out.status.success(),
        "stdout:\n{text}\nstderr:\n{}",
        stderr(&out)
    );
    assert!(
        text.contains(&format!("Trying 127.0.0.1 port {port}...")),
        "{text}"
    );
    assert!(text.contains("Connected in"), "{text}");
    for i in 1..=3 {
        assert!(
            text.contains(&format!("-> {i} ")),
            "missing probe {i}:\n{text}"
        );
    }
    assert!(text.contains("3/3 probes succeeded"), "{text}");
}

#[test]
fn host_colon_port_works_without_dash_p() {
    let port = tcp_server().to_string();
    let target = format!("127.0.0.1:{port}");
    let out = testport(&[&target, "-c", "1", "-w", "1000"]);
    let text = stdout(&out);

    assert!(out.status.success(), "{text}\nstderr:\n{}", stderr(&out));
    assert!(
        text.contains(&format!("Trying 127.0.0.1 port {port}...")),
        "{text}"
    );
    assert!(text.contains("1/1 probes succeeded"), "{text}");
}

#[test]
fn port_given_twice_exits_with_code_2() {
    let out = testport(&["127.0.0.1:80", "-p", "80"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("given twice"), "{}", stderr(&out));
}

#[test]
fn tcp_banner_is_printed_with_dash_b() {
    let port = tcp_server().to_string();
    let out = testport(&["127.0.0.1", "-p", &port, "-b", "-c", "1", "-w", "1000"]);
    let text = stdout(&out);

    assert!(out.status.success(), "{text}");
    assert!(text.contains("Banner:\n220 test server"), "{text}");
}

#[test]
fn banner_sent_in_pieces_is_printed_completely() {
    let port = serve(|mut stream| {
        let _ = stream.write_all(b"220-first\r\n");
        thread::sleep(Duration::from_millis(50));
        let _ = stream.write_all(b"220 second\r\n");
        // Stay connected, so only the silence can end the banner.
        let _ = stream.read(&mut [0u8; 1]);
    });
    let target = format!("127.0.0.1:{port}");
    let out = testport(&[&target, "-b", "-c", "1"]);
    let text = stdout(&out);

    assert!(out.status.success(), "{text}");
    assert!(text.contains("Banner:\n220-first\r\n220 second"), "{text}");
}

#[test]
fn tcp_closed_port_fails_with_refused() {
    let port = closed_tcp_port().to_string();
    // Default timeout on purpose: on Windows a refused connection is only
    // reported after ~2 s of retries, so a shorter timeout would see a timeout.
    let out = testport(&["127.0.0.1", "-p", &port]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("connection refused"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn telnet_mode_sends_input_and_prints_responses() {
    let port = tcp_server().to_string();
    let out = testport_with_input(
        &[
            "127.0.0.1",
            "-p",
            &port,
            "--telnet",
            "-c",
            "1",
            "-w",
            "1000",
        ],
        b"hello\nquit\n",
    );
    let text = stdout(&out);

    assert!(out.status.success(), "{text}");
    assert!(text.contains("220 test server"), "{text}");
    assert!(text.contains("ECHO hello"), "{text}");
    assert!(text.contains("bye"), "{text}");
    assert!(text.contains("Connection closed by remote host."), "{text}");
}

#[test]
fn telnet_mode_sends_bytes_that_are_not_utf8() {
    let (port, received) = recording_server();
    let target = format!("127.0.0.1:{port}");
    let out = testport_with_input(
        &[&target, "--telnet", "-c", "1", "-w", "500"],
        b"caf\xe9\nafter\n", // "café" in Latin-1
    );

    assert!(out.status.success(), "{}", stderr(&out));
    // `recv_timeout` rather than `try_recv`: the server thread may still be
    // handing over the data when testport exits.
    let mut data = Vec::new();
    while let Ok(chunk) = received.recv_timeout(Duration::from_millis(200)) {
        data.extend(chunk);
    }
    assert_eq!(data, b"caf\xe9\r\nafter\r\n");
}

#[test]
fn telnet_mode_sends_each_line_in_one_piece() {
    let (port, received) = recording_server();
    let target = format!("127.0.0.1:{port}");
    testport_with_input(&[&target, "--telnet", "-c", "1", "-w", "500"], b"hello\n");

    let first = received.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(first, b"hello\r\n");
}

#[test]
fn telnet_mode_reports_a_lost_connection_once() {
    // The server hangs up after the first bytes while testport is still
    // sending, so its reading and writing threads both see the failure.
    let port = serve(|mut stream| {
        let _ = stream.read(&mut [0u8; 1]);
    });
    let target = format!("127.0.0.1:{port}");
    let out = testport_with_input(
        &[&target, "--telnet", "-c", "1", "-w", "1000"],
        &b"more\n".repeat(200),
    );

    // Whether this looks like a clean close or a reset depends on the platform
    // and on timing; there must be exactly one message either way.
    let text = stdout(&out) + &stderr(&out);
    let reports = ["Connection closed", "Connection lost", "Failed:"]
        .iter()
        .map(|message| text.matches(message).count())
        .sum::<usize>();
    assert_eq!(reports, 1, "{text}");
}

// ---------------------------------------------------------------- errors

#[test]
fn unknown_host_fails() {
    let out = testport(&["no-such-host.invalid", "-p", "80"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("cannot resolve"), "{}", stderr(&out));
}

#[test]
fn version_shows_author() {
    let out = testport(&["-V"]);
    let text = stdout(&out);
    assert!(out.status.success(), "{text}");
    assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
    assert!(
        text.contains("Eugene Butusov <ebutusov@gmail.com>"),
        "{text}"
    );
}

#[test]
fn invalid_arguments_exit_with_code_2() {
    // clap's convention: usage errors exit with 2, distinct from our 1
    // ("target unreachable"), so scripts can tell the two apart.
    let out = testport(&["127.0.0.1", "-p", "0"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("invalid value"), "{}", stderr(&out));
}
