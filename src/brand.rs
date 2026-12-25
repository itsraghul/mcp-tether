//! Every string that contains the tool's name. It is a working name; to change it, edit this
//! file and `Cargo.toml`.

pub const NAME: &str = "mcp-tether";

pub const VERSION: &str = concat!("mcp-tether ", env!("CARGO_PKG_VERSION"));

/// Set for the server, and inherited by what it starts.
pub const MARK_VAR: &str = "MCP_TETHER_SERVER";

pub const USAGE: &str = "\
mcp-tether: runs an MCP stdio server and leaves no processes behind

usage:
  mcp-tether [--grace TIME] -- SERVER [ARGS...]
      Run SERVER with this process's stdin and stdout. When the client goes away, or the
      server exits, stop everything the server started.
  mcp-tether --version | --help

options:
  --grace TIME   How long the server may take to exit by itself after the client has gone,
                 before it gets SIGTERM. For example 3s, 500ms or 0s. Default: 3s.

The exit code is the server's own, or 128 plus the signal number if a signal ended it.
127 means the server command was not found, 126 that it could not be run, 2 wrong usage.";
