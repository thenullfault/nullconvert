//! Desktop notifications, with what every system has on board.
//!
//! The text holds playlist names, which other people can choose. It's always
//! handed over as data, never as part of a script.

use std::process::{Command, Stdio};

#[cfg(windows)]
const SCRIPT: &str = "\
$null = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]
$x = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02)
$t = $x.GetElementsByTagName('text')
$null = $t.Item(0).AppendChild($x.CreateTextNode($env:NULLCONVERT_TITLE))
$null = $t.Item(1).AppendChild($x.CreateTextNode($env:NULLCONVERT_BODY))
$app = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\WindowsPowerShell\\v1.0\\powershell.exe'
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($app).Show([Windows.UI.Notifications.ToastNotification]::new($x))";

#[cfg(windows)]
fn command(title: &str, body: &str) -> Command {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    let mut c = Command::new(format!("{root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"));
    c.args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT]).env("NULLCONVERT_TITLE", title).env("NULLCONVERT_BODY", body);
    c
}

#[cfg(target_os = "macos")]
fn command(title: &str, body: &str) -> Command {
    let mut c = Command::new("/usr/bin/osascript");
    c.args(["-e", "on run argv", "-e", "display notification (item 2 of argv) with title (item 1 of argv)", "-e", "end run"]);
    c.args([title, body]);
    c
}

#[cfg(not(any(windows, target_os = "macos")))]
fn command(title: &str, body: &str) -> Command {
    let mut c = Command::new("notify-send");
    // The body may contain markup.
    let body = body.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    c.args(["--app-name=nullconvert", "--", title, &body]);
    c
}

/// Whether it was shown. Not being able to is no reason to fail.
pub fn show(title: &str, body: &str) -> bool {
    command(title, body)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
