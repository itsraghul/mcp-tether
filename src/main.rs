use std::process::ExitCode;
use sweepup_mcp::cli::{self, Command};
use sweepup_mcp::{brand, log, supervise};

fn main() -> ExitCode {
    match cli::parse(std::env::args_os().skip(1)) {
        Ok(Command::Help) => println!("{}", brand::USAGE),
        Ok(Command::Version) => println!("{}", brand::VERSION),
        Ok(Command::Run { grace, server }) => {
            return match supervise::run(&server, grace) {
                Ok(code) => ExitCode::from(code),
                Err(message) => {
                    log::say(&message);
                    ExitCode::from(1)
                }
            };
        }
        Err(message) => {
            eprintln!("{}: {message}\n\n{}", brand::NAME, brand::USAGE);
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}
