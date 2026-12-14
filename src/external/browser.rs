use std::process::Command;

use crate::external::run;

/// Open a URL in the default browser. The error is a single line suitable
/// for the one-row status bar.
pub fn open_url(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(not(target_os = "macos"))]
    let opener = "xdg-open";

    run::stdout(Command::new(opener).arg(url))
        .map(drop)
        .map_err(|error| error.one_line())
}
