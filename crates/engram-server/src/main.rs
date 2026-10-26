//! `engram-server` command line (design §7.1).
//!
//! Parsed strictly, like `engramd`: `serve`, `migrate` and `check-config` each take an
//! optional `--config PATH` (default `/etc/engram/server.toml`) and nothing else;
//! `--version` and `--help` stand alone; anything else exits 2 without reading a file or
//! touching the database. `install` takes the server installer's own flags
//! (`engram-server install --help`, design §10.3).

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use engram_server::config::{self, DEFAULT_PATH};

const USAGE: &str = "usage: engram-server <command>

commands:
  serve        [--config PATH]   run the server (default config /etc/engram/server.toml)
  migrate      [--config PATH]   apply database migrations and exit
  check-config [--config PATH]   validate the configuration and exit
  install      [flags]           set up the server on this Linux host, as root (install --help)
  --version                      print the version and the build features
  --help                         print this help";

#[derive(Debug, PartialEq, Eq)]
enum Cmd {
    Serve(PathBuf),
    Migrate(PathBuf),
    CheckConfig(PathBuf),
    Install(Vec<String>),
    Version,
    Help,
}

fn parse(args: &[String]) -> Result<Cmd, String> {
    let config_arg = |rest: &[String]| -> Result<PathBuf, String> {
        match rest {
            [] => Ok(PathBuf::from(DEFAULT_PATH)),
            [flag, path] if flag == "--config" && !path.is_empty() => Ok(PathBuf::from(path)),
            _ => Err("expected only --config PATH".to_owned()),
        }
    };
    match args {
        [v] if v == "--version" => Ok(Cmd::Version),
        [h] if h == "--help" => Ok(Cmd::Help),
        [c, rest @ ..] if c == "serve" => config_arg(rest).map(Cmd::Serve),
        [c, rest @ ..] if c == "migrate" => config_arg(rest).map(Cmd::Migrate),
        [c, rest @ ..] if c == "check-config" => config_arg(rest).map(Cmd::CheckConfig),
        [c, rest @ ..] if c == "install" => Ok(Cmd::Install(rest.to_vec())),
        [] => Err("no command given".to_owned()),
        [c, ..] => Err(format!("unknown command {c:?}")),
    }
}

fn load(path: &std::path::Path) -> Result<config::Config, ExitCode> {
    config::load(path).map_err(|e| {
        eprintln!("engram-server: {e}");
        ExitCode::from(1)
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = match parse(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("engram-server: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match cmd {
        Cmd::Version => {
            println!("{}", engram_server::version_text());
            ExitCode::SUCCESS
        }
        Cmd::Help => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Cmd::Install(rest) => engram_server::install::main(&rest),
        Cmd::CheckConfig(path) => match load(&path) {
            Ok(cfg) => {
                println!(
                    "{}: ok (listen {}, public_url {}, tls {}, providers: {})",
                    path.display(),
                    cfg.listen,
                    cfg.public_url.origin(),
                    if cfg.tls.is_some() { "on" } else { "off" },
                    if cfg.provider_ids().is_empty() {
                        "none".to_owned()
                    } else {
                        cfg.provider_ids().join(", ")
                    }
                );
                ExitCode::SUCCESS
            }
            Err(code) => code,
        },
        Cmd::Migrate(path) => match load(&path) {
            Ok(cfg) => match engram_server::serve::migrate_only(&cfg) {
                Ok(v) => {
                    println!("database at schema version {v}");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("engram-server: {e}");
                    ExitCode::from(1)
                }
            },
            Err(code) => code,
        },
        Cmd::Serve(path) => match load(&path) {
            Ok(cfg) => match engram_server::serve::run(cfg) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("engram-server: {e}");
                    ExitCode::from(1)
                }
            },
            Err(code) => code,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &[&str]) -> Result<Cmd, String> {
        parse(&a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn argv_is_strict() {
        assert_eq!(p(&["--version"]), Ok(Cmd::Version));
        assert_eq!(p(&["--help"]), Ok(Cmd::Help));
        assert_eq!(p(&["serve"]), Ok(Cmd::Serve(PathBuf::from(DEFAULT_PATH))));
        assert_eq!(
            p(&["serve", "--config", "/x.toml"]),
            Ok(Cmd::Serve(PathBuf::from("/x.toml")))
        );
        assert_eq!(
            p(&["migrate", "--config", "/x"]),
            Ok(Cmd::Migrate(PathBuf::from("/x")))
        );
        assert_eq!(
            p(&["check-config"]),
            Ok(Cmd::CheckConfig(PathBuf::from(DEFAULT_PATH)))
        );
        assert_eq!(
            p(&["install", "--dry-run"]),
            Ok(Cmd::Install(vec!["--dry-run".to_owned()]))
        );
        for bad in [
            &[][..],
            &["--version", "x"],
            &["serve", "--config"],
            &["serve", "--config", "a", "b"],
            &["serve", "-c", "a"],
            &["serve", "--listen", "0.0.0.0:1"],
            &["start"],
            &["-h"],
        ] {
            assert!(p(bad).is_err(), "{bad:?}");
        }
    }
}
