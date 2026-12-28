//! Have the operating system run `nullconvert sync` regularly.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

const NAME: &str = "nullconvert-sync";

/// Run every so many minutes; one of 15, 30 or whole hours up to a day.
pub fn set(minutes: u32, notify: bool) -> Result<()> {
    if std::env::var_os("NULLCONVERT_HOME").is_some() {
        bail!("a schedule can't be combined with NULLCONVERT_HOME");
    }
    let exe = std::env::current_exe().context("could not find where nullconvert is installed")?;
    let exe = exe.to_str().context("nullconvert is installed in a folder with an unreadable name")?;
    // These mean something to cron, systemd, a shell or cmd.
    let special: &[char] = if cfg!(windows) { &['"', '%'] } else { &['"', '%', '\\', '$', '`', '\n', '\r'] };
    if exe.contains(special) {
        bail!("can't schedule a program in {exe}");
    }
    let mut args = vec!["sync", "run", "--unattended"];
    if notify {
        args.push("--notify");
    }
    if cfg!(windows) {
        windows(exe, minutes, &args)
    } else if cfg!(target_os = "macos") {
        mac(exe, minutes, &args)
    } else {
        linux(exe, minutes, &args)
    }
}

pub fn clear() -> Result<()> {
    if cfg!(windows) {
        if succeeds("schtasks", &["/Query", "/TN", NAME]) {
            run("schtasks", &["/Delete", "/F", "/TN", NAME])?;
        }
    } else if cfg!(target_os = "macos") {
        let path = agent()?;
        if path.exists() {
            let _ = run("launchctl", &["unload", "-w", path.to_str().context("unreadable home folder")?]);
            std::fs::remove_file(path)?;
        }
    } else {
        let units = units()?;
        if units.join(format!("{NAME}.timer")).exists() {
            let _ = run("systemctl", &["--user", "disable", "--now", &format!("{NAME}.timer")]);
            for kind in ["timer", "service"] {
                let _ = std::fs::remove_file(units.join(format!("{NAME}.{kind}")));
            }
        }
        if let Some(table) = crontab()
            && table.contains(NAME)
        {
            write_crontab(&without_ours(&table))?;
        }
    }
    Ok(())
}

fn windows(exe: &str, minutes: u32, args: &[&str]) -> Result<()> {
    // conhost keeps a console window from popping up.
    let command = format!("conhost.exe --headless \"{exe}\" {}", args.join(" "));
    let (unit, every) = match minutes {
        1440 => ("DAILY", 1),
        m if m % 60 == 0 => ("HOURLY", m / 60),
        m => ("MINUTE", m),
    };
    run("schtasks", &["/Create", "/F", "/TN", NAME, "/SC", unit, "/MO", &every.to_string(), "/TR", &command])
}

fn agent() -> Result<PathBuf> {
    let home = directories::BaseDirs::new().context("could not find your home folder")?;
    Ok(home.home_dir().join("Library/LaunchAgents").join(format!("{NAME}.plist")))
}

fn mac(exe: &str, minutes: u32, args: &[&str]) -> Result<()> {
    let exe = exe.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let args: String = args.iter().map(|a| format!("<string>{a}</string>")).collect();
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{NAME}</string>
  <key>ProgramArguments</key>
  <array><string>{exe}</string>{args}</array>
  <key>StartInterval</key><integer>{}</integer>
</dict>
</plist>
"#,
        minutes * 60
    );
    clear()?;
    let path = agent()?;
    std::fs::create_dir_all(path.parent().expect("has a folder"))?;
    std::fs::write(&path, plist)?;
    run("launchctl", &["load", "-w", path.to_str().context("unreadable home folder")?])
}

fn units() -> Result<PathBuf> {
    let base = directories::BaseDirs::new().context("could not find your home folder")?;
    Ok(base.config_dir().join("systemd/user"))
}

fn linux(exe: &str, minutes: u32, args: &[&str]) -> Result<()> {
    let args = args.join(" ");
    clear()?;
    if succeeds("systemctl", &["--user", "show-environment"]) {
        let units = units()?;
        std::fs::create_dir_all(&units)?;
        let service = format!(
            "[Unit]\nDescription=Keep playlists in sync\n\n[Service]\nType=oneshot\nExecStart=\"{exe}\" {args}\n"
        );
        let timer = format!(
            "[Unit]\nDescription=Keep playlists in sync\n\n[Timer]\nOnActiveSec=1min\nOnUnitActiveSec={minutes}min\n\n[Install]\nWantedBy=timers.target\n"
        );
        std::fs::write(units.join(format!("{NAME}.service")), service)?;
        std::fs::write(units.join(format!("{NAME}.timer")), timer)?;
        run("systemctl", &["--user", "daemon-reload"])?;
        return run("systemctl", &["--user", "enable", "--now", &format!("{NAME}.timer")]);
    }
    let when = match minutes {
        1440 => "0 6 * * *".to_string(),
        m if m % 60 == 0 => format!("0 */{} * * *", m / 60),
        m => format!("*/{m} * * * *"),
    };
    let mut table = without_ours(&crontab().unwrap_or_default());
    table.push_str(&format!("{when} \"{exe}\" {args} >/dev/null 2>&1 # {NAME}\n"));
    write_crontab(&table).context("found neither systemd nor cron to run it with")
}

/// `None` without cron or without a table.
fn crontab() -> Option<String> {
    let out = Command::new("crontab").arg("-l").output().ok()?;
    out.status.success().then(|| String::from_utf8(out.stdout).ok())?
}

fn without_ours(table: &str) -> String {
    let marker = format!("# {NAME}");
    table.lines().filter(|l| !l.ends_with(&marker)).map(|l| format!("{l}\n")).collect()
}

fn write_crontab(table: &str) -> Result<()> {
    let mut child = Command::new("crontab").arg("-").stdin(Stdio::piped()).spawn()?;
    child.stdin.take().expect("piped").write_all(table.as_bytes())?;
    if !child.wait()?.success() {
        bail!("crontab refused the change");
    }
    Ok(())
}

fn succeeds(program: &str, args: &[&str]) -> bool {
    Command::new(program).args(args).output().is_ok_and(|o| o.status.success())
}

fn run(program: &str, args: &[&str]) -> Result<()> {
    let out = Command::new(program).args(args).output().with_context(|| format!("could not start {program}"))?;
    if !out.status.success() {
        bail!("{program}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_line_leaves_the_crontab() {
        let table = "MAILTO=me\n0 1 * * * backup\n0 */6 * * * \"/x\" sync run # nullconvert-sync\n";
        assert_eq!(without_ours(table), "MAILTO=me\n0 1 * * * backup\n");
    }
}
