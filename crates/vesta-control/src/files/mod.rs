//! Canonically authorized, bounded file observations under a trusted host root.
//!
//! Subjects are trusted lookup keys, not transport authentication. Paths use the
//! same conservative ASCII policy as canonical scopes; no Unicode grant is inferred.
//! Native checks reject links/reparse points and protected names, but are not a
//! handle-relative ancestor walk or same-account race-free confinement claim.
//! Mutations (`mutation`) are recoverable single-file writes/deletes/restores with
//! optimistic concurrency. Pending trash provenance is durably journaled before destructive
//! effects; failed completion is compensated only while the owned effect hash still matches.
//! Unix replacement/restore preserves permission mode bits (not ownership, ACLs, xattrs or
//! timestamps). Windows preserves the read-only attribute and refuses read-only replacement
//! or deletion; it does not copy custom ACLs or other attributes. Stages start private on Unix.
mod cleanup;
pub use cleanup::CleanupFiles;
pub(crate) mod content;
pub use content::{ContentOperation, ContentOperationFilter, content_kind_of_path};
pub(crate) mod copied_export;
mod custom_jar;
mod eula;
pub use eula::EULA_ABSENT;
mod ignore;
mod local_document;
mod offline_whitelist;
mod startup_whitelist;
pub use offline_whitelist::{OfflineWhitelistPatch, StoppedGuard};
pub use startup_whitelist::StartupWhitelistPatch;
mod mutation;
pub(crate) use mutation::mutation_admission;
pub(crate) use mutation::require_space;
pub(crate) mod native;
mod pack_root;
mod path;
mod protected;
mod remote;
pub use protected::protected_minecraft_file;
mod root;
mod sftp;
mod stream;
pub(crate) use sftp::SftpWrite;
mod upload;
mod world;
mod world_details;
pub use remote::{BulkDeleteItem, RemoteFileMutation};
pub use stream::{
    FILE_CHUNK_BYTES, FileStream, LinePage, MAX_RANGE_BYTES, MAX_TEXT_LINES, encoding_hint,
};

pub(crate) use local_document::read_local_document;
pub(crate) use local_document::{create_local_directory, validate_local_directory};
pub use mutation::{
    FileChange, MAX_FILE_INTENTS, MAX_INTENT_STAGED_BYTES, MAX_TRASH_FILE_BYTES, MAX_WRITE_BYTES,
    SPACE_RESERVE_BYTES, TrashEntry, TrashPolicy, WritePrecondition,
};
pub(crate) use native::long_spelling;
#[cfg(all(test, windows))]
pub(crate) use native::short_alias_fixture;
pub(crate) use pack_root::{PackNode, PackRoot};
pub use path::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES, RelativePath};
pub(crate) use root::{plain as plain_entry, same_directory};
pub use upload::{
    MAX_UPLOAD_CHUNK_BYTES, MAX_UPLOAD_FILE_BYTES, UploadId, UploadPolicy, UploadStatus,
};

use crate::{
    ControlError,
    identity::{self, Capability, PolicySnapshot, Resource, Subject},
};
use sha2::{Digest, Sha256};
use std::{error::Error, fmt, fs, io::Read, path::Path, time::SystemTime};
use vesta_state::{StateDatabase, StateError, TransactionError};

pub const MAX_READ_BYTES: usize = 1_048_576;
const MAX_IMAGE_PREVIEW_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_DIRECTORY_ENTRIES: usize = vesta_protocol::pack::catalogue::MAX_FILES;
/// Work bound includes hidden/unreadable entries, not just returned entries.
pub const MAX_DIRECTORY_SCAN: usize = MAX_DIRECTORY_ENTRIES + 4_096;

pub type Result<T> = std::result::Result<T, FileError>;

