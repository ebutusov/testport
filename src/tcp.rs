//! TCP testing.
//!
//! TCP is connection-oriented: before any data flows, client and server do a
//! three-way handshake (SYN -> SYN/ACK -> ACK). `connect()` returns once that
//! handshake completes, so the time `connect()` takes is roughly one network
//! round trip — a good latency measurement that works on ANY open TCP port,
//! without the service having to understand a single byte we send.

use crate::AppResult;
use crate::cli::Args;
use std::io::{self, BufRead, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};
use std::{process, thread};

/// Pause between probes, so we don't hammer the server with connections.
const PROBE_INTERVAL: Duration = Duration::from_millis(250);

/// Once a banner has started, this much silence means it is complete.
const BANNER_GAP: Duration = Duration::from_millis(300);

pub fn run(addr: SocketAddr, args: &Args) -> AppResult<()> {
    let timeout = args.timeout();

    // First connection: is the port reachable at all?
    // `Instant` is a monotonic clock — always use it (not `SystemTime`) to
    // measure elapsed time, since wall-clock time can jump (NTP, DST...).
    let start = Instant::now();
    let first = connect(addr, timeout)?;
    println!(
        "Connected in {}, measuring times...",
        fmt_ms(start.elapsed())
    );
    // Dropping a `TcpStream` closes the connection. Rust has no explicit
    // `close()` — resources are released when their owner goes out of scope
    // (RAII). `drop()` just makes that happen right now.
    drop(first);

    // Latency probes: each one is a fresh handshake, closed immediately.
    let mut samples = Vec::new();
    for i in 1..=args.count {
        thread::sleep(PROBE_INTERVAL);
        let start = Instant::now();
        match connect(addr, timeout) {
            Ok(_stream) => {
                // `_stream` is dropped at the end of this arm -> connection closed.
                let rtt = start.elapsed();
                println!("-> {i} {}", fmt_ms(rtt));
                samples.push(rtt);
            }
            Err(e) => println!("-> {i} {e}"),
        }
    }
    println!("{}", summary(&samples, args.count));
    if samples.is_empty() {
        return Err("all latency probes failed".into());
    }

    // Banner and telnet mode use one separate, longer-lived "session" connection.
    if args.banner || args.telnet {
        let mut session = connect(addr, timeout)?;
        if args.banner {
            print_banner(&mut session, timeout)?;
        }
        if args.telnet {
            telnet(session, timeout)?;
        }
    }
    Ok(())
}

/// Connects with a timeout and turns common failures into readable messages.
///
/// Plain `TcpStream::connect` uses the OS default timeout, which can be 20+
/// seconds. For a testing tool, a user-controlled timeout is much nicer.
fn connect(addr: SocketAddr, timeout: Duration) -> AppResult<TcpStream> {
    TcpStream::connect_timeout(&addr, timeout).map_err(|e| {
        let msg = match e.kind() {
            // The host answered with RST: it is up, but nothing listens there.
            io::ErrorKind::ConnectionRefused => "connection refused (port closed)".to_string(),
            // No answer at all: host down, or a firewall silently drops packets.
            // (On Windows a refused port can also end up here if the timeout
            // is under ~2 s, because Windows retries refused connections.)
            _ if is_timeout(&e) => format!(
                "timed out after {} (host down or port filtered)",
                fmt_ms(timeout)
            ),
            _ => e.to_string(),
        };
        msg.into()
    })
}

