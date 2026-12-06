//! Command-line interface definition.
//!
//! We use `clap` with its *derive* API: you describe the arguments as a plain
//! struct, and clap generates the parser, validation, `-h/--help` and
//! `--version` for you. This is the idiomatic way to build CLIs in Rust —
//! hand-rolled `std::env::args()` parsing quickly becomes a bug farm.

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, value_parser};
use std::ffi::OsString;
use std::time::Duration;

/// Text printed by `-V/--version`: the version plus the author.
///
/// Cargo passes metadata from `Cargo.toml` to the compiler as environment
/// variables (`CARGO_PKG_VERSION`, `CARGO_PKG_AUTHORS`...). `env!` reads them
/// at *compile time* and `concat!` joins them into one `&'static str`, so the
/// values live in `Cargo.toml` only and can never drift out of sync.
const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " ", env!("CARGO_PKG_AUTHORS"));

/// Test TCP connectivity to a port: connect time, latency, banner,
/// and an interactive telnet-like mode.
#[derive(Parser, Debug)]
#[command(name = "testport", version = VERSION, about)]
pub struct Args {
    /// Host name or IP address to test, optionally with the port:
    /// example.com:80, 10.0.0.1:22, [::1]:8080
    // After `Args::try_parse_args_from` this holds the bare host only: the
    // ":port" part (and IPv6 brackets) are stripped off.
    #[arg(value_name = "HOST[:PORT]")]
    pub host: String,

    /// Port number to connect to (1-65535), if HOST does not include it
    // `u16` already limits the value to 0..=65535; `.range(1..)` also rejects
    // port 0, which is not a valid destination port.
    #[arg(short = 'p', long = "port", value_name = "PORT",
          value_parser = value_parser!(u16).range(1..))]
    port_flag: Option<u16>,

    /// The port to test, taken from HOST:PORT or from -p.
    // `skip` means "not a command-line argument": clap fills it with
    // `Default::default()` (0), and `resolve_port` sets the real value. This
    // way the rest of the program just reads `args.port` and never has to care
    // which of the two spellings the user chose.
    #[arg(skip)]
    pub port: u16,

    /// Print the banner (first data) sent by the remote service
    // A plain `bool` flag, NOT an option taking a value. If `-b` took a value,
    // `-b host.com -p 25` would swallow `host.com` as that value.
    #[arg(short = 'b', long)]
    pub banner: bool,

    /// Stay connected after the test and forward stdin to the remote host
    /// (a raw session: no telnet option negotiation is performed)
    #[arg(long)]
    pub telnet: bool,

    /// Number of latency probes to send
    #[arg(short = 'c', long, default_value_t = 4, value_parser = value_parser!(u32).range(1..))]
    pub count: u32,

    /// Timeout for connecting / waiting for a reply, in milliseconds
    // A zero timeout must be rejected: `TcpStream::connect_timeout` and
    // `set_read_timeout` both return an error for `Duration::ZERO`.
    // Why 3 s and not less: on Windows, when a connection attempt is refused
    // (RST), the OS silently retries for ~2 s before reporting "refused". A
    // shorter timeout would make closed ports look like filtered ones.
    #[arg(short = 'w', long = "timeout", default_value_t = 3000,
          value_parser = value_parser!(u64).range(1..))]
    pub timeout_ms: u64,
}

impl Args {
    /// Parses the process arguments; on any error prints a message and exits.
    ///
    /// Use this instead of clap's `Args::parse()`, which would skip the
    /// HOST:PORT handling below.
    pub fn parse_args() -> Self {
        // `e.exit()` prints the error with the usage line and exits with 2
        // (or prints help/version and exits with 0), exactly like `parse()`.
        Self::try_parse_args_from(std::env::args_os()).unwrap_or_else(|e| e.exit())
    }

    /// The testable version of `parse_args`: takes the arguments explicitly
    /// (first item = program name) and returns errors instead of exiting.
    pub fn try_parse_args_from<I, T>(itr: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let mut args = Self::try_parse_from(itr)?;
        args.resolve_port()?;
        Ok(args)
    }

    /// Splits "host:port" and checks that the port was given exactly once.
    ///
    /// clap can't express "either inside HOST or as -p" declaratively, so we
    /// check it after parsing. Errors built with `Args::command().error()`
    /// look and behave like clap's own: same format, usage line, exit code 2.
    fn resolve_port(&mut self) -> Result<(), clap::Error> {
        let (host, inline_port) = split_host_port(&self.host)
            .map_err(|msg| Self::command().error(ErrorKind::ValueValidation, msg))?;
        self.port = match (inline_port, self.port_flag) {
            // An or-pattern: both arms bind `p`, so they can share one body.
            (Some(p), None) | (None, Some(p)) => p,
            (Some(_), Some(_)) => {
                return Err(Self::command().error(
                    ErrorKind::ArgumentConflict,
                    format!("the port is given twice: in '{}' and with -p", self.host),
                ));
            }
            (None, None) => {
                return Err(Self::command().error(
                    ErrorKind::MissingRequiredArgument,
                    "no port given: use HOST:PORT or -p PORT",
                ));
            }
        };
        self.host = host;
        Ok(())
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }
}