#[derive(Clone, Eq, PartialEq)]
pub enum FileError {
    InvalidPath,
    ProtectedPath,
    LinkedPath,
    InvalidRoot,
    NotFound,
    NotRegular,
    NotDirectory,
    TooLarge,
    /// The file is not a gzip archive, so it has no decompressed view.
    NotCompressed,
    /// The archive is corrupt or truncated; no partial view is served.
    Corrupt,
    InvalidLimit,
    Unavailable,
    /// The precondition no longer holds; carries the current SHA-256 when one exists.
    Conflict(Option<String>),
    TrashFull,
    IntentsFull,
    UploadFull,
    IdempotencyConflict,
    ConfirmationRequired,
    ConfirmationInvalid,
    InsufficientSpace,
    /// A change was applied but neither recorded nor reversed; inspect before retrying.
    RecoveryRequired(Box<FileError>),
    Control(ControlError),
    State(StateError),
    Rollback {
        primary: Box<FileError>,
        failure: StateError,
    },
}
impl FileError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidPath => "file_path_invalid",
            Self::ProtectedPath => "file_path_protected",
            Self::LinkedPath => "file_path_linked",
            Self::InvalidRoot => "file_root_invalid",
            Self::NotFound => "file_not_found",
            Self::NotRegular => "file_not_regular",
            Self::NotDirectory => "file_not_directory",
            Self::TooLarge => "file_too_large",
            Self::NotCompressed => "file_not_compressed",
            Self::Corrupt => "file_corrupt",
            Self::InvalidLimit => "file_limit_invalid",
            Self::Unavailable => "file_unavailable",
            Self::Conflict(_) => "file_conflict",
            Self::TrashFull => "file_trash_full",
            Self::IntentsFull => "file_intents_full",
            Self::ConfirmationRequired => "confirmation_required",
            Self::ConfirmationInvalid => "confirmation_invalid",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::UploadFull => "file_upload_full",
            Self::InsufficientSpace => "file_insufficient_space",
            Self::RecoveryRequired(_) => "file_recovery_required",
            Self::Control(error) => error.code(),
            Self::State(error) => error.code(),
            Self::Rollback { .. } => "rollback_failed",
        }
    }
}
impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("File operation failed")
    }
}
impl fmt::Debug for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileError")
            .field("code", &self.code())
            .finish()
    }
}
impl Error for FileError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Control(error) => Some(error),
            Self::State(error) => Some(error),
            Self::Rollback { primary, .. } | Self::RecoveryRequired(primary) => {
                Some(primary.as_ref())
            }
            _ => None,
        }
    }
}
impl From<ControlError> for FileError {
    fn from(error: ControlError) -> Self {
        Self::Control(error)
    }
}
impl From<StateError> for FileError {
    fn from(error: StateError) -> Self {
        Self::State(error)
    }
}
impl From<rusqlite::Error> for FileError {
    fn from(error: rusqlite::Error) -> Self {
        Self::State(error.into())
    }
}
impl From<TransactionError<FileError>> for FileError {
    fn from(error: TransactionError<FileError>) -> Self {
        match error {
            TransactionError::State(error) => Self::State(error),
            TransactionError::Work(error) => error,
            TransactionError::Rollback { primary, failure } => Self::Rollback {
                primary: Box::new(Self::from(*primary)),
                failure,
            },
        }
    }
}
pub(super) fn io_error(error: std::io::Error) -> FileError {
    if error.kind() == std::io::ErrorKind::NotFound {
        FileError::NotFound
    } else {
        FileError::Unavailable
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryKind {
    File,
    Directory,
}

/// Only relative portable names and metadata, never a native path or file contents.
#[derive(Clone, Eq, PartialEq)]
pub struct FileEntry {
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    pub modified_at: Option<SystemTime>,
}
impl fmt::Debug for FileEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileEntry")
            .field("kind", &self.kind)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectoryListing {
    pub entries: Vec<FileEntry>,
}

/// Owned bytes and their actual digest. This is not a pin of future on-disk bytes.
pub struct FileRead {
    bytes: Vec<u8>,
    sha256: String,
    modified_at: Option<SystemTime>,
}
impl FileRead {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
    pub fn modified_at(&self) -> Option<SystemTime> {
        self.modified_at
    }
}
impl fmt::Debug for FileRead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileRead")
            .field("bytes", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct FileBrowser {
    startup_whitelist: std::sync::Arc<startup_whitelist::StartupState>,
    content_identification: std::sync::Arc<std::sync::Mutex<content::IdentificationState>>,
    content_hash_work: std::sync::Arc<std::sync::Mutex<Option<content::HashWork>>>,
    db: StateDatabase,
    root: root::Root,
    audit: vesta_state::audit::AuditLog,
    trash_policy: TrashPolicy,
    upload_policy: UploadPolicy,
    remote_key: Option<String>,
    trash_batch: Option<String>,
    pack_effect: bool,
    remote_outcome: Option<serde_json::Value>,
    world_write: bool,
    world_sizes: std::sync::Arc<
        std::sync::Mutex<
            std::collections::HashMap<String, (std::time::Instant, world_details::Size)>,
        >,
    >,
    properties_write: bool,
    content_write: bool,
    stopped_guard: Option<std::sync::Arc<offline_whitelist::StoppedGuard>>,
    remote_deadline: Option<std::time::Instant>,
    properties_approval: Option<crate::operations::PropertiesApproval>,
    whitelist_sync: Option<crate::operations::WhitelistSyncChange>,
}
impl fmt::Debug for FileBrowser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FileBrowser[<redacted>]")
    }
}
impl FileBrowser {
    pub(crate) fn server_icon_root(&self) -> Result<Option<std::path::PathBuf>> {
        let root = self.root.resolve(None)?.path;
        match self
            .root
            .resource(&root.join(vesta_state::server_icon::FILE_NAME))
        {
            Ok(_) => Ok(Some(root)),
            Err(FileError::ProtectedPath) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The transport must authorize status access before calling this fixed-leaf read.
    pub fn game_icon(&self) -> Result<Option<Vec<u8>>> {
        let Some(root) = self.server_icon_root()? else {
            return Ok(None);
        };
        Ok(vesta_state::server_icon::user_icon(&self.db, &root)?)
    }

    pub(crate) fn reconcile_server_icon(&self, game: &Path) -> Result<()> {
        let admission = mutation::mutation_admission(self.db.directory().path())?;
        let Ok(_guard) = admission.try_lock() else {
            return Ok(());
        };
        if self.server_icon_root()?.is_some() {
            vesta_state::server_icon::reconcile(self.db.directory().path(), game)?;
        }
        Ok(())
    }

    /// Trusted host composition only. This opens no listener and grants no authority.
    /// The canonical state root is always excluded even if the host omits it.
    pub fn open(db: StateDatabase, root: &Path, protected: &[&Path]) -> Result<Self> {
        content::initialize(&db)?;
        let mut protected = protected.to_vec();
        protected.push(db.directory().path());
        let root = root::Root::open(root, &protected)?;
        Ok(Self {
            startup_whitelist: std::sync::Arc::new(startup_whitelist::StartupState::open(&db)?),
            content_identification: Default::default(),
            content_hash_work: Default::default(),
            audit: vesta_state::audit::AuditLog::new(db.clone())?,
            db,
            root,
            trash_policy: TrashPolicy::default(),
            upload_policy: UploadPolicy::default(),
            remote_key: None,
            trash_batch: None,
            pack_effect: false,
            remote_outcome: None,
            world_write: false,
            world_sizes: Default::default(),
            properties_write: false,
            content_write: false,
            stopped_guard: None,
            remote_deadline: None,
            properties_approval: None,
            whitelist_sync: None,
        })
    }

    /// Refuse provider work unless a current subject can write an eligible mod
    /// leaf. The unknown provider filename does not justify unscoped authority.
    pub(crate) fn check_content_admission(
        &self,
        subject: &Subject,
        precondition: &WritePrecondition,
    ) -> Result<()> {
        self.check_content_directory_admission(subject, precondition, "mods", ".jar")
    }
    pub(crate) fn check_content_directory_admission(
        &self,
        subject: &Subject,
        precondition: &WritePrecondition,
        directory: &str,
        suffix: &str,
    ) -> Result<()> {
        let capability = match precondition {
            WritePrecondition::Absent => Capability::FilesCreate,
            WritePrecondition::Matches(_) => Capability::FilesOverwrite,
        };
        let directory = RelativePath::parse(directory)?;
        self.db
            .read_with(|snapshot| {
                let policy = identity::policy_in(
                    snapshot.connection(),
                    self.db.server_id(),
                    self.db.clock().millis(),
                    Some(subject),
                )?;
                let check = |resource: &Resource| match policy
                    .check_any_direct_child(capability, resource, suffix)
                {
                    identity::Decision::Allow => Ok(()),
                    identity::Decision::Deny(reason) => {
                        Err(FileError::from(ControlError::forbidden(reason)))
                    }
                };
                check(&directory.resource())?;
                let checked = self.root.resolve(Some(&directory))?;
                if !checked.metadata.is_dir() {
                    return Err(FileError::NotDirectory);
                }
                check(&checked.resource)
            })
            .map_err(FileError::from)
    }

    /// Early download admission only; `write` rechecks authority in its completion
    /// transaction. This grants no durable authority across a network fetch.
    pub(crate) fn check_write_authority(
        &self,
        subject: &Subject,
        path: &RelativePath,
        precondition: &WritePrecondition,
    ) -> Result<()> {
        let capability = match precondition {
            WritePrecondition::Absent => Capability::FilesCreate,
            WritePrecondition::Matches(_) => Capability::FilesOverwrite,
        };
        self.authorized_parent(subject, path, capability)
            .map(|_| ())
    }

    pub fn with_trash_policy(mut self, policy: TrashPolicy) -> Self {
        self.trash_policy = policy;
        self
    }

    /// `None` explicitly selects the root. Returned and scanned work are bounded.
    /// Every returned child must itself pass current `files.list` scope policy.
    pub fn list(
        &self,
        subject: &Subject,
        directory: Option<&RelativePath>,
    ) -> Result<DirectoryListing> {
        self.list_with_limits(
            subject,
            directory,
            MAX_DIRECTORY_ENTRIES,
            MAX_DIRECTORY_SCAN,
        )
    }
    fn list_with_limits(
        &self,
        subject: &Subject,
        directory: Option<&RelativePath>,
        entry_limit: usize,
        scan_limit: usize,
    ) -> Result<DirectoryListing> {
        #[cfg(feature = "latency-probe")]
        let _span = vesta_state::latency_probe::Span::new("directory_listing");
        self.db
            .read_with(|snapshot| {
                let policy = identity::policy_in(
                    snapshot.connection(),
                    self.db.server_id(),
                    self.db.clock().millis(),
                    Some(subject),
                )?;
                let resource = directory
                    .map(RelativePath::resource)
                    .unwrap_or(Resource::ROOT);
                authorize(&policy, Capability::FilesList, &resource)?;
                let checked = self.root.resolve(directory)?;
                authorize(&policy, Capability::FilesList, &checked.resource)?;
                if !checked.metadata.is_dir() {
                    return Err(FileError::NotDirectory);
                }
                let mut entries = Vec::new();
                #[cfg(feature = "latency-probe")]
                vesta_state::latency_probe::count("directory_query", 0);
                let stream = fs::read_dir(&checked.path).map_err(io_error)?;
                for (scanned, entry) in stream.enumerate() {
                    if scanned >= scan_limit {
                        return Err(FileError::TooLarge);
                    }
                    let entry = entry.map_err(io_error)?;
                    let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                        continue;
                    };
                    let text = if checked.resource.is_root() {
                        name.clone()
                    } else {
                        format!("{}/{}", checked.resource.as_str(), name)
                    };
                    let Ok(relative) = RelativePath::parse(&text) else {
                        continue;
                    };
                    if !policy
                        .check(Capability::FilesList, Some(&relative.resource()))
                        .allowed()
                    {
                        continue;
                    }
                    let child = match self.root.resolve(Some(&relative)) {
                        Ok(child) => child,
                        Err(
                            FileError::NotFound
                            | FileError::LinkedPath
                            | FileError::ProtectedPath
                            | FileError::InvalidPath
                            | FileError::NotRegular,
                        ) => continue,
                        Err(error) => return Err(error),
                    };
                    if !policy
                        .check(Capability::FilesList, Some(&child.resource))
                        .allowed()
                    {
                        continue;
                    }
                    let kind = if child.metadata.is_dir() {
                        EntryKind::Directory
                    } else if child.metadata.is_file() {
                        EntryKind::File
                    } else {
                        continue;
                    };
                    if kind == EntryKind::File {
                        // File metadata alone cannot identify hard-link aliases on Windows.
                        // Inspect the actual leaf handle, without returning its contents.
                        let Ok(file) = native::open_regular(&child.path) else {
                            continue;
                        };
                        let Ok(actual) = native::actual_path(&file, &child.path) else {
                            continue;
                        };
                        let Ok(actual_resource) = self.root.resource(&actual) else {
                            continue;
                        };
                        if actual_resource != child.resource {
                            continue;
                        }
                    }
                    if entries.len() == entry_limit {
                        return Err(FileError::TooLarge);
                    }
                    let actual_name = child
                        .resource
                        .as_str()
                        .rsplit('/')
                        .next()
                        .ok_or(FileError::InvalidPath)?
                        .to_owned();
                    entries.push(FileEntry {
                        name: actual_name,
                        kind,
                        size: if kind == EntryKind::File {
                            child.metadata.len()
                        } else {
                            0
                        },
                        modified_at: child.metadata.modified().ok(),
                    });
                }
                entries.sort_by(|a, b| {
                    a.name
                        .to_ascii_lowercase()
                        .cmp(&b.name.to_ascii_lowercase())
                        .then_with(|| a.name.cmp(&b.name))
                });
                Ok(DirectoryListing { entries })
            })
            .map_err(FileError::from)
    }

    /// A fresh snapshot covers path scope checks and a bounded read of the opened
    /// regular file. Returning bytes does not create a renewable read grant.
    pub fn read(&self, subject: &Subject, path: &RelativePath, limit: usize) -> Result<FileRead> {
        self.read_with_capability(subject, path, limit, None)
    }

    pub(crate) fn read_with_capability(
        &self,
        subject: &Subject,
        path: &RelativePath,
        limit: usize,
        extra: Option<Capability>,
    ) -> Result<FileRead> {
        if limit == 0 || limit > MAX_READ_BYTES {
            return Err(FileError::InvalidLimit);
        }
        self.read_bounded(subject, path, limit, extra)
    }

    pub fn image_preview(
        &self,
        subject: &Subject,
        path: &RelativePath,
    ) -> Result<Option<(Vec<u8>, &'static str)>> {
        let file = self.read_bounded(subject, path, MAX_IMAGE_PREVIEW_BYTES, None)?;
        Ok(image_mime(&file.bytes).map(|mime| (file.bytes, mime)))
    }

    fn read_bounded(
        &self,
        subject: &Subject,
        path: &RelativePath,
        limit: usize,
        extra: Option<Capability>,
    ) -> Result<FileRead> {
        self.db
            .read_with(|snapshot| {
                let policy = identity::policy_in(
                    snapshot.connection(),
                    self.db.server_id(),
                    self.db.clock().millis(),
                    Some(subject),
                )?;
                if let Some(capability) = extra
                    && !policy.check(capability, None).allowed()
                {
                    return Err(ControlError::forbidden(identity::DenyReason::NotGranted).into());
                }
                authorize(&policy, Capability::FilesRead, &path.resource())?;
                let checked = self.root.resolve(Some(path))?;
                authorize(&policy, Capability::FilesRead, &checked.resource)?;
                if !checked.metadata.is_file() {
                    return Err(FileError::NotRegular);
                }
                let file = native::open_regular(&checked.path)?;
                let actual = native::actual_path(&file, &checked.path)?;
                let resource = self.root.resource(&actual)?;
                authorize(&policy, Capability::FilesRead, &resource)?;
                let metadata = file.metadata().map_err(io_error)?;
                if metadata.len() > limit as u64 {
                    return Err(FileError::TooLarge);
                }
                let mut bytes = Vec::new();
                file.take(limit as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(io_error)?;
                if bytes.len() > limit {
                    return Err(FileError::TooLarge);
                }
                let sha256 = hex::encode(Sha256::digest(&bytes));
                Ok(FileRead {
                    bytes,
                    sha256,
                    modified_at: metadata.modified().ok(),
                })
            })
            .map_err(FileError::from)
    }
}
fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        _ => None,
    }
}

fn authorize(policy: &PolicySnapshot, capability: Capability, resource: &Resource) -> Result<()> {
    match policy.check(capability, Some(resource)) {
        identity::Decision::Allow => Ok(()),
        identity::Decision::Deny(reason) => Err(ControlError::forbidden(reason).into()),
    }
}

#[cfg(test)]
mod tests;
