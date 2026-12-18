// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Eugene Butusov <ebutusov@gmail.com>

//! testport — a small connectivity-testing tool.
//!
//! The program is split into small modules, each with one job:
//! - `cli`: argument definitions (what the user can ask for)
//! - `tcp`: the actual testing (handshake timing, banner, session)
//!
//! This file holds `main` and host name resolution.

mod cli;
mod tcp;

use cli::Args;
use std::error::Error;
use std::net::{SocketAddr, ToSocketAddrs};
use std::process::ExitCode;

/// A convenient alias: "either success, or any kind of error".
///
/// `Box<dyn Error>` lets `?` convert io errors, our own string messages, etc.
/// into one type. For a small binary this is perfectly fine; libraries usually
/// define their own error enums instead so callers can match on them.
pub type AppResult<T> = Result<T, Box<dyn Error>>;

fn main() -> ExitCode {
    // `parse_args()` handles -h/--help and invalid input itself (printing a
    // message and exiting), so after this line we know the arguments are valid.
    let args = Args::parse_args();

    // Keeping the real logic in `run` (which returns a Result) lets us use the
    // `?` operator everywhere and decide the exit code in a single place.
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Failed: {e}");
            // A non-zero exit code matters: connectivity checks are often used
            // in scripts, e.g. `testport db.local -p 5432 && ./deploy.sh`.
            ExitCode::FAILURE
        }
    }
}

fn run(args: &Args) -> AppResult<()> {
    println!("Trying {} port {}...", args.host, args.port);

    // Resolve the host name ONCE, before any timing starts. DNS lookups can
    // take tens of milliseconds; doing it inside the measurement loop would
    // make us measure the DNS server instead of the target.
    let addr = resolve(&args.host, args.port)?;
    if addr.ip().to_string() != args.host {
        println!("Resolved {} to {}", args.host, addr.ip());
    }

    tcp::run(addr, args)
}

/// Turns "host.com" + port into a concrete socket address.
///
/// `ToSocketAddrs` is implemented for `(&str, u16)`; it accepts both host names
/// and literal IPs and may return several addresses (IPv4 and IPv6, or
/// multiple A records).
fn resolve(host: &str, port: u16) -> AppResult<SocketAddr> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve '{host}': {e}"))?
        .collect();

    // Prefer IPv4 when available. On many systems "localhost" resolves to ::1
    // first, while lots of local services only listen on 127.0.0.1.
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.first())
        .copied()
        .ok_or_else(|| format!("no addresses found for '{host}'").into())
}

// Unit tests live in the same file as the code they test, in a module that is
// compiled only for `cargo test` (`#[cfg(test)]`). Being a child module, it
// can access private items such as `resolve` via `super::`.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_accepts_literal_ips() {
        let addr = resolve("127.0.0.1", 8080).unwrap();
        assert_eq!(addr, "127.0.0.1:8080".parse().unwrap());

        let addr = resolve("::1", 53).unwrap();
        assert_eq!(addr, "[::1]:53".parse().unwrap());
    }

    #[test]
    fn resolve_prefers_ipv4_for_localhost() {
        let addr = resolve("localhost", 80).unwrap();
        assert!(addr.is_ipv4(), "expected IPv4, got {addr}");
    }

    #[test]
    fn resolve_reports_unknown_hosts() {
        // `.invalid` is a reserved TLD (RFC 2606) guaranteed never to resolve.
        let err = resolve("no-such-host.invalid", 80).unwrap_err();
        assert!(err.to_string().contains("cannot resolve"), "{err}");
    }
}