/// Reads whatever the server sends first (SSH, SMTP, FTP... greet the client).
fn print_banner(stream: &mut TcpStream, timeout: Duration) -> io::Result<()> {
    // Without a read timeout, `read()` would block forever on services that
    // wait for the client to speak first (HTTP is the classic example).
    stream.set_read_timeout(Some(timeout))?;

    let mut buf = [0u8; 4096];
    let mut len = match stream.read(&mut buf) {
        // `Ok(0)` is how Rust (and the OS) signals end-of-stream: peer closed.
        Ok(0) => {
            println!("Banner: (connection closed by server without data)");
            return Ok(());
        }
        Ok(n) => n,
        Err(e) if is_timeout(&e) => {
            println!(
                "Banner: (none received within {}; the service may wait for the client to speak first)",
                fmt_ms(timeout)
            );
            return Ok(());
        }
        Err(e) => return Err(e),
    };

    // TCP is a byte stream and does not preserve message boundaries: one
    // `read()` may return only part of a greeting (multi-line SMTP banners are
    // often sent in pieces). Nothing marks the end either, so we keep reading
    // until the server goes quiet. The buffer size and `timeout` limit how
    // long we listen to a server that never stops talking.
    stream.set_read_timeout(Some(timeout.min(BANNER_GAP)))?;
    let start = Instant::now();
    while len < buf.len() && start.elapsed() < timeout {
        match stream.read(&mut buf[len..]) {
            Ok(n) if n > 0 => len += n,
            // Quiet, closed or failed: either way, print what we already have.
            _ => break,
        }
    }

    // Network data is just bytes and may not be valid UTF-8.
    // `from_utf8_lossy` replaces invalid sequences instead of failing.
    let text = String::from_utf8_lossy(&buf[..len]);
    println!("Banner:\n{}", text.trim_end());
    Ok(())
}

/// Interactive session: stdin lines go to the server, server data goes to stdout.
///
/// This is a "raw" session like `telnet host port` is typically used for
/// testing: we do not implement the Telnet protocol's option negotiation (IAC).
fn telnet(stream: TcpStream, timeout: Duration) -> AppResult<()> {
    // Important: the banner read set a timeout. Clear it, otherwise the reader
    // thread would give up the first time the server is quiet for a while.
    stream.set_read_timeout(None)?;

    // We need to read and write at the same time, and both directions block.
    // The simplest solution is two threads. `try_clone()` creates a second
    // handle to the SAME OS socket, so one thread can own the reading half
    // and another the writing half — Rust's ownership rules are satisfied
    // because each thread owns its own `TcpStream` value.
    let mut reader = stream.try_clone()?;
    let mut writer = stream;

    println!(
        "Telnet mode: type lines to send; EOF (Ctrl+D, or Ctrl+Z then Enter on Windows) to quit."
    );

    // `move` transfers ownership of `reader` into the new thread.
    // We never join this thread: it ends the whole process when the server
    // closes the connection (see below).
    thread::spawn(move || {
        let mut stdout = io::stdout();
        let mut buf = [0u8; 4096];
        // `loop` is an expression: `break value` makes it evaluate to `value`,
        // here the exit code (0 = clean close, 1 = error).
        let code = loop {
            match reader.read(&mut buf) {
                Ok(0) => {
                    println!("\nConnection closed by remote host.");
                    break 0;
                }
                Err(e) => {
                    eprintln!("\nConnection lost: {e}");
                    break 1;
                }
                Ok(n) => {
                    // Write raw bytes (no UTF-8 conversion) and flush right
                    // away: stdout is line-buffered, but server output often
                    // doesn't end with a newline (e.g. a "login:" prompt).
                    let _ = stdout.write_all(&buf[..n]);
                    let _ = stdout.flush();
                }
            }
        };
        // The main thread may be blocked waiting for keyboard input, and there
        // is no portable way to interrupt a blocking stdin read. Exiting the
        // process is the pragmatic way to end the session.
        process::exit(code);
    });

    // Read raw bytes: `lines()` would be shorter, but it yields `String`s and
    // fails on input that is not valid UTF-8.
    let mut stdin = io::stdin().lock();
    let mut line = Vec::new();
    loop {
        line.clear(); // `read_until` appends, so reuse the buffer explicitly
        if stdin.read_until(b'\n', &mut line)? == 0 {
            break; // EOF
        }
        use_crlf(&mut line);
        // Send text and line ending in ONE write. With two small writes,
        // Nagle's algorithm may hold back the second until the first is
        // acknowledged, and the peer may delay that ACK by 40-200 ms.
        if let Err(e) = writer.write_all(&line) {
            // The connection is gone, so the reader thread is about to report
            // it and exit. Give it time to do so, otherwise both threads would
            // race to print the same failure. Returning the error is only a
            // fallback in case the reader noticed nothing.
            thread::sleep(timeout);
            return Err(e.into());
        }
    }

    // stdin hit EOF (e.g. input was piped in). Keep the connection open for up
    // to `timeout` so the server's response can arrive; if the server closes
    // first, the reader thread ends the process earlier.
    //
    // Why not `shutdown(Shutdown::Write)` (a TCP "half-close")? In theory it
    // tells the server "I'm done sending, go ahead and answer". In practice
    // many servers and proxies treat it as the client going away and drop the
    // connection without answering, so waiting is more robust.
    thread::sleep(timeout);
    println!("\nNo more input, closing connection.");
    Ok(())
}

