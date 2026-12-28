//! Replace this program with the newest release.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::lang::tr;
use crate::ui::{self, Live, bold};

const REPO: &str = "https://github.com/thenullfault/nullconvert";
const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// The release file for this computer.
fn archive() -> Option<String> {
    let arch = std::env::consts::ARCH;
    let known = matches!(arch, "x86_64" | "aarch64");
    match std::env::consts::OS {
        "windows" if arch == "x86_64" => Some("nullconvert-x86_64-pc-windows-msvc.zip".into()),
        "linux" if known => Some(format!("nullconvert-{}-unknown-linux-musl.tar.gz", arch)),
        "macos" if known => Some(format!("nullconvert-{}-apple-darwin.tar.gz", arch)),
        _ => None,
    }
}

fn numbers(version: &str) -> Option<[u64; 3]> {
    let parts: Vec<u64> = version.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    parts.try_into().ok()
}

/// The command to use instead, when something else manages this file.
fn manager(exe: &Path) -> Option<&'static str> {
    let path = exe.to_string_lossy().replace('\\', "/").to_lowercase();
    [
        ("/.cargo/bin/", "cargo install --git https://github.com/thenullfault/nullconvert"),
        ("/cellar/", "brew upgrade nullconvert"),
        ("/scoop/", "scoop update nullconvert"),
        ("/winget/", "winget upgrade nullconvert"),
    ]
    .into_iter()
    .find_map(|(part, command)| path.contains(part).then_some(command))
}

fn checksum<'t>(list: &'t str, file: &str) -> Option<&'t str> {
    list.lines().find_map(|line| {
        let (sum, name) = line.split_once(char::is_whitespace)?;
        (name.trim_start().trim_start_matches('*') == file).then_some(sum)
    })
}

