//! Logins are encrypted on disk. The key is kept by the operating system: Credential
//! Manager on Windows, Keychain on macOS, the Secret Service (GNOME Keyring, KWallet)
//! on Linux. Only the key, because those stores can't all hold a whole browser cookie.
//!
//! Without such a store, on a server for example, the file stays readable for its
//! owner only.

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use rand::RngCore;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use serde::{Deserialize, Serialize};

use crate::lang::tr;

const NAME: &str = "nullconvert";
type Key = [u8; 32];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sealed {
    sealed: u8,
    nonce: String,
    data: String,
}

/// What the operating system said when asked for the key.
enum Answer {
    Key(Key),
    /// It works, but has no key of ours.
    Nothing,
    /// Not there, locked or refused.
    Unavailable(String),
}

pub struct Vault {
    /// The name of the key. `None` keeps everything as plain text.
    account: Option<String>,
    key: Option<Key>,
}

pub struct Opened {
    /// `None` when it was encrypted with a key that no longer exists.
    pub text: Option<Vec<u8>>,
    pub sealed: bool,
}

pub enum Safe {
    Yes(Vec<u8>),
    /// Plain text, because that was asked for.
    ByChoice,
    /// Plain text, because there is no other way right now, and why.
    No(String),
}

impl Vault {
    pub fn new(account: Option<String>) -> Self {
        Vault { account, key: None }
    }

    pub fn open(&mut self, bytes: &[u8]) -> Result<Opened> {
        let Ok(file) = serde_json::from_slice::<Sealed>(bytes) else {
            return Ok(Opened { text: Some(bytes.to_vec()), sealed: false });
        };
        if file.sealed != 1 {
            bail!("{}", t!("your logins were saved by a newer version. Run `nullconvert update`"));
        }
        let account = self.account.as_deref().unwrap_or("default");
        let key = match system::read(account) {
            Answer::Key(key) => key,
            Answer::Nothing => return Ok(Opened { text: None, sealed: true }),
            Answer::Unavailable(why) => bail!("{}", t!("your logins are locked, because {}{}", why, tr(system::HINT))),
        };
        let text = unseal(&key, &file);
        if text.is_some() {
            self.key = Some(key);
        }
        Ok(Opened { text, sealed: true })
    }

    /// Encrypt, if this system has somewhere safe to keep the key.
    pub fn seal(&mut self, text: &[u8]) -> Result<Safe> {
        let Some(account) = &self.account else { return Ok(Safe::ByChoice) };
        let key = match self.key {
            Some(key) => key,
            None => match system::read(account) {
                Answer::Key(key) => key,
                Answer::Unavailable(why) => return Ok(Safe::No(why)),
                Answer::Nothing => {
                    let mut key = Key::default();
                    rand::rng().fill_bytes(&mut key);
                    // Only trust it once it comes back: losing it means signing in everywhere again.
                    match system::write(account, &key).map(|()| system::read(account)) {
                        Ok(Answer::Key(back)) if back == key => key,
                        Ok(Answer::Unavailable(why)) => return Ok(Safe::No(why)),
                        _ => return Ok(Safe::No(tr("this system didn't want to keep a key").into())),
                    }
                }
            },
        };
        self.key = Some(key);
        seal(&key, text).map(Safe::Yes)
    }
}

fn cipher(key: &Key) -> LessSafeKey {
    LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).expect("32 bytes"))
}

fn seal(key: &Key, text: &[u8]) -> Result<Vec<u8>> {
    let mut nonce = [0; 12];
    rand::rng().fill_bytes(&mut nonce);
    let mut data = text.to_vec();
    cipher(key)
        .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(NAME), &mut data)
        .ok()
        .context(tr("could not encrypt your logins"))?;
    Ok(serde_json::to_vec(&Sealed { sealed: 1, nonce: BASE64.encode(nonce), data: BASE64.encode(data) })?)
}

fn unseal(key: &Key, file: &Sealed) -> Option<Vec<u8>> {
    let nonce: [u8; 12] = BASE64.decode(&file.nonce).ok()?.try_into().ok()?;
    let mut data = BASE64.decode(&file.data).ok()?;
    let text = cipher(key).open_in_place(Nonce::assume_unique_for_key(nonce), Aad::from(NAME), &mut data).ok()?;
    Some(text.to_vec())
}

#[cfg(not(windows))]
fn from_text(text: &str) -> Option<Key> {
    BASE64.decode(text.trim()).ok()?.try_into().ok()
}

