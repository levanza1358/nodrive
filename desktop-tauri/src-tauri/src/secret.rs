// Password storage. Windows uses Credential Manager; other platforms keep a 0600 file inside the
// app data directory because a Secret Service daemon is not guaranteed to be running.
#[cfg(windows)]
mod store {
    const SERVICE: &str = "NoDrive";
    const USER: &str = "sync-password";

    pub fn load() -> String {
        keyring::Entry::new(SERVICE, USER)
            .ok()
            .and_then(|x| x.get_password().ok())
            .unwrap_or_default()
    }

    pub fn save(password: &str) -> Result<(), String> {
        keyring::Entry::new(SERVICE, USER)
            .map_err(|e| e.to_string())?
            .set_password(password)
            .map_err(|e| e.to_string())
    }

    pub fn delete() -> Result<(), String> {
        let entry = match keyring::Entry::new(SERVICE, USER) {
            Ok(entry) => entry,
            Err(_) => return Ok(()),
        };
        match entry.delete_credential() {
            Ok(_) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn location() -> String {
        "Windows Credential Manager".into()
    }
}

#[cfg(not(windows))]
mod store {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::path::PathBuf;

    fn path() -> PathBuf {
        crate::sync::app_dir().join("password")
    }

    pub fn load() -> String {
        std::fs::read_to_string(path())
            .map(|x| x.trim().to_string())
            .unwrap_or_default()
    }

    // save replaces the password atomically so a crash cannot leave a truncated secret behind.
    pub fn save(password: &str) -> Result<(), String> {
        let dir = crate::sync::app_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let temp = dir.join("password.tmp");
        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temp)
                .map_err(|e| e.to_string())?;
            file.write_all(password.as_bytes())
                .map_err(|e| e.to_string())?;
            file.sync_all().map_err(|e| e.to_string())?;
        }
        std::fs::rename(&temp, path()).map_err(|e| e.to_string())
    }

    pub fn delete() -> Result<(), String> {
        match std::fs::remove_file(path()) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn location() -> String {
        "a private file in the NoDrive app data folder".into()
    }
}

pub use store::{delete, load, location, save};
