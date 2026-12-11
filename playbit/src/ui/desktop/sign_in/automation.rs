//! Launch settings that complete the sign-in form for automation, such as an
//! agent signing a fresh profile in to a generated Testing account. Each one
//! fills and submits its own screen once, exactly as a person would.
use crate::engine::reply::SavedAccount;
use std::{
    ffi::OsStr,
    io::Read,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};

pub const ACCOUNT_FILE: &str = "PLAYBIT_ACCOUNT_FILE";
pub const ACCEPT_USER_AGREEMENT: &str = "PLAYBIT_ACCEPT_USER_AGREEMENT";
pub const DISPLAY_NAME: &str = "PLAYBIT_DISPLAY_NAME";
pub const ENVIRONMENT: [&str; 3] = [ACCOUNT_FILE, ACCEPT_USER_AGREEMENT, DISPLAY_NAME];
/// One account object from the Testing admin API is a few hundred bytes.
const ACCOUNT_FILE_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub struct Automation {
    /// Signs in a profile that is signed out at launch.
    pub account: Option<SavedAccount>,
    /// Accepts the bundled user agreement for an account that has not.
    pub accept_agreement: bool,
    /// Names an account that has no display name.
    pub display_name: Option<String>,
}

/// Read every setting before any window opens. Errors name the setting and
/// never quote the account file: its account key is a credential.
pub fn from_environment(offline: bool) -> Result<Automation, String> {
    if offline
        && let Some(name) = ENVIRONMENT.into_iter().find(|name| std::env::var_os(name).is_some())
    {
        return Err(format!(
            "{name} cannot be used with PLAYBIT_OFFLINE_MODE=1, which never signs in"
        ));
    }
    Ok(Automation {
        account: std::env::var_os(ACCOUNT_FILE)
            .map(|path| read_account(Path::new(&path)))
            .transpose()?,
        accept_agreement: accept_agreement(std::env::var_os(ACCEPT_USER_AGREEMENT).as_deref())?,
        display_name: display_name(std::env::var_os(DISPLAY_NAME).as_deref())?,
    })
}

fn read_account(path: &Path) -> Result<SavedAccount, String> {
    let failure = |reason: &dyn std::fmt::Display| {
        format!("{ACCOUNT_FILE} names {}, which {reason}", path.display())
    };
    let unreadable = |error: std::io::Error| failure(&format_args!("cannot be read: {error}"));
    // Never block launch on a FIFO or device, and never use a shared key.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(unreadable)?;
    let metadata = file.metadata().map_err(unreadable)?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(failure(&"must be a regular file readable only by its owner (chmod 600)"));
    }
    let mut bytes = Vec::new();
    let limit = u64::try_from(ACCOUNT_FILE_BYTES + 1).expect("the account file limit fits u64");
    file.take(limit).read_to_end(&mut bytes).map_err(unreadable)?;
    parse_account(&bytes).map_err(|reason| failure(&reason))
}

/// Accept one `result.accounts[]` entry from the Testing admin API. Other
/// fields, such as `account_id`, are ignored.
fn parse_account(bytes: &[u8]) -> Result<SavedAccount, &'static str> {
    if bytes.len() > ACCOUNT_FILE_BYTES {
        return Err("is larger than 64 KiB");
    }
    // Never report serde's message: it can quote the account key.
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| "does not contain valid JSON")?;
    if !value.is_object() {
        return Err("does not contain a JSON object");
    }
    let email = string(&value, "email").ok_or("has no \"email\" string")?;
    if !super::validation::email(email) {
        return Err("has an \"email\" that is not an email address");
    }
    let account_key = string(&value, "account_key").ok_or("has no \"account_key\" string")?;
    if crate::store::account_key::parse(account_key).is_err() {
        return Err("has an \"account_key\" that is not a Playbit account key");
    }
    Ok(SavedAccount { email: email.into(), account_key: account_key.into() })
}

fn string<'a>(value: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    value.get(name).and_then(serde_json::Value::as_str).map(str::trim)
}

