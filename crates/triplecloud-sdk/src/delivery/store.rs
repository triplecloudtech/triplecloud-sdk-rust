//! The state directory: the last good bundle and the key list it verifies with.

use std::{
    fs::{self, File},
    io::{self, ErrorKind, Write as _},
    path::{Path, PathBuf},
};

use prost::Message as _;
use tokio::task::spawn_blocking;

use super::Refusal;
use crate::wire::SignedBundle;

/// The file holding the last good `SignedBundle`, encoded exactly as it was verified.
pub const BUNDLE_FILE: &str = "bundle.pb";
/// The file holding the body of the last `200` of `GET /sdk/v1/signing-keys`, as served.
pub const SIGNING_KEYS_FILE: &str = "signing-keys.json";

/// The state directory. Each file is written atomically (to `<name>.tmp`, synced, then renamed
/// over the target), so a reader sees a whole old file or a whole new one. The keys are written
/// before the bundle, so a stored bundle's key is already stored.
pub(super) struct BundleStore {
    dir: PathBuf,
}

/// The bytes of both files of a directory, undecoded.
pub(super) struct StoredBundle {
    pub(super) bundle: Vec<u8>,
    pub(super) signing_keys: Vec<u8>,
}

impl BundleStore {
    pub(super) const fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Both files; `None` when both are absent, [`Refusal::IncompleteDisk`] when one is, and
    /// [`Refusal::UnreadableDisk`] when one cannot be read.
    pub(super) async fn load(&self) -> Result<Option<StoredBundle>, Refusal> {
        let dir = self.dir.clone();
        spawn_blocking(move || {
            let bundle = Self::read_if_present(&dir.join(BUNDLE_FILE))?;
            let signing_keys = Self::read_if_present(&dir.join(SIGNING_KEYS_FILE))?;
            match (bundle, signing_keys) {
                (None, None) => Ok(None),
                (Some(bundle), Some(signing_keys)) => Ok(Some(StoredBundle {
                    bundle,
                    signing_keys,
                })),
                (Some(_), None) | (None, Some(_)) => Err(Refusal::IncompleteDisk),
            }
        })
        .await
        .unwrap_or(Err(Refusal::UnreadableDisk))
    }

    /// Replace [`SIGNING_KEYS_FILE`] with `body`.
    pub(super) async fn write_signing_keys(&self, body: Vec<u8>) -> io::Result<()> {
        self.write_atomically(SIGNING_KEYS_FILE, body).await
    }

    /// Replace [`BUNDLE_FILE`] with `envelope`'s encoding.
    pub(super) async fn write_bundle(&self, envelope: &SignedBundle) -> io::Result<()> {
        self.write_atomically(BUNDLE_FILE, envelope.encode_to_vec())
            .await
    }

    async fn write_atomically(&self, name: &'static str, contents: Vec<u8>) -> io::Result<()> {
        let dir = self.dir.clone();
        spawn_blocking(move || {
            fs::create_dir_all(&dir)?;
            let staging = dir.join(format!("{name}.tmp"));
            let mut file = File::create(&staging)?;
            file.write_all(&contents)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&staging, dir.join(name))
        })
        .await
        .map_err(io::Error::other)?
    }

    fn read_if_present(path: &Path) -> Result<Option<Vec<u8>>, Refusal> {
        match fs::read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err(Refusal::UnreadableDisk),
        }
    }
}
