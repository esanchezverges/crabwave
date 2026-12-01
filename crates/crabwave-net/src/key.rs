//! The host's persistent identity. A room ticket names the host's endpoint id, which is the
//! public half of this key, so keeping the key keeps the ticket working across sessions.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
pub use iroh::SecretKey;

/// `%APPDATA%\crabwave\host.key` on Windows; `$XDG_CONFIG_HOME/crabwave/host.key` or
/// `~/.config/crabwave/host.key` elsewhere.
pub fn default_key_path() -> Result<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute()) // as the XDG spec says: ignore relative paths
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))
    };
    let base = base.context("cannot find a config directory (APPDATA / HOME not set)")?;
    Ok(base.join("crabwave").join("host.key"))
}

/// Reads the key at `path`, creating a new one there if there is none.
pub fn load_or_create_key(path: &Path) -> Result<SecretKey> {
    match fs::read(path) {
        Ok(bytes) => {
            let Ok(bytes) = <[u8; 32]>::try_from(bytes.as_slice()) else {
                bail!(
                    "{} is not a crabwave host key (expected 32 bytes, found {}); \
                     `crabwave host --new-ticket` replaces it",
                    path.display(),
                    bytes.len()
                );
            };
            Ok(SecretKey::from_bytes(&bytes))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => new_key(path),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Replaces the key at `path` (if any) with a new one: the old ticket stops working.
pub fn new_key(path: &Path) -> Result<SecretKey> {
    let key = SecretKey::generate();
    write_private(path, &key.to_bytes())
        .with_context(|| format!("cannot write the host key to {}", path.display()))?;
    Ok(key)
}

/// Writes `bytes` to `path`, readable by the owner only on Unix (on Windows, `%APPDATA%`
/// is already private to the user). Goes through a temporary file, so a crash never
/// leaves a half-written key, and the key is never readable by others, not even briefly.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("key path has no directory")?;
    fs::create_dir_all(dir)?;
    let tmp = path.with_extension("key.tmp");
    let _ = fs::remove_file(&tmp); // left over from a crash
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("crabwave-key-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("nested").join("host.key")
    }

    #[test]
    fn key_is_created_once_then_reused_until_rotated() {
        let path = scratch("reuse");
        let first = load_or_create_key(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap().len(), 32);
        let again = load_or_create_key(&path).unwrap();
        assert_eq!(first.public(), again.public());

        let rotated = new_key(&path).unwrap();
        assert_ne!(rotated.public(), first.public());
        assert_eq!(
            load_or_create_key(&path).unwrap().public(),
            rotated.public()
        );
        assert!(!path.with_extension("key.tmp").exists());
        fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn key_file_is_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let path = scratch("mode");
        load_or_create_key(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        new_key(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn a_damaged_key_file_is_an_error_not_a_new_identity() {
        let path = scratch("damaged");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"nope").unwrap();
        let err = load_or_create_key(&path).unwrap_err().to_string();
        assert!(err.contains("--new-ticket"), "{err}");
        fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).unwrap();
    }
}
