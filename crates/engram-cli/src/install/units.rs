//! The daemon's service definitions, rendered from the templates under `packaging/`.
//!
//! The templates are checked in and embedded with `include_str!`, so the file a reviewer reads in
//! the repository is the text the installer writes, and the AC-8 tests below run over exactly
//! what a machine would get: the idle timeout off, an explicit state directory, `engram stop` as
//! the stop action, and `SIGKILL` never the stop signal (R-FX-3, design §10.2).
//!
//! Rendering is pure: paths in, text out. The two placeholders are `{{BIN}}` (the directory
//! holding `engram` and `engramd`) and `{{STATE}}` (the state directory). A path is refused,
//! rather than quoted, when it holds a character the target format would read as syntax:
//! a refusal at install time is an error message, a mis-quoted unit is a daemon that starts with
//! the wrong state directory.

use std::path::Path;

/// System unit for root installs; the instance is the user name (`engramd@alice.service`).
pub const SYSTEMD_SYSTEM_TEMPLATE: &str =
    include_str!("../../../../packaging/systemd/engramd@.service");
/// User unit for a non-root Linux install (`~/.config/systemd/user/engramd.service`).
pub const SYSTEMD_USER_TEMPLATE: &str =
    include_str!("../../../../packaging/systemd/engramd.service");
/// Launch agent for macOS (`~/Library/LaunchAgents/dev.engram.engramd.plist`).
pub const LAUNCHD_TEMPLATE: &str =
    include_str!("../../../../packaging/launchd/dev.engram.engramd.plist");

/// The launchd label, which is also the plist's file stem and `service.json`'s unit.
pub const LAUNCHD_LABEL: &str = "dev.engram.engramd";

/// `engramd@<user>.service` for a root install.
pub fn systemd_system_unit(bin: &Path) -> Result<String, String> {
    Ok(SYSTEMD_SYSTEM_TEMPLATE.replace("{{BIN}}", &systemd_value(bin, "binary directory")?))
}

/// The per-instance drop-in (`/etc/systemd/system/engramd@<user>.service.d/engram.conf`).
///
/// Written per user because a system unit cannot rely on `%h` resolving to the `User=` account's
/// home (design §10.2).
pub fn systemd_system_dropin(state: &Path) -> Result<String, String> {
    Ok(format!(
        "[Service]\nEnvironment=ENGRAM_STATE_DIR={}\n",
        systemd_value(state, "state directory")?
    ))
}

/// `engramd.service` for a user-level systemd install. The state directory is set in the unit
/// itself: there is one instance, so a drop-in would add a file and buy nothing.
pub fn systemd_user_unit(bin: &Path, state: &Path) -> Result<String, String> {
    Ok(SYSTEMD_USER_TEMPLATE
        .replace("{{BIN}}", &systemd_value(bin, "binary directory")?)
        .replace("{{STATE}}", &systemd_value(state, "state directory")?))
}

/// `dev.engram.engramd.plist` for a macOS launch agent.
pub fn launchd_plist(bin: &Path, state: &Path) -> Result<String, String> {
    Ok(LAUNCHD_TEMPLATE
        .replace("{{BIN}}", &plist_value(bin, "binary directory")?)
        .replace("{{STATE}}", &plist_value(state, "state directory")?))
}

/// An absolute UTF-8 path with no trailing `/`, or why it cannot be used.
fn absolute(path: &Path, what: &str) -> Result<String, String> {
    let text = path
        .to_str()
        .ok_or_else(|| format!("the {what} {} is not valid UTF-8", path.display()))?;
    if !path.is_absolute() {
        return Err(format!("the {what} must be an absolute path, not {text}"));
    }
    if text.chars().any(char::is_control) {
        return Err(format!("the {what} {text:?} contains a control character"));
    }
    let trimmed = text.trim_end_matches('/');
    Ok(if trimmed.is_empty() { "/" } else { trimmed }.to_owned())
}

/// A path as a systemd unit value: `%` doubled (systemd expands `%` specifiers), and anything
/// systemd reads as quoting, variable expansion or a word break refused.
fn systemd_value(path: &Path, what: &str) -> Result<String, String> {
    let text = absolute(path, what)?;
    if let Some(c) = text
        .chars()
        .find(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '$' | ';'))
    {
        return Err(format!(
            "the {what} {text:?} contains {c:?}, which a systemd unit would read as syntax; \
             choose a path without it"
        ));
    }
    Ok(text.replace('%', "%%"))
}