#[cfg(windows)]
mod system {
    use super::{Answer, Key, NAME, Result};

    pub const HINT: &str = "";

    pub fn read(account: &str) -> Answer {
        match keyring::Entry::new(NAME, account).and_then(|e| e.get_secret()) {
            Ok(key) => match key.try_into() {
                Ok(key) => Answer::Key(key),
                Err(_) => Answer::Nothing,
            },
            Err(keyring::Error::NoEntry) => Answer::Nothing,
            Err(e) => Answer::Unavailable(t!("Credential Manager said: {}", e)),
        }
    }

    pub fn write(account: &str, key: &Key) -> Result<()> {
        Ok(keyring::Entry::new(NAME, account)?.set_secret(key)?)
    }
}

/// Through Apple's own tool. An item belongs to the program that made it, and
/// nullconvert looks like another program to the Keychain after every update.
#[cfg(target_os = "macos")]
mod system {
    use crate::lang::tr;
    use std::io::Write;
    use std::process::{Command, Stdio};

    use super::{Answer, BASE64, Engine, Key, NAME, Result, from_text};

    const TOOL: &str = "/usr/bin/security";
    pub const HINT: &str = ". Unlock it with `security unlock-keychain` and try again";

    pub fn read(account: &str) -> Answer {
        match Command::new(TOOL).args(["find-generic-password", "-a", account, "-s", NAME, "-w"]).output() {
            Ok(o) if o.status.success() => {
                from_text(&String::from_utf8_lossy(&o.stdout)).map_or(Answer::Nothing, Answer::Key)
            }
            Ok(o) if o.status.code() == Some(44) => Answer::Nothing,
            Ok(_) => Answer::Unavailable(tr("the Keychain can't be opened").into()),
            Err(e) => Answer::Unavailable(t!("the Keychain can't be reached: {}", e)),
        }
    }

    pub fn write(account: &str, key: &Key) -> Result<()> {
        // Typed in rather than an argument, which other programs could see.
        let mut tool =
            Command::new(TOOL).arg("-i").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        let line = format!("add-generic-password -U -a {} -s {} -w {}\n", account, NAME, BASE64.encode(key));
        tool.stdin.take().expect("piped").write_all(line.as_bytes())?;
        tool.wait()?;
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod system {
    use crate::lang::tr;
    use std::io::Write;
    use std::process::{Command, Stdio};

    use super::{Answer, BASE64, Engine, Key, NAME, Result, from_text};

    const TOOL: &str = "secret-tool";
    pub const HINT: &str = ". Unlock your keyring and try again";

    pub fn read(account: &str) -> Answer {
        match Command::new(TOOL).args(["lookup", "service", NAME, "account", account]).output() {
            Ok(o) if o.status.success() => {
                from_text(&String::from_utf8_lossy(&o.stdout)).map_or(Answer::Nothing, Answer::Key)
            }
            // It only explains itself when something is wrong.
            Ok(o) if o.stderr.is_empty() => Answer::Nothing,
            Ok(_) => Answer::Unavailable(tr("the keyring can't be opened").into()),
            Err(_) => Answer::Unavailable(tr("secret-tool isn't installed").into()),
        }
    }

    pub fn write(account: &str, key: &Key) -> Result<()> {
        let mut tool = Command::new(TOOL)
            .args(["store", "--label=nullconvert logins", "service", NAME, "account", account])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        tool.stdin.take().expect("piped").write_all(BASE64.encode(key).as_bytes())?;
        tool.wait()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_right_key_opens_it() {
        let sealed = seal(&[7; 32], b"secret").unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains("secret"));
        let mut file: Sealed = serde_json::from_slice(&sealed).unwrap();
        assert_eq!(unseal(&[7; 32], &file).unwrap(), b"secret");
        assert!(unseal(&[8; 32], &file).is_none());
        let mut data = BASE64.decode(&file.data).unwrap();
        data[0] ^= 1;
        file.data = BASE64.encode(data);
        assert!(unseal(&[7; 32], &file).is_none());
    }

    #[test]
    fn plain_files_still_open() {
        let mut vault = Vault::new(None);
        let opened = vault.open(b"{\"deezer_arl\":\"x\"}").unwrap();
        assert!(!opened.sealed && opened.text.unwrap() == b"{\"deezer_arl\":\"x\"}");
        assert!(matches!(vault.seal(b"x").unwrap(), Safe::ByChoice));
    }
}
