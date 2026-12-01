//! The host's persistent identity, kept in the config directory:
//!
//! - `host.key`: the endpoint's secret key. The ticket names its public half (the endpoint
//!   id), so keeping it keeps the ticket's address working across sessions.
//! - `room.secret`: a random 128-bit secret, also in the ticket. Joiners must present it,
//!   so a ticket can be revoked (`--new-secret`) without changing the endpoint id.
//! - `host.lock`: held while a host runs, so two hosts never share one identity.
//!
//! Files are owner-only on Unix (0600 in a 0700 directory) and refused if others can
//! read them.

use std::fmt;
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
pub use iroh::SecretKey;

const KEY_FILE: &str = "host.key";
const SECRET_FILE: &str = "room.secret";
const LOCK_FILE: &str = "host.lock";

/// The room secret from the ticket. Compared in constant time; never printed by `Debug`.
#[derive(Clone)]
pub struct RoomSecret([u8; 16]);

impl RoomSecret {
    pub fn generate() -> Self {
        // A fresh ed25519 seed comes from the OS CSPRNG (via iroh), which saves a direct
        // dependency on a random number crate for 16 bytes.
        let seed = SecretKey::generate().to_bytes();
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&seed[..16]);
        Self(bytes)
    }

    /// 32 lowercase hex characters, as in `hello` and the ticket.
    pub fn to_hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Parses exactly 32 lowercase hex characters.
    pub fn from_hex(s: &str) -> Option<Self> {
        let s = s.as_bytes();
        if s.len() != 32 {
            return None;
        }
        let nibble = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        };
        let mut bytes = [0; 16];
        let (pairs, _) = s.as_chunks::<2>(); // length checked above: no remainder
        for (byte, [hi, lo]) in bytes.iter_mut().zip(pairs) {
            *byte = nibble(*hi)? << 4 | nibble(*lo)?;
        }
        Some(Self(bytes))
    }

    /// Equality that takes the same time wherever the first difference is, so a joiner
    /// can't guess the secret byte by byte from response times.
    pub fn ct_eq(&self, other: &Self) -> bool {
        let diff = self
            .0
            .iter()
            .zip(&other.0)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b));
        std::hint::black_box(diff) == 0
    }
}

impl PartialEq for RoomSecret {
    fn eq(&self, other: &Self) -> bool {
        self.ct_eq(other)
    }
}

impl Eq for RoomSecret {}

impl fmt::Debug for RoomSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RoomSecret(..)")
    }
}

/// What to replace when loading the host's identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rotate {
    Nothing,
    /// A new room secret: old tickets stop working, the endpoint id stays.
    Secret,
    /// A new key and secret: a completely new ticket.
    All,
}

/// Everything [`host`](crate::host) needs to be the same room as last time.
pub struct HostKeys {
    pub key: SecretKey,
    pub secret: RoomSecret,
    /// Held for as long as the room is open (see [`load_host_keys`]).
    pub(crate) lock: Option<File>,
}

impl HostKeys {
    /// A one-off identity, not stored anywhere (tests, throwaway rooms).
    pub fn ephemeral() -> Self {
        Self {
            key: SecretKey::generate(),
            secret: RoomSecret::generate(),
            lock: None,
        }
    }
}

/// `%LOCALAPPDATA%\crabwave` on Windows (machine-local: not synced to other PCs by a roaming
/// profile); `$XDG_CONFIG_HOME/crabwave` or `~/.config/crabwave` elsewhere.
pub fn default_config_dir() -> Result<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute()) // as the XDG spec says: ignore relative paths
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))
    };
    let base = base.context("cannot find a config directory (LOCALAPPDATA / HOME not set)")?;
    Ok(base.join("crabwave"))
}

