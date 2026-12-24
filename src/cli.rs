//! Command-line parsing.

use std::ffi::OsString;
use std::time::Duration;

/// Long enough for a server that shuts down cleanly, short enough not to pile up processes
/// when a client restarts its servers.
pub const DEFAULT_GRACE: Duration = Duration::from_secs(3);

#[derive(Debug, PartialEq)]
pub enum Command {
    Help,
    Version,
    Run {
        grace: Duration,
        /// The server command and its arguments. Never empty.
        server: Vec<OsString>,
    },
}

pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut args = args.into_iter();
    let mut grace = DEFAULT_GRACE;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--") => {
                let server: Vec<OsString> = args.collect();
                if server.is_empty() {
                    return Err("no server command after '--'".into());
                }
                return Ok(Command::Run { grace, server });
            }
            Some("--grace") => {
                let value = args.next().ok_or("--grace needs a time, such as 3s")?;
                grace = duration(&value.to_string_lossy())?;
            }
            Some(a) if a.starts_with("--grace=") => grace = duration(&a["--grace=".len()..])?,
            Some("--help" | "-h") => return Ok(Command::Help),
            Some("--version" | "-V") => return Ok(Command::Version),
            // `--` is required, so an option meant for the server is never taken for ours.
            _ => {
                return Err(format!(
                    "unexpected '{}'; put '--' before the server command",
                    arg.to_string_lossy()
                ));
            }
        }
    }
    Err("no server command; put it after '--'".into())
}

/// `3s`, `1.5s`, `500ms`, or a bare number of seconds. At most an hour.
fn duration(text: &str) -> Result<Duration, String> {
    let (number, unit) = if let Some(n) = text.strip_suffix("ms") {
        (n, 0.001)
    } else {
        (text.strip_suffix('s').unwrap_or(text), 1.0)
    };
    number
        .parse::<f64>()
        .ok()
        .map(|n| n * unit)
        .filter(|s| (0.0..=3600.0).contains(s))
        .map(Duration::from_secs_f64)
        .ok_or_else(|| format!("'{text}' is not a time such as 3s or 500ms"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(OsString::from))
    }

    fn run(ms: u64, server: &[&str]) -> Result<Command, String> {
        Ok(Command::Run {
            grace: Duration::from_millis(ms),
            server: server.iter().map(OsString::from).collect(),
        })
    }

    #[test]
    fn everything_after_the_separator_belongs_to_the_server() {
        assert_eq!(p(&["--", "npx", "x"]), run(3000, &["npx", "x"]));
        assert_eq!(
            p(&["--grace", "500ms", "--", "a", "--grace", "--", "--help"]),
            run(500, &["a", "--grace", "--", "--help"])
        );
    }

    #[test]
    fn grace_formats() {
        for (text, ms) in [
            ("3s", 3000),
            ("1.5s", 1500),
            ("250ms", 250),
            ("2", 2000),
            ("0s", 0),
        ] {
            assert_eq!(p(&["--grace", text, "--", "a"]), run(ms, &["a"]));
            assert_eq!(p(&[&format!("--grace={text}"), "--", "a"]), run(ms, &["a"]));
        }
        for bad in ["", "s", "-1s", "3m", "NaN", "inf", "4000s"] {
            assert!(p(&["--grace", bad, "--", "a"]).is_err(), "{bad}");
        }
    }

    #[test]
    fn mistakes_are_errors() {
        for bad in [
            &[][..],
            &["--"],
            &["npx", "x"],
            &["--grace"],
            &["--frob", "--", "a"],
        ] {
            assert!(p(bad).is_err(), "{bad:?}");
        }
    }
}