/// Splits "host:port" into its parts; the port is `None` if there is none.
///
/// IPv6 trap: addresses such as `::1` are full of colons, so "split at the
/// last colon" would turn `::1` into host `:` and port 1. We follow the URL
/// convention instead: an IPv6 address with a port is written in brackets,
/// `[::1]:80`, and text with more than one colon (and no brackets) is taken
/// as a bare IPv6 address without a port.
fn split_host_port(s: &str) -> Result<(String, Option<u16>), String> {
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .ok_or_else(|| format!("missing ']' in '{s}'"))?;
        match after.strip_prefix(':') {
            Some(port) => (host, Some(port)),
            None if after.is_empty() => (host, None),
            None => return Err(format!("unexpected text after ']' in '{s}'")),
        }
    } else {
        match s.split_once(':') {
            Some((host, port)) if !port.contains(':') => (host, Some(port)),
            _ => (s, None),
        }
    };
    if host.is_empty() {
        return Err(format!("missing host name in '{s}'"));
    }
    // `Option<Result<..>>` -> `Result<Option<..>>` with `transpose`, so `?`
    // can propagate a bad port while "no port" stays a plain `None`.
    let port = port
        .map(|p| match p.parse::<u16>() {
            Ok(n) if n != 0 => Ok(n),
            _ => Err(format!("invalid port '{p}' in '{s}' (expected 1-65535)")),
        })
        .transpose()?;
    Ok((host.to_string(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_args_from(std::iter::once("testport").chain(args.iter().copied()))
    }

    #[test]
    fn clap_definition_is_valid() {
        // Catches mistakes in the derive attributes (duplicate short flags,
        // bad group members...) that clap would otherwise report only at runtime.
        Args::command().debug_assert();
    }

    #[test]
    fn parses_host_and_port_with_sensible_defaults() {
        let args = parse(&["host.com", "-p", "80"]).unwrap();
        assert_eq!(args.host, "host.com");
        assert_eq!(args.port, 80);
        assert_eq!(args.count, 4);
        assert_eq!(args.timeout(), Duration::from_millis(3000));
        assert!(!args.banner && !args.telnet);
    }

    #[test]
    fn accepts_port_inside_host() {
        for (input, host, port) in [
            ("google.com:80", "google.com", 80),
            ("10.0.0.1:22", "10.0.0.1", 22),
            ("[::1]:8080", "::1", 8080),
        ] {
            let args = parse(&[input]).unwrap();
            assert_eq!((args.host.as_str(), args.port), (host, port), "{input}");
        }
    }

    #[test]
    fn ipv6_without_port_needs_dash_p() {
        // A bare IPv6 address is never split at a colon.
        for input in ["::1", "[::1]", "fe80::1"] {
            let args = parse(&[input, "-p", "53"]).unwrap();
            assert_eq!(args.port, 53, "{input}");
            assert!(!args.host.contains(['[', ']']), "{input}");
        }
        assert!(parse(&["::1"]).is_err());
    }

    #[test]
    fn port_must_be_given_exactly_once() {
        use clap::error::ErrorKind::*;
        let kind = |a: &[&str]| parse(a).unwrap_err().kind();
        assert_eq!(kind(&["h:80", "-p", "80"]), ArgumentConflict);
        assert_eq!(kind(&["h"]), MissingRequiredArgument);
    }

    #[test]
    fn parses_all_flags() {
        let args = parse(&["-b", "--telnet", "-c", "10", "-w", "500", "h", "-p", "22"]).unwrap();
        assert!(args.banner && args.telnet);
        assert_eq!(args.count, 10);
        assert_eq!(args.timeout(), Duration::from_millis(500));
    }

    #[test]
    fn rejects_invalid_values() {
        // Each case must fail; `{case:?}` in the message shows which one didn't.
        for case in [
            &["h", "-p", "0"][..], // port 0
            &["h", "-p", "65536"], // port out of u16 range
            &["h", "-p", "http"],  // not a number
            &["h", "-p", "80", "-c", "0"],
            &["h", "-p", "80", "-w", "0"],
            &["h"],        // missing port
            &["-p", "80"], // missing host
            &["h:0"],
            &["h:http"],
            &["h:"],
            &[":80"],
            &["[::1"],
            &["[::1]80"],
            &["[]:80"],
            &["-u", "h", "-p", "53"], // UDP support was removed
        ] {
            assert!(parse(case).is_err(), "expected error for {case:?}");
        }
    }

    #[test]
    fn help_is_available_via_dash_h() {
        let err = parse(&["-h"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }
}