fn accept_agreement(value: Option<&OsStr>) -> Result<bool, String> {
    match value {
        None => Ok(false),
        Some(value) if value == "yes" => Ok(true),
        Some(_) => Err(format!(
            "{ACCEPT_USER_AGREEMENT} must be yes. Leave it unset to review the agreement."
        )),
    }
}

fn display_name(value: Option<&OsStr>) -> Result<Option<String>, String> {
    let Some(value) = value else { return Ok(None) };
    match value.to_str().map(str::trim) {
        Some(name) if super::validation::display_name(name) => Ok(Some(name.into())),
        _ => {
            Err(format!("{DISPLAY_NAME} must contain 1–256 UTF-8 bytes without control characters"))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert parsed fixtures.")]
mod tests {
    use super::*;

    #[test]
    fn account_file_takes_one_admin_api_account() {
        let key = crate::store::account_key::format(&[5; 16]);
        let file = format!(
            r#"{{"account_id":"ignored","email":" test@testing.playbit.invalid ","account_key":"{key}"}}"#
        );
        let account = parse_account(file.as_bytes()).unwrap();
        assert_eq!(account.email, "test@testing.playbit.invalid");
        assert_eq!(account.account_key, key);
    }

    #[test]
    fn account_file_errors_never_quote_the_key() {
        let key = crate::store::account_key::format(&[5; 16]);
        let short = &key[..10];
        for (file, error) in [
            (format!(r#""{key}""#), "does not contain a JSON object"),
            (
                format!(r#"{{"email":"a@b.test","account_key":"{key}""#),
                "does not contain valid JSON",
            ),
            (format!(r#"{{"account_key":"{key}"}}"#), "has no \"email\" string"),
            (format!(r#"{{"email":7,"account_key":"{key}"}}"#), "has no \"email\" string"),
            (
                format!(r#"{{"email":"{key}","account_key":"{key}"}}"#),
                "has an \"email\" that is not an email address",
            ),
            (r#"{"email":"a@b.test"}"#.into(), "has no \"account_key\" string"),
            (
                format!(r#"{{"email":"a@b.test","account_key":"{short}"}}"#),
                "has an \"account_key\" that is not a Playbit account key",
            ),
            (" ".repeat(ACCOUNT_FILE_BYTES + 1), "is larger than 64 KiB"),
        ] {
            assert_eq!(parse_account(file.as_bytes()).err(), Some(error), "{error}");
        }
    }

    #[test]
    fn account_file_must_be_a_private_regular_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("account.json");
        let failure = |path: &Path, reason: &str| {
            format!("{ACCOUNT_FILE} names {}, which {reason}", path.display())
        };
        let error = read_account(&path).err().unwrap();
        assert!(error.starts_with(&failure(&path, "cannot be read: ")), "{error}");
        let key = crate::store::account_key::format(&[5; 16]);
        std::fs::write(&path, format!(r#"{{"email":"a@b.test","account_key":"{key}"}}"#)).unwrap();
        let private = "must be a regular file readable only by its owner (chmod 600)";
        for (path, mode) in [(&path, 0o644), (&path, 0o640), (&directory.path().into(), 0o700)] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(read_account(path).err(), Some(failure(path, private)));
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_account(&path).unwrap().account_key, key);
    }

    #[test]
    fn agreement_and_display_name_accept_only_valid_values() {
        assert!(!accept_agreement(None).unwrap());
        assert!(accept_agreement(Some("yes".as_ref())).unwrap());
        for value in ["", "1", "YES", "no", " yes"] {
            assert!(accept_agreement(Some(value.as_ref())).is_err(), "{value:?}");
        }
        assert_eq!(display_name(None).unwrap(), None);
        assert_eq!(display_name(Some(" Test Person ".as_ref())).unwrap().unwrap(), "Test Person");
        for value in [String::new(), " ".into(), "a\u{7}b".into(), "a".repeat(257)] {
            assert!(display_name(Some(value.as_ref())).is_err(), "{value:?}");
        }
    }
}