/// Makes the line end in "\r\n", the line ending most text protocols (Telnet,
/// HTTP, SMTP, FTP...) expect, whether it ended in "\n", "\r\n" or nothing.
fn use_crlf(line: &mut Vec<u8>) {
    if line.ends_with(b"\n") {
        line.pop();
        if line.ends_with(b"\r") {
            line.pop();
        }
    }
    line.extend_from_slice(b"\r\n");
}

/// Did this I/O error happen because a read timeout expired?
///
/// Portability trap: when a socket read timeout expires, Windows reports
/// `ErrorKind::TimedOut`, while Linux/macOS report `ErrorKind::WouldBlock`.
/// Checking only one of them makes the program break on the other platform.
fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    )
}

/// Formats a duration as milliseconds with one decimal, e.g. "10.3ms".
fn fmt_ms(d: Duration) -> String {
    format!("{:.1}ms", d.as_secs_f64() * 1000.0)
}

/// Builds the final line with average / min / max latency.
///
/// Keeping the *formatting* separate from the *printing* is a small habit that
/// pays off: a function returning a `String` is trivial to unit-test, while
/// testing what was written to stdout is awkward.
fn summary(samples: &[Duration], attempts: u32) -> String {
    // Pattern matching on `min()`/`max()` avoids `unwrap()`: an empty slice
    // gives `None`, and we simply have nothing to summarize.
    let (Some(min), Some(max)) = (samples.iter().min(), samples.iter().max()) else {
        return format!("Done, no successful probes out of {attempts}.");
    };
    let total: Duration = samples.iter().sum();
    let avg = total / samples.len() as u32;
    format!(
        "Done, avg latency is {} (min {}, max {}, {}/{} probes succeeded)",
        fmt_ms(avg),
        fmt_ms(*min),
        fmt_ms(*max),
        samples.len(),
        attempts
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_ms_uses_one_decimal() {
        assert_eq!(fmt_ms(Duration::from_micros(10_250)), "10.2ms");
        assert_eq!(fmt_ms(Duration::ZERO), "0.0ms");
        assert_eq!(fmt_ms(Duration::from_secs(2)), "2000.0ms");
    }

    #[test]
    fn summary_reports_avg_min_max() {
        let samples = [10, 20, 30].map(Duration::from_millis);
        assert_eq!(
            summary(&samples, 4),
            "Done, avg latency is 20.0ms (min 10.0ms, max 30.0ms, 3/4 probes succeeded)"
        );
    }

    #[test]
    fn summary_handles_no_samples() {
        assert_eq!(summary(&[], 4), "Done, no successful probes out of 4.");
    }

    #[test]
    fn timeout_detection_covers_both_platform_variants() {
        use io::ErrorKind::*;
        assert!(is_timeout(&io::Error::from(TimedOut))); // Windows
        assert!(is_timeout(&io::Error::from(WouldBlock))); // Linux/macOS
        assert!(!is_timeout(&io::Error::from(ConnectionRefused)));
    }

    #[test]
    fn use_crlf_normalizes_line_endings() {
        for (input, expected) in [
            (&b"hi\n"[..], &b"hi\r\n"[..]),
            (b"hi\r\n", b"hi\r\n"),
            (b"hi", b"hi\r\n"), // last line of input without a newline
            (b"\n", b"\r\n"),
            (b"caf\xe9\n", b"caf\xe9\r\n"), // Latin-1, not valid UTF-8
        ] {
            let mut line = input.to_vec();
            use_crlf(&mut line);
            assert_eq!(line, expected, "{input:?}");
        }
    }
}
