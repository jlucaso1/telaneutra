//! Credential storage: a trait so the platform keychain can slot in, plus
//! the documented fallback — a `0600` file in the app data directory.
//!
//! Only the `authKey` (with the user id/email it belongs to) is ever
//! stored. The password is never stored, here or anywhere else.

use std::fmt;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::types::AuthKey;

/// What persists between runs. `Debug` redacts the key.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredAuth {
    pub user_id: String,
    pub email: Option<String>,
    pub auth_key: AuthKey,
}

impl fmt::Debug for StoredAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredAuth")
            .field("user_id", &self.user_id)
            .field("email", &self.email)
            .field("auth_key", &self.auth_key)
            .finish()
    }
}

/// Platform credential storage (OS keychain in production, file fallback,
/// memory in tests).
pub trait Storage: Send + Sync {
    fn load(&self) -> Result<Option<StoredAuth>>;
    fn save(&self, auth: &StoredAuth) -> Result<()>;
    /// Delete any stored credential. Must succeed when nothing is stored:
    /// logout calls this unconditionally.
    fn clear(&self) -> Result<()>;
}

/// In-memory storage. For tests and for a session that must not persist.
#[derive(Debug, Default)]
pub struct MemoryStorage {
    inner: Mutex<Option<StoredAuth>>,
}

impl MemoryStorage {
    pub fn new() -> MemoryStorage {
        MemoryStorage::default()
    }
}

impl Storage for MemoryStorage {
    fn load(&self) -> Result<Option<StoredAuth>> {
        Ok(self
            .inner
            .lock()
            .map_err(|_| Error::Storage {
                kind: std::io::ErrorKind::Other,
            })?
            .clone())
    }

    fn save(&self, auth: &StoredAuth) -> Result<()> {
        *self.inner.lock().map_err(|_| Error::Storage {
            kind: std::io::ErrorKind::Other,
        })? = Some(auth.clone());
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        *self.inner.lock().map_err(|_| Error::Storage {
            kind: std::io::ErrorKind::Other,
        })? = None;
        Ok(())
    }
}

/// `0600` JSON file fallback for when no OS keychain is available.
///
/// Writes are atomic (temp file in the same directory + rename) and the
/// temp file is created `0600` from the start, so the key never exists in
/// a world-readable file, not even briefly. A pre-existing file with
/// broader permissions is tightened to `0600` on load. The parent
/// directory is created `0700` when missing.
#[derive(Debug, Clone)]
pub struct FileStorage {
    path: PathBuf,
}

impl FileStorage {
    pub fn new(path: impl Into<PathBuf>) -> FileStorage {
        FileStorage { path: path.into() }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

fn io_error(err: std::io::Error) -> Error {
    Error::Storage { kind: err.kind() }
}

#[cfg(unix)]
fn restrict(path: &std::path::Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(io_error)
}

#[cfg(not(unix))]
fn restrict(_path: &std::path::Path, _mode: u32) -> Result<()> {
    // No POSIX modes; rely on the user profile ACL of the app data dir.
    Ok(())
}

impl Storage for FileStorage {
    fn load(&self) -> Result<Option<StoredAuth>> {
        // Refuse a symlinked credential file: following it would read (and
        // chmod) whatever it points at.
        match std::fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
                return Err(Error::StorageCorrupt);
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(io_error(err)),
        }
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(io_error(err)),
        };
        // Tighten a file someone else (or an older build) left readable.
        restrict(&self.path, 0o600)?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| Error::StorageCorrupt)?;
        let object = value.as_object().ok_or(Error::StorageCorrupt)?;
        let user_id = object
            .get("userId")
            .and_then(Value::as_str)
            .ok_or(Error::StorageCorrupt)?
            .to_owned();
        let auth_key = object
            .get("authKey")
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty())
            .ok_or(Error::StorageCorrupt)?
            .to_owned();
        let email = object
            .get("email")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(Some(StoredAuth {
            user_id,
            email,
            auth_key: AuthKey::new(auth_key),
        }))
    }

    fn save(&self, auth: &StoredAuth) -> Result<()> {
        let mut object = Map::new();
        object.insert("userId".to_owned(), Value::from(auth.user_id.as_str()));
        if let Some(email) = &auth.email {
            object.insert("email".to_owned(), Value::from(email.as_str()));
        }
        object.insert("authKey".to_owned(), Value::from(auth.auth_key.as_str()));
        let bytes = serde_json::to_vec(&Value::Object(object)).map_err(|_| Error::Storage {
            kind: std::io::ErrorKind::InvalidData,
        })?;

        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let existed = parent.exists();
            std::fs::create_dir_all(parent).map_err(io_error)?;
            if !existed {
                restrict(parent, 0o700)?;
            }
        }
        let tmp = self.path.with_extension("tmp");
        write_private(&tmp, &bytes)?;
        std::fs::rename(&tmp, &self.path).map_err(|err| {
            let _ = std::fs::remove_file(&tmp);
            io_error(err)
        })?;
        // Best-effort durability of the rename itself.
        #[cfg(unix)]
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty())
            && let Ok(dir) = std::fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        restrict(&self.path, 0o600)
    }

    fn clear(&self) -> Result<()> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(io_error(err)),
        }
    }
}

#[cfg(unix)]
fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true).mode(0o600);
    // O_NOFOLLOW: a pre-planted symlink at the predictable temp path must
    // fail the save, not redirect the key into its target.
    #[cfg(target_os = "linux")]
    options.custom_flags(0o400000);
    #[cfg(target_os = "macos")]
    options.custom_flags(0x0100);
    let mut file = options.open(path).map_err(io_error)?;
    // A leftover temp file may carry broader permissions; mode() only
    // applies at creation, so tighten explicitly before writing the key.
    restrict(path, 0o600)?;
    file.write_all(bytes).map_err(io_error)?;
    file.sync_all().map_err(io_error)
}

#[cfg(not(unix))]
fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes).map_err(io_error)
}