/// Loads the host identity from `dir`, creating what is missing and replacing what `rotate`
/// says. Fails if another host is running with the same identity (two endpoints with one
/// id would fight over the relay and address lookup, and joiners would land on either).
pub fn load_host_keys(dir: &Path, rotate: Rotate) -> Result<HostKeys> {
    create_private_dir(dir)
        .with_context(|| format!("cannot create the config directory {}", dir.display()))?;
    let lock = lock(&dir.join(LOCK_FILE))?;
    let key_path = dir.join(KEY_FILE);
    let key = if rotate == Rotate::All {
        new_file(&key_path, &SecretKey::generate().to_bytes())?
    } else {
        load_or_create(&key_path, || SecretKey::generate().to_bytes())?
    };
    let secret_path = dir.join(SECRET_FILE);
    let secret = if rotate == Rotate::Nothing {
        load_or_create(&secret_path, || RoomSecret::generate().0)?
    } else {
        new_file(&secret_path, &RoomSecret::generate().0)?
    };
    Ok(HostKeys {
        key: SecretKey::from_bytes(&key),
        secret: RoomSecret(secret),
        lock: Some(lock),
    })
}

fn lock(path: &Path) -> Result<File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => bail!(
            "another crabwave host is already running with this identity ({}); \
             close it first (one key can't host two rooms at once)",
            path.display()
        ),
        Err(TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("cannot lock {}", path.display()))
        }
    }
}

