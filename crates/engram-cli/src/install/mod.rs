//! `engram install`: the laptop installer (design §10).
//!
//! One entry point for the three modes. `local` and `client` are planned and executed here;
//! `--mode server` is handed, with the remaining flags, to `engram-server install` from the
//! same directory, which installs the central server (design §10.1).
//!
//! Every run is planned first ([`plan`]) as a list of actions; `--dry-run` prints that plan and
//! changes nothing; a normal run shows it, asks unless `--yes`, and executes it ([`exec`]),
//! skipping whatever is already as asked. A second run with the same flags has nothing to do.

pub mod exec;
pub mod plan;
pub mod units;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::client::ClientError;

pub use plan::{Mode, Options};

/// `engram install --mode local|client`.
pub fn run(mut opts: Options, yes: bool, dry_run: bool) -> Result<(), ClientError> {
    let facts = plan::Facts::gather()?;
    if opts.mode == Mode::Client && opts.server_url.is_none() {
        opts.server_url = Some(ask_server_url(yes || dry_run)?);
    }
    let plan = plan::plan(&opts, &facts, &exec::RealProbe).map_err(ClientError::Config)?;
    let text = plan::render(&plan, opts.mode);
    if dry_run {
        print!("{text}");
        return Ok(());
    }
    if plan.actions.is_empty() {
        println!(
            "Nothing to do: engram is already installed as asked (binaries in {}, state in {}).",
            plan.prefix.display(),
            plan.state.display()
        );
        return Ok(());
    }
    if !yes {
        print!("{}", text.replacen(" (dry run: nothing is changed)", "", 1));
        println!();
        if !crate::confirm(&format!("Apply these {} action(s)?", plan.actions.len()))? {
            println!("Nothing changed.");
            return Ok(());
        }
    }
    exec::Executor::new(&plan, &exec::RealProbe).run_all()?;
    println!();
    println!(
        "Installed: engram and engramd in {}, state in {}{}.",
        plan.prefix.display(),
        plan.state.display(),
        plan.manager
            .map(|m| format!(", engramd under {}", m.as_str()))
            .unwrap_or_default()
    );
    if !path_contains(&plan.prefix) {
        println!(
            "{} is not on PATH; add it, or run {}.",
            plan.prefix.display(),
            plan.prefix.join("engram").display()
        );
    }
    Ok(())
}

/// The prompt for `--server-url`, the one value client mode cannot default.
fn ask_server_url(non_interactive: bool) -> Result<String, ClientError> {
    use std::io::{IsTerminal, Write};
    if non_interactive || !std::io::stdin().is_terminal() {
        return Err(ClientError::Config(
            "--mode client needs --server-url URL".into(),
        ));
    }
    print!("Engram server URL (for example https://engram.example.com): ");
    std::io::stdout().flush().ok();
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|e| ClientError::Config(e.to_string()))?;
    let answer = answer.trim();
    if answer.is_empty() {
        return Err(ClientError::Config(
            "no server URL given; nothing changed".into(),
        ));
    }
    Ok(answer.to_owned())
}

fn path_contains(dir: &Path) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d == dir))
}

/// `engram install --mode server …` → the arguments for `engram-server install`.
///
/// `args` is the whole argv. Recognised only when `install` is the first argument, so the
/// server installer's own flags never reach this binary's parser. `--mode server` (or
/// `--mode=server`) is removed; every other argument is passed on unchanged and in order.
#[must_use]
pub fn server_delegation(args: &[OsString]) -> Option<Vec<OsString>> {
    if args.get(1).is_none_or(|a| a != "install") {
        return None;
    }
    let rest = &args[2..];
    let mut out = Vec::with_capacity(rest.len());
    let mut server = false;
    let mut i = 0;
    while i < rest.len() {
        let a = &rest[i];
        if a == "--mode=server" {
            server = true;
        } else if a == "--mode" && rest.get(i + 1).is_some_and(|v| v == "server") {
            server = true;
            i += 1;
        } else {
            out.push(a.clone());
        }
        i += 1;
    }
    server.then(|| {
        let mut argv = vec![OsString::from("install")];
        argv.extend(out);
        argv
    })
}

/// Replace this process with `engram-server` from this binary's directory.
pub fn exec_server_installer(args: Vec<OsString>) -> std::io::Error {
    use std::os::unix::process::CommandExt;
    let dir = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let server = dir.join("engram-server");
    if !server.is_file() {
        return std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "{} not found: unpack engram-server next to engram to install a server",
                server.display()
            ),
        );
    }
    std::process::Command::new(&server).args(args).exec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(a: &[&str]) -> Vec<OsString> {
        a.iter().map(OsString::from).collect()
    }

    #[test]
    fn mode_server_is_handed_to_engram_server_install_with_the_other_flags() {
        assert_eq!(
            server_delegation(&argv(&[
                "engram",
                "install",
                "--mode",
                "server",
                "--install-postgres",
                "--github-client-id",
                "Iv1.x",
                "--dry-run",
            ])),
            Some(argv(&[
                "install",
                "--install-postgres",
                "--github-client-id",
                "Iv1.x",
                "--dry-run"
            ]))
        );
        assert_eq!(
            server_delegation(&argv(&["engram", "install", "--yes", "--mode=server"])),
            Some(argv(&["install", "--yes"]))
        );
        // Not server mode, or not the install command: parsed here as usual.
        for other in [
            &["engram", "install", "--mode", "local"][..],
            &[
                "engram",
                "install",
                "--mode",
                "client",
                "--server-url",
                "server",
            ],
            &["engram", "status", "--mode", "server"],
            &["engram"],
        ] {
            assert_eq!(server_delegation(&argv(other)), None, "{other:?}");
        }
    }
}
