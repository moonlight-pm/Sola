//! The opener's command line, as `open`, `xdg-open`, and `x-www-browser`.
//!
//! `open { file | URL }…` opens one or more files or URLs with the handler
//! Sola keeps for each type or scheme ([`crate::open`]). `xdg-open { file | URL }`
//! takes one target as xdg-utils specifies. Exit status as xdg-open's:
//! 0 opened, 1 usage, 2 no such file, 3 nothing opens it, 4 the handler failed.

use std::process::ExitCode;

const XDG_USAGE: &str = "usage: xdg-open { file | URL }";
const OPEN_USAGE: &str = "usage: open { file | URL }…";

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Help,
    Version,
    Open(Vec<String>),
    Usage(Option<String>),
}

/// Entrypoint for `xdg-open` and `x-www-browser` (single target).
pub fn run() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_single(&args) {
        Action::Help => {
            println!("{XDG_USAGE}\n\nOpens a file or a URL with the app Sola keeps for its type or scheme.");
            ExitCode::SUCCESS
        }
        Action::Version => {
            println!("xdg-open (Sola) {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Action::Open(targets) => open_all("xdg-open", &targets),
        Action::Usage(_) => {
            eprintln!("{XDG_USAGE}");
            ExitCode::from(1)
        }
    }
}

/// Entrypoint for `open` (one or more files or URLs).
pub fn run_open() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_open(&args) {
        Action::Help => {
            println!("{OPEN_USAGE}\n\nOpens files or URLs with the app Sola keeps for each type or scheme.");
            ExitCode::SUCCESS
        }
        Action::Version => {
            println!("open (Sola) {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Action::Open(targets) => open_all("open", &targets),
        Action::Usage(msg) => {
            if let Some(msg) = msg {
                eprintln!("open: {msg}");
            }
            eprintln!("{OPEN_USAGE}");
            ExitCode::from(1)
        }
    }
}

fn open_all(program: &str, targets: &[String]) -> ExitCode {
    sola_core::log::init_quiet(program);
    let mut exit: Option<u8> = None;
    for target in targets {
        if let Err(e) = crate::open(target) {
            tracing::warn!(%program, %target, error = %e, "open failed");
            eprintln!("{program}: {e}");
            exit.get_or_insert(e.exit_code() as u8);
        }
    }
    exit.map(ExitCode::from).unwrap_or(ExitCode::SUCCESS)
}

fn parse_single(args: &[String]) -> Action {
    match args {
        [flag] if flag == "--help" || flag == "--manual" => Action::Help,
        [flag] if flag == "--version" => Action::Version,
        [target] if !target.starts_with("--") => Action::Open(vec![target.clone()]),
        _ => Action::Usage(None),
    }
}

fn parse_open(args: &[String]) -> Action {
    let mut targets = Vec::new();
    let mut literal = false;
    for arg in args {
        if !literal {
            match arg.as_str() {
                "-h" | "--help" | "--manual" => return Action::Help,
                "--version" => return Action::Version,
                "--" => {
                    literal = true;
                    continue;
                }
                flag if flag.starts_with('-') => {
                    return Action::Usage(Some(format!("unknown option: {flag}")));
                }
                _ => {}
            }
        }
        targets.push(arg.clone());
    }
    if targets.is_empty() {
        Action::Usage(None)
    } else {
        Action::Open(targets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_string()).collect()
    }

    #[test]
    fn open_parses_single_and_multiple_targets() {
        assert_eq!(parse_open(&s(&["report.pdf"])), Action::Open(s(&["report.pdf"])));
        assert_eq!(
            parse_open(&s(&["a.pdf", "b.png", "https://example.com"])),
            Action::Open(s(&["a.pdf", "b.png", "https://example.com"]))
        );
    }

    #[test]
    fn open_handles_flags_and_double_dash() {
        assert_eq!(parse_open(&s(&["-h"])), Action::Help);
        assert_eq!(parse_open(&s(&["--help"])), Action::Help);
        assert_eq!(parse_open(&s(&["--version"])), Action::Version);
        assert_eq!(parse_open(&s(&["--", "-weird.pdf"])), Action::Open(s(&["-weird.pdf"])));
        assert_eq!(parse_open(&s(&["--", "--help"])), Action::Open(s(&["--help"])));
        assert_eq!(parse_open(&s(&[])), Action::Usage(None));
        assert_eq!(parse_open(&s(&["--"])), Action::Usage(None));
        assert_eq!(
            parse_open(&s(&["-a", "browser", "a.pdf"])),
            Action::Usage(Some("unknown option: -a".into()))
        );
    }

    #[test]
    fn xdg_open_stays_single_target() {
        assert_eq!(parse_single(&s(&["report.pdf"])), Action::Open(s(&["report.pdf"])));
        assert_eq!(parse_single(&s(&["a.pdf", "b.pdf"])), Action::Usage(None));
        assert_eq!(parse_single(&s(&["--help"])), Action::Help);
        assert_eq!(parse_single(&s(&["--manual"])), Action::Help);
        assert_eq!(parse_single(&s(&["--version"])), Action::Version);
        assert_eq!(parse_single(&s(&[])), Action::Usage(None));
    }
}