/// A path as plist `<string>` content, XML-escaped.
fn plist_value(path: &Path, what: &str) -> Result<String, String> {
    let text = absolute(path, what)?;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    //! AC-8 over the rendered text, for every definition the installer can write.

    use super::*;

    const BIN: &str = "/usr/local/bin";
    const STATE: &str = "/root/.local/share/engram";

    fn system() -> String {
        systemd_system_unit(Path::new(BIN)).unwrap()
    }
    fn dropin() -> String {
        systemd_system_dropin(Path::new(STATE)).unwrap()
    }
    fn user() -> String {
        systemd_user_unit(Path::new(BIN), Path::new("/home/alice/.local/share/engram")).unwrap()
    }
    fn plist() -> String {
        launchd_plist(
            Path::new("/Users/alice/.local/bin"),
            Path::new("/Users/alice/Library/Application Support/engram"),
        )
        .unwrap()
    }

    fn lines(text: &str) -> Vec<&str> {
        text.lines().map(str::trim).collect()
    }

    /// No stop or kill signal setting names SIGKILL. `SendSIGKILL=no` mentions it by name, so the
    /// check is on every `*KillSignal=` value rather than a substring search.
    fn assert_no_sigkill_stop(text: &str) {
        for line in lines(text) {
            if let Some((key, value)) = line.split_once('=')
                && key.ends_with("KillSignal")
            {
                assert_ne!(value, "SIGKILL", "{key} must never be SIGKILL");
                assert_ne!(value, "9", "{key} must never be signal 9");
            }
        }
    }

    #[test]
    fn every_placeholder_is_filled() {
        for text in [system(), dropin(), user(), plist()] {
            assert!(!text.contains("{{"), "unfilled placeholder in:\n{text}");
        }
    }

    #[test]
    fn the_idle_timeout_is_off_in_every_definition() {
        assert!(lines(&system()).contains(&"Environment=ENGRAM_IDLE_TIMEOUT_SECS=0"));
        assert!(lines(&user()).contains(&"Environment=ENGRAM_IDLE_TIMEOUT_SECS=0"));
        let p = plist();
        assert!(
            p.contains("<key>ENGRAM_IDLE_TIMEOUT_SECS</key>\n\t\t<string>0</string>"),
            "{p}"
        );
    }

    #[test]
    fn the_state_directory_is_explicit_in_every_definition() {
        // The system unit gets it from the drop-in, written beside it for the same instance.
        assert!(!system().contains("ENGRAM_STATE_DIR="));
        assert!(
            lines(&dropin()).contains(&"Environment=ENGRAM_STATE_DIR=/root/.local/share/engram")
        );
        assert!(
            lines(&user())
                .contains(&"Environment=ENGRAM_STATE_DIR=/home/alice/.local/share/engram")
        );
        let p = plist();
        assert!(
            p.contains(
                "<key>ENGRAM_STATE_DIR</key>\n\t\t<string>/Users/alice/Library/Application \
                 Support/engram</string>"
            ),
            "{p}"
        );
        // And the daemon's stderr lands in that directory's log, where the CLI points people.
        assert!(p.contains(
            "<string>/Users/alice/Library/Application Support/engram/engramd.log</string>"
        ));
    }

    #[test]
    fn systemd_stops_with_engram_stop_then_sigterm_and_never_sigkill() {
        for text in [system(), user()] {
            let l = lines(&text);
            assert!(l.contains(&"ExecStart=/usr/local/bin/engramd"), "{text}");
            assert!(l.contains(&"ExecStop=/usr/local/bin/engram stop"), "{text}");
            assert!(l.contains(&"KillSignal=SIGTERM"), "{text}");
            assert!(l.contains(&"SendSIGKILL=no"), "{text}");
            assert!(l.contains(&"TimeoutStopSec=60"), "{text}");
            assert_no_sigkill_stop(&text);
        }
    }

    #[test]
    fn the_system_unit_runs_as_its_instance_and_the_user_unit_as_its_owner() {
        let s = system();
        assert!(lines(&s).contains(&"User=%i"));
        assert!(lines(&s).contains(&"WantedBy=multi-user.target"));
        let u = user();
        assert!(!u.contains("User="), "a user unit has no User=");
        assert!(lines(&u).contains(&"WantedBy=default.target"));
    }

    #[test]
    fn launchd_restarts_a_crash_but_not_a_stop() {
        let p = plist();
        assert!(p.contains("<string>/Users/alice/.local/bin/engramd</string>"));
        assert!(p.contains("<key>SuccessfulExit</key>\n\t\t<false/>"), "{p}");
        assert!(
            p.contains("<key>ExitTimeOut</key>\n\t<integer>60</integer>"),
            "{p}"
        );
        assert!(p.contains(&format!("<string>{LAUNCHD_LABEL}</string>")));
        assert!(!p.contains("SIGKILL"));
    }

    #[test]
    fn systemd_specifiers_are_escaped_and_syntax_is_refused() {
        let text = systemd_system_dropin(Path::new("/srv/100%/engram")).unwrap();
        assert!(
            text.contains("ENGRAM_STATE_DIR=/srv/100%%/engram"),
            "{text}"
        );
        for bad in ["/a b", "/a\"b", "/a$HOME", "/a\\b", "/a;b", "/a\nb"] {
            assert!(
                systemd_system_dropin(Path::new(bad)).is_err(),
                "{bad:?} must be refused"
            );
        }
        assert!(systemd_system_unit(Path::new("relative/bin")).is_err());
        // A trailing slash does not become `//engramd`.
        assert!(
            systemd_system_unit(Path::new("/opt/engram/"))
                .unwrap()
                .contains("ExecStart=/opt/engram/engramd")
        );
    }

    #[test]
    fn plist_values_are_xml_escaped() {
        let p = launchd_plist(Path::new("/opt/a&b"), Path::new("/Users/x/<s>")).unwrap();
        assert!(p.contains("<string>/opt/a&amp;b/engramd</string>"), "{p}");
        assert!(p.contains("<string>/Users/x/&lt;s&gt;</string>"), "{p}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_rendered_plist_passes_plutil_lint() {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [
            ("plain.plist", plist()),
            (
                "escaped.plist",
                launchd_plist(Path::new("/opt/a&b"), Path::new("/Users/x/<s>")).unwrap(),
            ),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let out = std::process::Command::new("plutil")
                .arg("-lint")
                .arg(&path)
                .output()
                .expect("run plutil");
            assert!(
                out.status.success(),
                "plutil -lint {name}: {}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}
