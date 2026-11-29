//! Upstream `scrapling.core.shell.show_page_in_browser` (Plan G-01): write the
//! page to a private temporary file, then hand it to `webbrowser.open`.
//!
//! Upstream calls `webbrowser.open(f"file://{fname}")` and ignores its result:
//! `webbrowser` prefers `$BROWSER`, otherwise falls back to the launcher
//! registered for the platform (`xdg-open` on Linux with a display, `open` on
//! macOS), and returns `False` instead of raising when no browser can be
//! started. The port keeps that order and that "failure is not fatal" rule: the
//! saved path is always reported, and a launch that cannot be started is logged
//! and skipped.
//!
//! The only argument ever passed to the child process is the temporary path this
//! crate generated itself, so neither `$BROWSER` nor the page content can turn
//! into extra arguments or shell syntax.

use std::path::Path;
use std::process::{Command, Stdio};

use crate::logging::{self, Level};

/// What a launch attempt did, reported next to the saved path.
pub(crate) struct Launch {
    /// The launcher that was picked (`None`: no launcher is available at all).
    pub(crate) program: Option<String>,
    /// Whether the launcher process was started.
    pub(crate) opened: bool,
}

/// The launcher registered for this platform when `$BROWSER` is unset. Upstream
/// only registers the X11 launchers when a display exists, so a headless run
/// reports "no browser" instead of starting `xdg-open` just to fail.
#[cfg(target_os = "linux")]
fn default_launcher(has_display: bool) -> Option<&'static str> {
    has_display.then_some("xdg-open")
}

#[cfg(target_os = "macos")]
fn default_launcher(_has_display: bool) -> Option<&'static str> {
    Some("open")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn default_launcher(_has_display: bool) -> Option<&'static str> {
    // `webbrowser` uses `os.startfile` on Windows; std has no equivalent, so the
    // port reports "no browser" and leaves the saved path in the result.
    None
}

/// `$BROWSER` when it names something, else the platform launcher.
///
/// The value is used as a single program name, exactly as before this change:
/// it is not split on `os.pathsep` and no `%s` substitution happens, so a shell
/// command line cannot be smuggled in through the environment.
fn resolve(browser: Option<&str>, has_display: bool) -> Option<String> {
    match browser.map(str::trim).filter(|value| !value.is_empty()) {
        Some(browser) => Some(browser.to_owned()),
        None => default_launcher(has_display).map(str::to_owned),
    }
}

/// Whether a graphical session exists (`DISPLAY` or `WAYLAND_DISPLAY`).
fn has_display() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .any(|value| !value.trim().is_empty())
}

/// Start `program` with `path` as its only argument.
///
/// The child is not waited for (as before, and as `BackgroundBrowser.open`
/// does): the shell reports the page as opened as soon as the launcher starts.
fn launch(program: &str, path: &Path) -> std::io::Result<()> {
    Command::new(program)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_child| ())
}

/// Open `path` in a browser; never fails, so the caller keeps the saved file.
pub(crate) fn open(path: &Path) -> Launch {
    let browser = std::env::var("BROWSER").ok();
    let Some(program) = resolve(browser.as_deref(), has_display()) else {
        logging::log(
            Level::Debug,
            "No browser launcher is available; the page stays in the temporary file",
        );
        return Launch {
            program: None,
            opened: false,
        };
    };
    match launch(&program, path) {
        Ok(()) => Launch {
            program: Some(program),
            opened: true,
        },
        Err(error) => {
            logging::log(
                Level::Warning,
                format!("Failed to open the page in a browser with `{program}`: {error}"),
            );
            Launch {
                program: Some(program),
                opened: false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `$BROWSER` wins over the platform launcher (upstream prepends the
    /// `BROWSER` entries to `webbrowser`'s preference order).
    #[test]
    fn browser_wins_over_the_platform_launcher() {
        assert_eq!(
            resolve(Some("/usr/bin/my-browser"), true).as_deref(),
            Some("/usr/bin/my-browser")
        );
        assert_eq!(
            resolve(Some("/usr/bin/my-browser"), false).as_deref(),
            Some("/usr/bin/my-browser")
        );
    }

    /// An empty or blank `$BROWSER` counts as unset (`webbrowser` skips empty
    /// entries too), so the default launcher is used.
    #[test]
    fn a_blank_browser_falls_back_to_the_platform_launcher() {
        assert_eq!(resolve(Some(""), true), resolve(None, true));
        assert_eq!(resolve(Some("   "), true), resolve(None, true));
        assert_eq!(resolve(Some(""), false), resolve(None, false));
        // A name is used verbatim: it is not split into command and arguments.
        assert_eq!(
            resolve(Some("firefox --new-window"), true).as_deref(),
            Some("firefox --new-window")
        );
    }

    /// With a display the platform launcher is `xdg-open` on Linux and `open` on
    /// macOS, the order `webbrowser` registers them in.
    #[test]
    fn a_display_selects_the_platform_launcher() {
        let launcher = resolve(None, true);
        if cfg!(target_os = "linux") {
            assert_eq!(launcher.as_deref(), Some("xdg-open"));
        } else if cfg!(target_os = "macos") {
            assert_eq!(launcher.as_deref(), Some("open"));
        } else {
            assert_eq!(launcher, None);
        }
    }

    /// Without a display only platforms that need no X11 launcher still start
    /// something; Linux reports "no browser" like upstream's headless
    /// `webbrowser.open`.
    #[test]
    fn without_a_display_linux_has_no_launcher() {
        let expected = if cfg!(target_os = "macos") {
            Some("open")
        } else {
            None
        };
        assert_eq!(resolve(None, false).as_deref(), expected);
    }

    /// A launcher that cannot be started is an error the caller logs, not a
    /// panic: the saved path is still reported by `view`.
    #[test]
    fn a_launcher_that_cannot_be_started_is_an_error() {
        let path = std::env::temp_dir().join("rustscrapling-open-browser-test.html");
        let error = launch("/nonexistent/rustscrapling-test-browser", &path)
            .expect_err("a missing launcher must not start");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }
}