pub async fn run(only_check: bool) -> Result<bool> {
    let site = crate::setup::override_host("NULLCONVERT_TEST_GITHUB", REPO.into());
    let http = reqwest::Client::builder()
        .user_agent(concat!("nullconvert/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()?;
    let live = Live::spinner(tr("Looking for a newer version"));
    // This address leads to the page of the newest release.
    let page = http.get(format!("{}/releases/latest", site)).send().await?.error_for_status()?;
    let tag = page.url().path_segments().and_then(|mut s| s.next_back()).unwrap_or_default().to_string();
    let latest = tag.strip_prefix('v').unwrap_or_default().to_string();
    let newer = numbers(&latest).context(tr("could not find the newest version"))? > numbers(CURRENT).expect("own version");
    drop(live);
    if !newer {
        ui::done(&t!("{} is the newest version", bold(CURRENT)));
        return Ok(true);
    }
    if only_check {
        ui::note(&t!("{} is out, you have {}. Get it with `nullconvert update`", latest, CURRENT));
        return Ok(true);
    }
    let exe = std::env::current_exe()?.canonicalize().context(tr("could not find where nullconvert is installed"))?;
    if let Some(command) = manager(&exe) {
        ui::note(&t!("{} is out, you have {}. Get it with `{}`", latest, CURRENT, command));
        return Ok(true);
    }
    let Some(file) = archive() else { bail!("{}", t!("there are no ready-made versions for this computer. See {}", REPO)) };

    let live = Live::spinner(&t!("Downloading {}", latest));
    let get = async |name: &str| -> Result<Vec<u8>> {
        let answer = http.get(format!("{}/releases/download/{}/{}", site, tag, name)).send().await?.error_for_status()?;
        Ok(answer.bytes().await?.to_vec())
    };
    let sums = String::from_utf8(get("SHA256SUMS").await?)?;
    let bytes = get(&file).await?;
    let sum: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if checksum(&sums, &file) != Some(sum.as_str()) {
        bail!("{}", t!("the download is damaged. Please try again"));
    }
    let fresh = unpack(&exe, &file, &bytes, &latest)?;
    swap(&exe, &fresh)?;
    drop(live);
    ui::done(&t!("Updated from {} to {}", CURRENT, bold(&latest)));
    ui::note(&t!("What's new: {}/releases/tag/{}", REPO, tag));
    Ok(true)
}

/// A neighbour of the program, so that swapping them is only a rename.
fn beside(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    exe.with_file_name(name)
}

/// Take the program out of the archive and see if it runs here.
fn unpack(exe: &Path, file: &str, bytes: &[u8], version: &str) -> Result<PathBuf> {
    let dir = beside(exe, ".update");
    let program = if cfg!(windows) { "nullconvert.exe" } else { "nullconvert" };
    let work = || -> Result<PathBuf> {
        std::fs::create_dir_all(&dir).with_context(|| t!("could not write next to {}", exe.display()))?;
        std::fs::write(dir.join(file), bytes)?;
        // Part of Windows since 2018; reads zip files too.
        let tar = match std::env::var("SystemRoot") {
            Ok(root) if cfg!(windows) => format!("{}\\System32\\tar.exe", root),
            _ => "tar".into(),
        };
        let out = Command::new(tar).current_dir(&dir).args(["-xf", file, program]).output().context(tr("could not start tar"))?;
        if !out.status.success() {
            bail!("{}", t!("could not unpack the download: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        let said = Command::new(dir.join(program)).arg("--version").output().context(tr("the new version doesn't start here"))?;
        if !String::from_utf8_lossy(&said.stdout).trim().ends_with(version) {
            bail!("{}", t!("the new version doesn't work on this computer. Nothing was changed"));
        }
        let fresh = beside(exe, ".new");
        std::fs::rename(dir.join(program), &fresh)?;
        Ok(fresh)
    };
    let result = work();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn swap(exe: &Path, fresh: &Path) -> Result<()> {
    if cfg!(windows) {
        // A running program can't be replaced, but it can be moved out of the way.
        let old = beside(exe, ".old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(exe, &old).context(tr("could not replace the old version"))?;
        if let Err(e) = std::fs::rename(fresh, exe) {
            std::fs::rename(&old, exe).context(tr("could not put the old version back"))?;
            return Err(e).context(tr("could not put the new version in place"));
        }
        return Ok(());
    }
    std::fs::rename(fresh, exe).context(tr("could not replace the old version"))
}

/// Remove what an update on Windows had to leave behind.
pub fn tidy() {
    if cfg!(windows)
        && let Ok(exe) = std::env::current_exe()
    {
        let old = beside(&exe, ".old");
        if old.exists() {
            let _ = std::fs::remove_file(old);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_and_sums() {
        assert!(numbers("0.10.0") > numbers("0.9.9"));
        assert_eq!(numbers("latest"), None);
        assert_eq!(numbers("1.2"), None);
        assert_eq!(checksum("aa  x.zip\nbb *y.zip\n", "y.zip"), Some("bb"));
        assert_eq!(checksum("aa  xy.zip\n", "y.zip"), None);
    }

    #[test]
    fn managed_installs() {
        assert!(manager(Path::new("/home/x/.cargo/bin/nullconvert")).unwrap().starts_with("cargo"));
        assert!(manager(Path::new("/opt/homebrew/Cellar/nullconvert/0.6.0/bin/nullconvert")).unwrap().starts_with("brew"));
        assert!(manager(Path::new("C:\\Users\\x\\AppData\\Local\\Programs\\nullconvert\\nullconvert.exe")).is_none());
    }

    #[test]
    fn swapping() {
        let dir = std::env::temp_dir().join(format!("nullconvert-test-update-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let (exe, fresh) = (dir.join("nullconvert.exe"), dir.join("nullconvert.exe.new"));
        std::fs::write(&exe, "old").unwrap();
        std::fs::write(&fresh, "new").unwrap();
        swap(&exe, &fresh).unwrap();
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "new");
        assert!(!fresh.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