/// Reads the `N`-byte file at `path`, or creates it with `fresh()`.
fn load_or_create<const N: usize>(path: &Path, fresh: impl FnOnce() -> [u8; N]) -> Result<[u8; N]> {
    match fs::read(path) {
        Ok(bytes) => {
            check_private(path)?;
            let Ok(bytes) = <[u8; N]>::try_from(bytes.as_slice()) else {
                bail!(
                    "{} is damaged (expected {N} bytes, found {}); \
                     `crabwave host --new-ticket` replaces it",
                    path.display(),
                    bytes.len()
                );
            };
            Ok(bytes)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => new_file(path, &fresh()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn new_file<const N: usize>(path: &Path, bytes: &[u8; N]) -> Result<[u8; N]> {
    write_private(path, bytes).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(*bytes)
}

/// Refuses a secret file other users could read or change: someone who can read it can
/// impersonate the host or join without a ticket. Refusing (rather than silently fixing
/// the mode) tells the user it was exposed.
fn check_private(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode();
        if mode & 0o077 != 0 {
            bail!(
                "{} can be read or changed by other users (mode {:o}); \
                 fix it with `chmod 600 {}`, or replace it with `crabwave host --new-ticket` \
                 if someone may have copied it",
                path.display(),
                mode & 0o777,
                path.display()
            );
        }
    }
    let _ = path;
    Ok(())
}

/// Creates `dir` (and missing parents) owner-only on Unix. On Windows the per-user
/// `%LOCALAPPDATA%` is already private.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Writes `bytes` to `path`, readable by the owner only on Unix. Goes through a temporary
/// file, so a crash never leaves a half-written file, and the data is never readable by
/// others, not even briefly.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no directory")?;
    create_private_dir(dir)?;
    let tmp = path.with_extension("tmp");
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

    /// A fresh, not yet existing config dir, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("crabwave-key-test-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            Self(root)
        }

        fn dir(&self) -> PathBuf {
            self.0.join("nested").join("crabwave")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn load(dir: &Path, rotate: Rotate) -> HostKeys {
        load_host_keys(dir, rotate).unwrap()
    }

    #[test]
    fn identity_is_created_once_then_reused() {
        let s = Scratch::new("reuse");
        let first = load(&s.dir(), Rotate::Nothing);
        drop(first.lock);
        assert_eq!(fs::read(s.dir().join(KEY_FILE)).unwrap().len(), 32);
        assert_eq!(fs::read(s.dir().join(SECRET_FILE)).unwrap().len(), 16);
        let again = load(&s.dir(), Rotate::Nothing);
        assert_eq!(first.key.public(), again.key.public());
        assert_eq!(first.secret, again.secret);
    }

    #[test]
    fn rotating_the_secret_keeps_the_endpoint_id() {
        let s = Scratch::new("rotate");
        let first = load(&s.dir(), Rotate::Nothing);
        drop(first.lock);
        let secret = load(&s.dir(), Rotate::Secret);
        assert_eq!(secret.key.public(), first.key.public());
        assert_ne!(secret.secret, first.secret);
        drop(secret.lock);
        let all = load(&s.dir(), Rotate::All);
        assert_ne!(all.key.public(), first.key.public());
        assert_ne!(all.secret, secret.secret);
        drop(all.lock);
        let reloaded = load(&s.dir(), Rotate::Nothing);
        assert_eq!(reloaded.key.public(), all.key.public());
        assert_eq!(reloaded.secret, all.secret);
        assert!(!s.dir().join("host.tmp").exists());
    }

    #[test]
    fn two_hosts_cannot_share_one_identity() {
        let s = Scratch::new("lock");
        let first = load(&s.dir(), Rotate::Nothing);
        let err = load_host_keys(&s.dir(), Rotate::Nothing)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("already running"), "{err}");
        drop(first);
        load(&s.dir(), Rotate::Nothing);
    }

    #[cfg(unix)]
    #[test]
    fn files_and_dir_are_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let s = Scratch::new("mode");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let keys = load(&s.dir(), Rotate::Nothing);
        assert_eq!(mode(&s.dir()), 0o700);
        for file in [KEY_FILE, SECRET_FILE, LOCK_FILE] {
            assert_eq!(mode(&s.dir().join(file)), 0o600, "{file}");
        }
        drop(keys);
        load(&s.dir(), Rotate::All);
        for file in [KEY_FILE, SECRET_FILE] {
            assert_eq!(mode(&s.dir().join(file)), 0o600, "{file} after rotation");
        }
    }

    #[cfg(unix)]
    #[test]
    fn files_others_can_read_are_refused() {
        use std::os::unix::fs::PermissionsExt;
        let s = Scratch::new("exposed");
        drop(load(&s.dir(), Rotate::Nothing));
        for file in [KEY_FILE, SECRET_FILE] {
            let path = s.dir().join(file);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            let err = load_host_keys(&s.dir(), Rotate::Nothing)
                .err()
                .unwrap()
                .to_string();
            assert!(err.contains("chmod 600"), "{err}");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        drop(load(&s.dir(), Rotate::Nothing));
    }

    #[test]
    fn a_damaged_file_is_an_error_not_a_new_identity() {
        let s = Scratch::new("damaged");
        drop(load(&s.dir(), Rotate::Nothing));
        fs::remove_file(s.dir().join(KEY_FILE)).unwrap();
        write_private(&s.dir().join(KEY_FILE), b"nope").unwrap();
        let err = load_host_keys(&s.dir(), Rotate::Nothing)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("--new-ticket"), "{err}");
        // `--new-ticket` recovers.
        load(&s.dir(), Rotate::All);
    }

    #[test]
    fn secrets_roundtrip_through_hex_and_compare_in_constant_time() {
        let a = RoomSecret::generate();
        assert_eq!(a.to_hex().len(), 32);
        assert!(RoomSecret::from_hex(&a.to_hex()).unwrap().ct_eq(&a));
        assert!(!RoomSecret::generate().ct_eq(&a), "random secrets differ");
        // Every single-bit difference, at any position, is caught.
        for i in 0..16 {
            for bit in 0..8 {
                let mut b = a.clone();
                b.0[i] ^= 1 << bit;
                assert!(!a.ct_eq(&b));
            }
        }
        for bad in ["", "abc", &"0".repeat(31), &"0".repeat(33), &"G".repeat(32)] {
            assert!(RoomSecret::from_hex(bad).is_none(), "{bad:?}");
        }
        assert!(
            RoomSecret::from_hex(&"AB".repeat(16)).is_none(),
            "lowercase only"
        );
        assert_eq!(format!("{a:?}"), "RoomSecret(..)", "never printed");
    }
}
