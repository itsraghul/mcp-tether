//! Messages to the person, on stderr only: stdout belongs to the protocol.

use crate::{brand, platform};

/// A pipe takes this much in one piece when it reports room at all.
const LIMIT: usize = 512;

/// Prints one line, or drops it. A client that has stopped reading the server's stderr must not
/// be able to block the cleanup, so this never waits and never fails.
pub fn say(message: &str) {
    let mut line = format!("{}: {message}", brand::NAME);
    if line.len() >= LIMIT {
        let mut end = LIMIT - 4;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
        line.push_str("...");
    }
    line.push('\n');
    platform::write_stderr_if_ready(line.as_bytes());
}
