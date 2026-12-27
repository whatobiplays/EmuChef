//! Safe single-file persistence for typed App Definition documents.
//!
//! Opened bytes and filesystem identity stay together so a save can detect an
//! external replacement or edit before publishing a new canonical document.

#[cfg(unix)]
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(windows)]
use std::path::Component;
use std::path::{Path, PathBuf};
#[cfg(all(test, unix))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;
#[cfg(all(test, unix))]
use std::time::UNIX_EPOCH;

use crate::app_definition_admission::{
    verify_admission_snapshot, AdmissionPublishKind, AppDefinitionSaveAdmission,
    GeneratedAppPairSnapshot,
};
use crate::authored_models::{emit_app_definition_yaml, AppDefinitionV1};
use crate::catalog_change::{
    CatalogChangeCoordinator, OperationPhase, OperationRecord, PublicationGuard,
};
use sha2::{Digest, Sha256};

static APP_DEFINITION_PUBLISH_LOCK: Mutex<()> = Mutex::new(());
#[cfg(all(test, unix))]
static NEXT_GENERATED_PAIR_OPERATION: AtomicU64 = AtomicU64::new(1);

/// A file revision contains its canonical path, original bytes, and identity.
///
/// The raw bytes are kept independently of any parsed or canonical YAML so a
/// later save can distinguish the file that was opened from an external edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenedAppDefinitionFile {
    pub(crate) path: PathBuf,
    pub(crate) bytes: Vec<u8>,
    pub(crate) identity: FileIdentity,
}

impl OpenedAppDefinitionFile {
    /// Return the canonical path of the file captured from disk.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the exact bytes captured when the file was opened or saved.
    pub fn raw_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Return the filesystem identity captured with the file bytes.
    pub fn identity(&self) -> &FileIdentity {
        &self.identity
    }

    /// Build the placeholder revision for a generated catalog file that does
    /// not exist yet.
    ///
    /// The placeholder carries no bytes or trusted identity. Publication
    /// verifies that the destination is still absent before writing, so the
    /// placeholder is never compared against captured disk state.
    pub(crate) fn absent_destination(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            bytes: Vec::new(),
            identity: FileIdentity::absent(),
        }
    }
}

/// Filesystem identity used with exact bytes to detect replacement and edits,
/// including changes to the Unix permission bits preserved during replacement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    length: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    permission_mode: u32,
}

impl FileIdentity {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                length: metadata.len(),
                modified: metadata.modified().ok(),
                device: metadata.dev(),
                inode: metadata.ino(),
                permission_mode: metadata.mode() & 0o7777,
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                length: metadata.len(),
                modified: metadata.modified().ok(),
            }
        }
    }

    /// Build the placeholder identity used by a not-yet-created destination.
    fn absent() -> Self {
        #[cfg(unix)]
        {
            Self {
                length: 0,
                modified: None,
                device: 0,
                inode: 0,
                permission_mode: 0,
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                length: 0,
                modified: None,
            }
        }
    }
}

/// An actionable failure returned by App Definition admission or publication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppDefinitionPersistenceError {
    pub code: String,
    pub message: String,
    pub path: Option<PathBuf>,
}

impl AppDefinitionPersistenceError {
    pub(crate) fn new(code: &str, message: impl Into<String>, path: Option<&Path>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            path: path.map(Path::to_path_buf),
        }
    }

    pub(crate) fn io(
        code: &str,
        message: &str,
        path: &Path,
        error: impl std::fmt::Display,
    ) -> Self {
        Self::new(code, format!("{message}: {error}"), Some(path))
    }
}

impl std::fmt::Display for AppDefinitionPersistenceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for AppDefinitionPersistenceError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileSnapshot {
    pub(crate) path: PathBuf,
    pub(crate) bytes: Vec<u8>,
    pub(crate) identity: FileIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CatalogDirectorySnapshot {
    pub(crate) path: PathBuf,
    pub(crate) identity: DirectoryIdentity,
    pub(crate) files: Vec<FileSnapshot>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DirectoryIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl DirectoryIdentity {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            Self {}
        }
    }
}

/// Capture the exact bytes and current identity of an opened regular file.
///
/// Symbolic links and non-file destinations are rejected so the saved path
/// cannot change meaning by following a link outside its original boundary.
pub fn capture_opened_app_definition_file(
    path: impl AsRef<Path>,
) -> Result<OpenedAppDefinitionFile, AppDefinitionPersistenceError> {
    let snapshot = capture_file_snapshot(path.as_ref())?;
    Ok(OpenedAppDefinitionFile {
        path: snapshot.path,
        bytes: snapshot.bytes,
        identity: snapshot.identity,
    })
}

/// Capture a regular file without reading more than `maximum_bytes + 1` bytes.
///
/// The extra byte distinguishes an exact-limit file from a file that grows
/// beyond the limit after its initial metadata check. Filesystem identity is
/// checked before and after the bounded read just as it is for ordinary
/// App Definition captures.
pub(crate) fn capture_opened_app_definition_file_bounded(
    path: impl AsRef<Path>,
    maximum_bytes: usize,
) -> Result<OpenedAppDefinitionFile, AppDefinitionPersistenceError> {
    let snapshot = capture_file_snapshot_with_limit(path.as_ref(), Some(maximum_bytes))?;
    Ok(OpenedAppDefinitionFile {
        path: snapshot.path,
        bytes: snapshot.bytes,
        identity: snapshot.identity,
    })
}

/// Capture a catalog file beneath an opened root without following symlinked
/// path components. The relative path is walked with directory descriptors so
/// an ancestor cannot redirect the read outside its authorized tree.
#[cfg(unix)]
pub(crate) fn capture_opened_app_definition_file_bounded_under_root(
    root: impl AsRef<Path>,
    relative_path: impl AsRef<Path>,
    maximum_bytes: usize,
) -> Result<OpenedAppDefinitionFile, AppDefinitionPersistenceError> {
    capture_opened_app_definition_file_bounded_under_root_using(
        root.as_ref(),
        relative_path.as_ref(),
        maximum_bytes,
        open_catalog_root,
        || {},
    )
}

#[cfg(unix)]
fn capture_opened_app_definition_file_bounded_under_root_using(
    root: &Path,
    relative_path: impl AsRef<Path>,
    maximum_bytes: usize,
    open_root: impl FnOnce(&Path) -> Result<File, AppDefinitionPersistenceError>,
    after_read: impl FnOnce(),
) -> Result<OpenedAppDefinitionFile, AppDefinitionPersistenceError> {
    let relative_path = relative_path.as_ref();
    let candidate_path = root.join(relative_path);
    let root_metadata = fs::metadata(root).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "An authored catalog root could not be inspected",
            root,
            error,
        )
    })?;
    if !root_metadata.is_dir() {
        return Err(AppDefinitionPersistenceError::new(
            "app_definition_path_invalid",
            "An authored catalog root must be directory.",
            Some(root),
        ));
    }
    let root_identity = FileIdentity::from_metadata(&root_metadata);
    let canonical_root = fs::canonicalize(root).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "An authored catalog root could not be canonicalized",
            root,
            error,
        )
    })?;
    let mut components = relative_path.components().peekable();
    let mut parent = open_root(&canonical_root)?;
    let opened_root = parent.metadata().map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "An authored catalog root identity could not be read",
            &canonical_root,
            error,
        )
    })?;
    if !opened_root.is_dir() {
        return Err(AppDefinitionPersistenceError::new(
            "app_definition_path_invalid",
            "An authored catalog root must be directory.",
            Some(&canonical_root),
        ));
    }
    if FileIdentity::from_metadata(&opened_root) != root_identity {
        return Err(stale_file(&canonical_root));
    }

    let mut final_name = None;
    let mut intermediate_directories = Vec::new();
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            return Err(AppDefinitionPersistenceError::new(
                "app_definition_path_invalid",
                "A catalog file path must remain beneath its authored root.",
                Some(&candidate_path),
            ));
        };
        if components.peek().is_some() {
            let child = open_child_at(&parent, name, true, &candidate_path)?;
            let metadata = child.metadata().map_err(|error| {
                AppDefinitionPersistenceError::io(
                    "app_definition_file_unavailable",
                    "A catalog directory identity could not be read",
                    &candidate_path,
                    error,
                )
            })?;
            if !metadata.is_dir() {
                return Err(stale_file(&candidate_path));
            }
            intermediate_directories.push((
                name.to_os_string(),
                DirectoryIdentity::from_metadata(&metadata),
            ));
            parent = child;
        } else {
            final_name = Some(name.to_os_string());
        }
    }
    let final_name = final_name.ok_or_else(|| {
        AppDefinitionPersistenceError::new(
            "app_definition_path_invalid",
            "A catalog file path must name a file beneath its authored root.",
            Some(&candidate_path),
        )
    })?;
    let mut file = open_child_at(&parent, &final_name, false, &candidate_path)?;
    let before = file.metadata().map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "A catalog file identity could not be read",
            &candidate_path,
            error,
        )
    })?;
    if !before.is_file() {
        return Err(AppDefinitionPersistenceError::new(
            "app_definition_path_invalid",
            "A catalog template path must identify a regular file.",
            Some(&candidate_path),
        ));
    }
    if before.len() > maximum_bytes as u64 {
        return Err(file_too_large(&candidate_path));
    }
    let before_identity = FileIdentity::from_metadata(&before);
    let (bytes, exceeded_limit) = match read_bounded(&mut file, maximum_bytes) {
        Ok(bytes) => (bytes, false),
        Err(BoundedReadError::TooLarge) => (Vec::new(), true),
        Err(BoundedReadError::Io(error)) => {
            return Err(AppDefinitionPersistenceError::io(
                "app_definition_file_unavailable",
                "A catalog file could not be read",
                &candidate_path,
                error,
            ));
        }
    };
    after_read();
    let after = file.metadata().map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "A catalog file identity could not be rechecked",
            &candidate_path,
            error,
        )
    })?;
    if exceeded_limit || after.len() > maximum_bytes as u64 {
        return Err(file_too_large(&candidate_path));
    }
    if FileIdentity::from_metadata(&after) != before_identity {
        return Err(stale_file(&candidate_path));
    }
    // Confirm the path still names the same root after the read.
    let current_root =
        open_catalog_root(&canonical_root).map_err(|_| stale_file(&canonical_root))?;
    let current_root_metadata = current_root
        .metadata()
        .map_err(|_| stale_file(&canonical_root))?;
    if !current_root_metadata.is_dir()
        || FileIdentity::from_metadata(&current_root_metadata) != root_identity
    {
        return Err(stale_file(&canonical_root));
    }
    // An open directory descriptor remains usable after its directory is moved.
    // Rewalking from the current root verifies the authored path still reaches
    // the same admitted directory chain at this check.
    let mut current_parent = current_root;
    for (name, admitted_identity) in &intermediate_directories {
        let child = open_child_at(&current_parent, name, true, &candidate_path)
            .map_err(|_| stale_file(&candidate_path))?;
        let metadata = child.metadata().map_err(|_| stale_file(&candidate_path))?;
        let current_identity = DirectoryIdentity::from_metadata(&metadata);
        if !metadata.is_dir() || &current_identity != admitted_identity {
            return Err(stale_file(&candidate_path));
        }
        current_parent = child;
    }
    let current_path_file = open_child_at(&current_parent, &final_name, false, &candidate_path)
        .map_err(|_| stale_file(&candidate_path))?;
    let current_path = current_path_file
        .metadata()
        .map_err(|_| stale_file(&candidate_path))?;
    if current_path.len() > maximum_bytes as u64 {
        return Err(file_too_large(&candidate_path));
    }
    if FileIdentity::from_metadata(&current_path) != before_identity {
        return Err(stale_file(&candidate_path));
    }
    Ok(OpenedAppDefinitionFile {
        path: canonical_root.join(relative_path),
        bytes,
        identity: before_identity,
    })
}

/// Walk the canonical root from `/` one component at a time. Each descriptor
/// stays bound to its opened directory, and `open_child_at` rejects symlinks.
#[cfg(unix)]
fn open_catalog_root(canonical_root: &Path) -> Result<File, AppDefinitionPersistenceError> {
    let mut parent = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open("/")
        .map_err(|error| {
            AppDefinitionPersistenceError::io(
                "app_definition_file_unavailable",
                "The filesystem root could not be opened",
                canonical_root,
                error,
            )
        })?;
    let mut components = canonical_root.components().peekable();
    while let Some(component) = components.next() {
        match component {
            std::path::Component::RootDir => {}
            std::path::Component::Normal(name) => {
                let is_final = components.peek().is_none();
                parent = open_child_at(&parent, name, !is_final, canonical_root)?;
            }
            _ => {
                return Err(AppDefinitionPersistenceError::new(
                    "app_definition_path_invalid",
                    "An authored catalog root must be a canonical absolute directory path.",
                    Some(canonical_root),
                ));
            }
        }
    }
    Ok(parent)
}

#[cfg(unix)]
fn open_child_at(
    parent: &File,
    name: &std::ffi::OsStr,
    directory: bool,
    candidate_path: &Path,
) -> Result<File, AppDefinitionPersistenceError> {
    let name = CString::new(name.as_bytes()).map_err(|_| {
        AppDefinitionPersistenceError::new(
            "app_definition_path_invalid",
            "A catalog file path contains an invalid component.",
            Some(candidate_path),
        )
    })?;
    let mut flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    if directory {
        flags |= libc::O_DIRECTORY;
    }
    // SAFETY: `parent` is a live directory descriptor and `name` is a
    // NUL-terminated component. The returned descriptor is owned below.
    let descriptor = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if descriptor < 0 {
        let error = io::Error::last_os_error();
        return Err(AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "A catalog path component could not be opened without following links",
            candidate_path,
            error,
        ));
    }
    // SAFETY: `openat` returned a new owned descriptor.
    Ok(unsafe { File::from_raw_fd(descriptor) })
}

/// Capture a catalog file through held, no-follow Windows directory handles.
/// The byte limit, opened file identity, and current path binding are checked
/// before the captured contents are returned to a caller.
/// The supplied root is observed before canonicalization, and the later
/// no-follow root walk must resolve to that same directory identity.
#[cfg(windows)]
pub(crate) fn capture_opened_app_definition_file_bounded_under_root(
    root: impl AsRef<Path>,
    relative_path: impl AsRef<Path>,
    maximum_bytes: usize,
) -> Result<OpenedAppDefinitionFile, AppDefinitionPersistenceError> {
    use crate::executor::copy_commit::{
        open_absolute_directory_nofollow_windows, open_child_directory_windows,
        open_child_file_windows, windows_file_identity,
    };

    let root = root.as_ref();
    let relative_path = relative_path.as_ref();
    let candidate_path = root.join(relative_path);
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let mut root_options = fs::OpenOptions::new();
    root_options
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    let observed_root = root_options.open(root).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "An authored catalog root could not be inspected",
            root,
            error,
        )
    })?;
    let root_metadata = observed_root.metadata().map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "An authored catalog root identity could not be read",
            root,
            error,
        )
    })?;
    if !root_metadata.is_dir() {
        return Err(AppDefinitionPersistenceError::new(
            "app_definition_path_invalid",
            "An authored catalog root must be directory.",
            Some(root),
        ));
    }
    let root_identity = windows_file_identity(&observed_root)
        .map_err(|error| windows_capture_error(error, root))?;
    let canonical_root = fs::canonicalize(root).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "An authored catalog root could not be canonicalized",
            root,
            error,
        )
    })?;
    let mut parent = open_absolute_directory_nofollow_windows(&canonical_root)
        .map_err(|error| windows_capture_error(error, &candidate_path))?;
    if windows_file_identity(&parent)
        .map_err(|error| windows_capture_error(error, &canonical_root))?
        != root_identity
    {
        return Err(stale_file(&canonical_root));
    }

    let mut components = relative_path.components().peekable();
    let mut final_name = None;
    let mut intermediate_directories = Vec::new();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(AppDefinitionPersistenceError::new(
                "app_definition_path_invalid",
                "A catalog file path must remain beneath its authored root.",
                Some(&candidate_path),
            ));
        };
        if components.peek().is_some() {
            let child = open_child_directory_windows(&parent, name)
                .map_err(|error| windows_child_directory_error(error, &candidate_path))?;
            let identity = windows_file_identity(&child)
                .map_err(|error| windows_capture_error(error, &candidate_path))?;
            intermediate_directories.push((name.to_os_string(), identity));
            parent = child;
        } else {
            final_name = Some(name.to_os_string());
        }
    }
    let final_name = final_name.ok_or_else(|| {
        AppDefinitionPersistenceError::new(
            "app_definition_path_invalid",
            "A catalog file path must name a file beneath its authored root.",
            Some(&candidate_path),
        )
    })?;
    let mut file = open_child_file_windows(&parent, &final_name)
        .map_err(|error| windows_capture_error(error, &candidate_path))?;
    let before = file.metadata().map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "A catalog file identity could not be read",
            &candidate_path,
            error,
        )
    })?;
    if !before.is_file() {
        return Err(AppDefinitionPersistenceError::new(
            "app_definition_path_invalid",
            "A catalog template path must identify a regular file.",
            Some(&candidate_path),
        ));
    }
    if before.len() > maximum_bytes as u64 {
        return Err(file_too_large(&candidate_path));
    }
    let before_object_identity = windows_file_identity(&file)
        .map_err(|error| windows_capture_error(error, &candidate_path))?;
    let before_identity = FileIdentity::from_metadata(&before);
    let (bytes, exceeded_limit) = match read_bounded(&mut file, maximum_bytes) {
        Ok(bytes) => (bytes, false),
        Err(BoundedReadError::TooLarge) => (Vec::new(), true),
        Err(BoundedReadError::Io(error)) => {
            return Err(AppDefinitionPersistenceError::io(
                "app_definition_file_unavailable",
                "A catalog file could not be read",
                &candidate_path,
                error,
            ));
        }
    };
    let after = file.metadata().map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "A catalog file identity could not be rechecked",
            &candidate_path,
            error,
        )
    })?;
    if exceeded_limit || after.len() > maximum_bytes as u64 {
        return Err(file_too_large(&candidate_path));
    }
    if FileIdentity::from_metadata(&after) != before_identity
        || windows_file_identity(&file)
            .map_err(|error| windows_capture_error(error, &candidate_path))?
            != before_object_identity
    {
        return Err(stale_file(&candidate_path));
    }

    let mut current_parent = open_absolute_directory_nofollow_windows(&canonical_root)
        .map_err(|error| windows_capture_error(error, &canonical_root))?;
    if windows_file_identity(&current_parent)
        .map_err(|error| windows_capture_error(error, &canonical_root))?
        != root_identity
    {
        return Err(stale_file(&canonical_root));
    }
    for (name, admitted_identity) in &intermediate_directories {
        let child = open_child_directory_windows(&current_parent, name)
            .map_err(|_| stale_file(&candidate_path))?;
        if windows_file_identity(&child)
            .map_err(|error| windows_capture_error(error, &candidate_path))?
            != *admitted_identity
        {
            return Err(stale_file(&candidate_path));
        }
        current_parent = child;
    }
    let current_file = open_child_file_windows(&current_parent, &final_name)
        .map_err(|error| windows_capture_error(error, &candidate_path))?;
    let current_metadata = current_file.metadata().map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "A catalog file identity could not be rechecked",
            &candidate_path,
            error,
        )
    })?;
    if current_metadata.len() > maximum_bytes as u64 {
        return Err(file_too_large(&candidate_path));
    }
    if FileIdentity::from_metadata(&current_metadata) != before_identity
        || windows_file_identity(&current_file)
            .map_err(|error| windows_capture_error(error, &candidate_path))?
            != before_object_identity
    {
        return Err(stale_file(&candidate_path));
    }

    Ok(OpenedAppDefinitionFile {
        path: canonical_root.join(relative_path),
        bytes,
        identity: FileIdentity::from_metadata(&before),
    })
}

#[cfg(windows)]
fn windows_child_directory_error(
    error: std::io::Error,
    path: &Path,
) -> AppDefinitionPersistenceError {
    use windows_sys::Win32::Foundation::{
        ERROR_CANT_RESOLVE_FILENAME, ERROR_DIRECTORY, ERROR_INVALID_NAME, ERROR_STOPPED_ON_SYMLINK,
        ERROR_TOO_MANY_LINKS,
    };

    // The held-handle check returns InvalidInput. The no-follow open can
    // reject a link or a non-directory before returning a handle.
    if error.kind() != std::io::ErrorKind::InvalidInput
        && !matches!(
            error.raw_os_error().map(|code| code as u32),
            Some(
                ERROR_DIRECTORY
                    | ERROR_INVALID_NAME
                    | ERROR_STOPPED_ON_SYMLINK
                    | ERROR_TOO_MANY_LINKS
                    | ERROR_CANT_RESOLVE_FILENAME
            )
        )
    {
        return AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "A catalog directory component could not be opened",
            path,
            error,
        );
    }
    AppDefinitionPersistenceError::new(
        "app_definition_path_invalid",
        format!("A catalog directory component could not be opened safely: {error}"),
        Some(path),
    )
}

#[cfg(windows)]
fn windows_capture_error(
    error: crate::executor::copy_commit::CopyCommitError,
    path: &Path,
) -> AppDefinitionPersistenceError {
    match error {
        crate::executor::copy_commit::CopyCommitError::Rejected(message) => {
            AppDefinitionPersistenceError::new(
                "app_definition_path_invalid",
                format!("A catalog path cannot be opened safely: {message}"),
                Some(path),
            )
        }
        crate::executor::copy_commit::CopyCommitError::Stale(_) => stale_file(path),
        other => AppDefinitionPersistenceError::new(
            "app_definition_file_unavailable",
            format!("A catalog path could not be opened safely: {other}"),
            Some(path),
        ),
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn capture_opened_app_definition_file_bounded_under_root(
    root: impl AsRef<Path>,
    relative_path: impl AsRef<Path>,
    maximum_bytes: usize,
) -> Result<OpenedAppDefinitionFile, AppDefinitionPersistenceError> {
    let _ = (root.as_ref(), relative_path.as_ref(), maximum_bytes);
    Err(AppDefinitionPersistenceError::new(
        "app_definition_platform_unsupported",
        "Confined catalog template reads are unsupported on this platform.",
        None,
    ))
}

/// Publish the admitted App Definition as one atomic file replacement or a
/// no-clobber catalog creation. Replacement preserves the opened Unix permission
/// bits. The caller updates document state only after this function succeeds.
pub fn persist_app_definition(
    value: &AppDefinitionV1,
    admission: &AppDefinitionSaveAdmission,
) -> Result<OpenedAppDefinitionFile, AppDefinitionPersistenceError> {
    persist_with_hook(value, admission, None, || {})
}

/// Publish an admitted App Definition using an explicit application journal.
pub(crate) fn persist_app_definition_with_storage(
    value: &AppDefinitionV1,
    admission: &AppDefinitionSaveAdmission,
    storage_base: Option<&Path>,
) -> Result<OpenedAppDefinitionFile, AppDefinitionPersistenceError> {
    persist_with_hook(value, admission, storage_base, || {})
}

/// Run persistence with a hook immediately before the final stale-input check.
///
/// This deterministic seam lets the admission tests simulate an external edit
/// between validation and publication without timing-dependent threads.
#[cfg(test)]
pub fn persist_app_definition_with_hook<F>(
    value: &AppDefinitionV1,
    admission: &AppDefinitionSaveAdmission,
    before_final_check: F,
) -> Result<OpenedAppDefinitionFile, AppDefinitionPersistenceError>
where
    F: FnOnce(),
{
    persist_with_hook(value, admission, None, before_final_check)
}

fn persist_with_hook<BeforeCheck>(
    value: &AppDefinitionV1,
    admission: &AppDefinitionSaveAdmission,
    storage_base: Option<&Path>,
    before_final_check: BeforeCheck,
) -> Result<OpenedAppDefinitionFile, AppDefinitionPersistenceError>
where
    BeforeCheck: FnOnce(),
{
    let snapshot = admission.snapshot.as_ref().ok_or_else(|| {
        AppDefinitionPersistenceError::new(
            "app_definition_save_rejected",
            "A complete App Definition admission snapshot is unavailable.",
            None,
        )
    })?;
    let root = snapshot
        .directories
        .first()
        .and_then(|directory| directory.path.parent())
        .or_else(|| snapshot.destination.parent())
        .ok_or_else(|| {
            AppDefinitionPersistenceError::new(
                "app_definition_destination_invalid",
                "The App Definition destination has no authored root.",
                Some(&snapshot.destination),
            )
        })?;
    let coordinator = match storage_base {
        Some(storage_base) => CatalogChangeCoordinator::open_with_storage(root, storage_base),
        None => CatalogChangeCoordinator::open(root),
    }
    .map_err(catalog_publication_error)?;
    let guard = coordinator
        .acquire_publication()
        .map_err(catalog_publication_error)?;
    persist_with_guard(value, admission, &coordinator, &guard, before_final_check)
}

fn catalog_publication_error(
    error: crate::catalog_change::CatalogChangeError,
) -> AppDefinitionPersistenceError {
    AppDefinitionPersistenceError::new("catalog_publication_unavailable", error.to_string(), None)
}

/// Publish using a caller-owned catalog guard without acquiring it recursively.
pub(crate) fn persist_with_guard<BeforeCheck>(
    value: &AppDefinitionV1,
    admission: &AppDefinitionSaveAdmission,
    coordinator: &CatalogChangeCoordinator,
    guard: &PublicationGuard,
    before_final_check: BeforeCheck,
) -> Result<OpenedAppDefinitionFile, AppDefinitionPersistenceError>
where
    BeforeCheck: FnOnce(),
{
    coordinator
        .publish_with_guard(guard, |_| Ok(()))
        .map_err(catalog_publication_error)?;
    let _guard = APP_DEFINITION_PUBLISH_LOCK.lock().map_err(|_| {
        AppDefinitionPersistenceError::new(
            "app_definition_publish_unavailable",
            "App Definition saves are unavailable because the save lock was poisoned.",
            None,
        )
    })?;

    if !admission.can_save() {
        return Err(AppDefinitionPersistenceError::new(
            "app_definition_save_rejected",
            "The App Definition or one of its direct dependencies has validation errors.",
            None,
        ));
    }
    let snapshot = admission.snapshot.as_ref().ok_or_else(|| {
        AppDefinitionPersistenceError::new(
            "app_definition_save_rejected",
            "A complete App Definition admission snapshot is unavailable.",
            None,
        )
    })?;
    if value != &snapshot.candidate {
        return Err(AppDefinitionPersistenceError::new(
            "app_definition_admission_stale",
            "The App Definition draft changed after save admission; validate it again before saving.",
            Some(&snapshot.destination),
        ));
    }
    let canonical_yaml = emit_app_definition_yaml(value).map_err(|error| {
        AppDefinitionPersistenceError::new(
            error.code(),
            error.message(),
            Some(&snapshot.destination),
        )
    })?;

    verify_admission_snapshot(snapshot)?;
    validate_destination(snapshot)?;

    before_final_check();
    verify_admission_snapshot(snapshot)?;
    validate_destination(snapshot)?;
    let expected = match snapshot.publish_kind {
        AdmissionPublishKind::ReplaceOpenedFile => {
            let current = coordinator
                .snapshot_file(&snapshot.destination)
                .map_err(catalog_publication_error)?
                .ok_or_else(|| stale_app_destination(snapshot))?;
            if !matches_opened_file_snapshot(&current, &snapshot.opened_file) {
                return Err(stale_app_destination(snapshot));
            }
            Some(current)
        }
        AdmissionPublishKind::CreateCatalogApp => {
            if coordinator
                .snapshot_file(&snapshot.destination)
                .map_err(catalog_publication_error)?
                .is_some()
            {
                return Err(stale_app_destination(snapshot));
            }
            None
        }
    };
    let writer_id = match expected.as_ref() {
        Some(expected) => coordinator.stage_file_write_with_expected_snapshot(
            guard,
            &snapshot.destination,
            expected,
            canonical_yaml.as_bytes(),
        ),
        None => coordinator.stage_file_write_if_absent(
            guard,
            &snapshot.destination,
            canonical_yaml.as_bytes(),
        ),
    }
    .map_err(map_catalog_stage_error)?;
    coordinator
        .publish_staged_file_write(guard, &writer_id)
        .map_err(catalog_publication_error)?;

    let saved = capture_opened_app_definition_file(&snapshot.destination)?;
    if saved.bytes != canonical_yaml.as_bytes() {
        return Err(AppDefinitionPersistenceError::new(
            "app_definition_stale_state",
            "The App Definition changed immediately after publication; reopen it before continuing.",
            Some(&snapshot.destination),
        ));
    }
    Ok(saved)
}

fn stale_app_destination(
    snapshot: &crate::app_definition_admission::AdmissionSnapshot,
) -> AppDefinitionPersistenceError {
    AppDefinitionPersistenceError::new(
        "app_definition_stale_state",
        "The App Definition destination changed after save admission; validate it again before saving.",
        Some(&snapshot.destination),
    )
}

fn map_catalog_stage_error(
    error: crate::catalog_change::CatalogChangeError,
) -> AppDefinitionPersistenceError {
    match error {
        crate::catalog_change::CatalogChangeError::InvalidOperation(message)
            if message.contains("destination changed after its authoritative snapshot") =>
        {
            AppDefinitionPersistenceError::new(
                "app_definition_stale_state",
                "The App Definition destination changed after save admission; validate it again before saving.",
                None,
            )
        }
        error => catalog_publication_error(error),
    }
}

fn matches_opened_file_snapshot(
    snapshot: &crate::catalog_change::FileSnapshot,
    opened: &OpenedAppDefinitionFile,
) -> bool {
    let matches_bytes =
        snapshot.bytes == opened.bytes && snapshot.identity.length == opened.identity.length;
    let modified = opened
        .identity
        .modified
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
    let matches_timestamp = snapshot.identity.modified_unix_seconds
        == modified.map(|time| time.as_secs() as i64)
        && snapshot.identity.modified_nanoseconds == modified.map(|time| time.subsec_nanos());
    #[cfg(unix)]
    {
        matches_bytes
            && matches_timestamp
            && snapshot.identity.device == opened.identity.device
            && snapshot.identity.inode == opened.identity.inode
            && snapshot.identity.permission_mode == opened.identity.permission_mode
    }
    #[cfg(not(unix))]
    {
        matches_bytes && matches_timestamp
    }
}

/// Outcome of one successful generated App/Recipe pair publication.
#[derive(Debug)]
pub(crate) struct GeneratedPairOutcome {
    /// Published App Definition revision, including the new file identity.
    pub(crate) app: OpenedAppDefinitionFile,
    /// Canonical destination of the Recipe created by this publication.
    pub(crate) recipe_path: PathBuf,
    /// True when the publication replaced an existing App file.
    pub(crate) app_replaced: bool,
}

/// Ownership report for a pair whose Recipe was created before the final App
/// commit failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GeneratedPairRollback {
    pub(crate) recipe_path: PathBuf,
    /// True when the new Recipe was removed by this publication.
    pub(crate) recipe_removed: bool,
    /// True when the new Recipe no longer matches this publication's own
    /// content and identity, so it was preserved for manual recovery.
    pub(crate) recipe_recovery_required: bool,
}

/// Failure of one generated App/Recipe pair publication.
#[derive(Debug)]
pub(crate) enum GeneratedPairPersistFailure {
    /// Nothing was written; the caller reports a plain refusal.
    Refused(AppDefinitionPersistenceError),
    /// The new Recipe was committed but the final App commit failed.
    RecipeCommitted {
        error: AppDefinitionPersistenceError,
        rollback: GeneratedPairRollback,
    },
    /// App and Recipe bytes were published, but their directory entry could
    /// not be durably synchronized.
    PublishedButUnsynchronized {
        error: AppDefinitionPersistenceError,
    },
}

/// Publish one admitted generated App/Recipe pair through a durable group
/// journal.
///
/// Both files are durably staged before the first rename. The Recipe publishes
/// first and the App second; the parent operation stays unresolved until the
/// open App Definition session has reconciled to the committed revision. A
/// restart can discover the parent and safely finish or retry the group using
/// each destination's captured identity and staged-content digest.
#[cfg(all(test, unix))]
pub(crate) fn persist_generated_app_pair(
    pair: &GeneratedAppPairSnapshot,
) -> Result<GeneratedPairOutcome, GeneratedPairPersistFailure> {
    persist_generated_app_pair_with_operation(
        pair,
        &next_generated_pair_operation_id(),
        None,
        || {},
        |_| Ok(()),
    )
}

/// Publish one reviewed App/Recipe pair under its stable client operation id.
pub(crate) fn persist_generated_app_pair_for_operation<Reconcile>(
    pair: &GeneratedAppPairSnapshot,
    operation_id: &str,
    storage_base: Option<&Path>,
    reconcile: Reconcile,
) -> Result<GeneratedPairOutcome, GeneratedPairPersistFailure>
where
    Reconcile: FnOnce(&GeneratedPairOutcome) -> Result<(), String>,
{
    persist_generated_app_pair_with_operation(pair, operation_id, storage_base, || {}, reconcile)
}

/// Run pair publication with a hook immediately before the final App commit.
///
/// The hook runs after the Recipe commit is durable and before the App commit,
/// so tests can deterministically simulate an external writer claiming a
/// destination in that window without timing-dependent threads.
#[cfg(all(test, unix))]
pub(crate) fn persist_generated_app_pair_with<BeforeCheck>(
    pair: &GeneratedAppPairSnapshot,
    before_final_check: BeforeCheck,
) -> Result<GeneratedPairOutcome, GeneratedPairPersistFailure>
where
    BeforeCheck: FnOnce(),
{
    persist_generated_app_pair_with_operation(
        pair,
        &next_generated_pair_operation_id(),
        None,
        before_final_check,
        |_| Ok(()),
    )
}

fn persist_generated_app_pair_with_operation<BeforeCheck, Reconcile>(
    pair: &GeneratedAppPairSnapshot,
    operation_id: &str,
    storage_base: Option<&Path>,
    before_final_check: BeforeCheck,
    reconcile: Reconcile,
) -> Result<GeneratedPairOutcome, GeneratedPairPersistFailure>
where
    BeforeCheck: FnOnce(),
    Reconcile: FnOnce(&GeneratedPairOutcome) -> Result<(), String>,
{
    let root = pair
        .app_snapshot
        .directories
        .first()
        .and_then(|directory| directory.path.parent())
        .ok_or_else(|| {
            GeneratedPairPersistFailure::Refused(AppDefinitionPersistenceError::new(
                "app_definition_destination_invalid",
                "The generated pair has no authored root.",
                None,
            ))
        })?;
    let coordinator = match storage_base {
        Some(storage_base) => CatalogChangeCoordinator::open_with_storage(root, storage_base),
        None => CatalogChangeCoordinator::open(root),
    }
    .map_err(|error| GeneratedPairPersistFailure::Refused(catalog_publication_error(error)))?;
    let guard = coordinator
        .acquire_publication()
        .map_err(|error| GeneratedPairPersistFailure::Refused(catalog_publication_error(error)))?;
    persist_generated_app_pair_with_guard_and_reconcile(
        operation_id,
        pair,
        &coordinator,
        &guard,
        before_final_check,
        reconcile,
    )
}

/// Publish one generated pair through a durable parent/child journal.
#[cfg(all(test, unix))]
pub(crate) fn persist_generated_app_pair_with_guard<BeforeCheck>(
    operation_id: &str,
    pair: &GeneratedAppPairSnapshot,
    coordinator: &CatalogChangeCoordinator,
    guard: &PublicationGuard,
    before_final_check: BeforeCheck,
) -> Result<GeneratedPairOutcome, GeneratedPairPersistFailure>
where
    BeforeCheck: FnOnce(),
{
    persist_generated_app_pair_with_guard_inner(
        operation_id,
        pair,
        coordinator,
        guard,
        false,
        before_final_check,
        |_| Ok(()),
    )
}

fn persist_generated_app_pair_with_guard_and_reconcile<BeforeCheck, Reconcile>(
    operation_id: &str,
    pair: &GeneratedAppPairSnapshot,
    coordinator: &CatalogChangeCoordinator,
    guard: &PublicationGuard,
    before_final_check: BeforeCheck,
    reconcile: Reconcile,
) -> Result<GeneratedPairOutcome, GeneratedPairPersistFailure>
where
    BeforeCheck: FnOnce(),
    Reconcile: FnOnce(&GeneratedPairOutcome) -> Result<(), String>,
{
    persist_generated_app_pair_with_guard_inner(
        operation_id,
        pair,
        coordinator,
        guard,
        false,
        before_final_check,
        reconcile,
    )
}

#[cfg(all(test, unix))]
pub(crate) fn persist_generated_app_pair_interrupt_after_recipe_for_test(
    operation_id: &str,
    pair: &GeneratedAppPairSnapshot,
    coordinator: &CatalogChangeCoordinator,
    guard: &PublicationGuard,
) -> Result<GeneratedPairOutcome, GeneratedPairPersistFailure> {
    persist_generated_app_pair_with_guard_inner(
        operation_id,
        pair,
        coordinator,
        guard,
        true,
        || {},
        |_| Ok(()),
    )
}

fn persist_generated_app_pair_with_guard_inner<BeforeCheck, Reconcile>(
    operation_id: &str,
    pair: &GeneratedAppPairSnapshot,
    coordinator: &CatalogChangeCoordinator,
    guard: &PublicationGuard,
    interrupt_after_recipe: bool,
    before_final_check: BeforeCheck,
    reconcile: Reconcile,
) -> Result<GeneratedPairOutcome, GeneratedPairPersistFailure>
where
    BeforeCheck: FnOnce(),
    Reconcile: FnOnce(&GeneratedPairOutcome) -> Result<(), String>,
{
    coordinator
        .publish_with_guard(guard, |_| Ok(()))
        .map_err(|error| GeneratedPairPersistFailure::Refused(catalog_publication_error(error)))?;
    let refused = GeneratedPairPersistFailure::Refused;
    let _guard = APP_DEFINITION_PUBLISH_LOCK.lock().map_err(|_| {
        refused(AppDefinitionPersistenceError::new(
            "app_definition_publish_unavailable",
            "App Definition saves are unavailable because the save lock was poisoned.",
            None,
        ))
    })?;

    let app_snapshot = &pair.app_snapshot;
    let canonical_app_yaml =
        emit_app_definition_yaml(&app_snapshot.candidate).map_err(|error| {
            refused(AppDefinitionPersistenceError::new(
                error.code(),
                error.message(),
                Some(&app_snapshot.destination),
            ))
        })?;
    let request_digest = generated_pair_request_digest(pair, &canonical_app_yaml);
    if coordinator
        .operation(operation_id)
        .map_err(|error| refused(catalog_publication_error(error)))?
        .is_some()
    {
        let replay = coordinator
            .begin_operation(
                guard,
                OperationRecord::new(operation_id, "app-generator-pair", &request_digest),
            )
            .map_err(|error| refused(catalog_publication_error(error)))?;
        return match replay.phase {
            OperationPhase::Completed => replay_generated_pair(pair, &canonical_app_yaml),
            OperationPhase::Rejected => Err(refused(AppDefinitionPersistenceError::new(
                "app_generator_operation_rejected",
                "This App Generator operation was already rejected and cannot be published again.",
                Some(&app_snapshot.destination),
            ))),
            _ => Err(GeneratedPairPersistFailure::PublishedButUnsynchronized {
                error: AppDefinitionPersistenceError::new(
                    "catalog_recovery_required",
                    "This App Generator operation already has an unresolved durable publication record. Resolve its catalog recovery before retrying.",
                    Some(&app_snapshot.destination),
                ),
            }),
        };
    }
    verify_admission_snapshot(app_snapshot).map_err(refused)?;
    validate_destination(app_snapshot).map_err(refused)?;
    validate_generated_recipe_destination(pair).map_err(refused)?;

    let root = app_snapshot
        .directories
        .first()
        .and_then(|directory| directory.path.parent())
        .ok_or_else(|| {
            refused(AppDefinitionPersistenceError::new(
                "app_definition_destination_invalid",
                "The generated pair has no authored catalog root.",
                None,
            ))
        })?;
    let current_app = coordinator
        .snapshot_file(&app_snapshot.destination)
        .map_err(|error| refused(catalog_publication_error(error)))?;
    match app_snapshot.publish_kind {
        AdmissionPublishKind::ReplaceOpenedFile
            if current_app.as_ref().is_none_or(|current| {
                !matches_opened_file_snapshot(current, &app_snapshot.opened_file)
            }) =>
        {
            return Err(refused(stale_app_destination(app_snapshot)));
        }
        AdmissionPublishKind::CreateCatalogApp if current_app.is_some() => {
            return Err(refused(stale_app_destination(app_snapshot)));
        }
        _ => {}
    }
    if coordinator
        .snapshot_file(&pair.recipe_destination)
        .map_err(|error| refused(catalog_publication_error(error)))?
        .is_some()
    {
        return Err(refused(AppDefinitionPersistenceError::new(
            "recipe_destination_exists",
            "A file appeared at the generated Recipe destination before publication.",
            Some(&pair.recipe_destination),
        )));
    }

    let digest = generated_pair_request_digest(pair, &canonical_app_yaml);
    let recipe_child = coordinator
        .child_write_operation_id(operation_id, &pair.recipe_destination)
        .map_err(|error| refused(catalog_publication_error(error)))?;
    let app_child = coordinator
        .child_write_operation_id(operation_id, &app_snapshot.destination)
        .map_err(|error| refused(catalog_publication_error(error)))?;
    let mut parent = OperationRecord::new(operation_id, "app-generator-pair", &digest);
    parent.snapshot_digest = Some(digest);
    parent.changed_files = vec![
        pair.recipe_destination
            .strip_prefix(root)
            .map_err(|_| {
                refused(AppDefinitionPersistenceError::new(
                    "recipe_destination_invalid",
                    "The generated Recipe destination is outside the authored root.",
                    Some(&pair.recipe_destination),
                ))
            })?
            .to_path_buf(),
        app_snapshot
            .destination
            .strip_prefix(root)
            .map_err(|_| {
                refused(AppDefinitionPersistenceError::new(
                    "app_definition_destination_invalid",
                    "The App Definition destination is outside the authored root.",
                    Some(&app_snapshot.destination),
                ))
            })?
            .to_path_buf(),
    ];
    parent.child_operation_ids = vec![recipe_child.clone(), app_child.clone()];
    if coordinator
        .operation(operation_id)
        .map_err(|error| refused(catalog_publication_error(error)))?
        .is_some()
    {
        let existing = coordinator
            .begin_operation(guard, parent)
            .map_err(|error| refused(catalog_publication_error(error)))?;
        debug_assert_eq!(existing.operation_id, operation_id);
        return match existing.phase {
            OperationPhase::Completed => replay_generated_pair(pair, &canonical_app_yaml),
            OperationPhase::Rejected => Err(refused(AppDefinitionPersistenceError::new(
                "app_generator_operation_rejected",
                "This App Generator operation was already rejected and cannot be published again.",
                Some(&app_snapshot.destination),
            ))),
            _ => Err(GeneratedPairPersistFailure::PublishedButUnsynchronized {
                error: AppDefinitionPersistenceError::new(
                    "catalog_recovery_required",
                    "This App Generator operation already has an unresolved durable publication record. Resolve its catalog recovery before retrying.",
                    Some(&app_snapshot.destination),
                ),
            }),
        };
    }
    coordinator
        .begin_operation(guard, parent)
        .map_err(|error| refused(catalog_publication_error(error)))?;

    if let Err(error) = coordinator.stage_file_write_for_parent(
        guard,
        operation_id,
        &pair.recipe_destination,
        None,
        pair.recipe_canonical_yaml.as_bytes(),
    ) {
        let _ = coordinator.reject_group_before_publication(guard, operation_id);
        return Err(refused(map_catalog_stage_error(error)));
    }
    if let Err(error) = coordinator.stage_file_write_for_parent_with_permissions(
        guard,
        operation_id,
        &app_snapshot.destination,
        current_app.as_ref(),
        canonical_app_yaml.as_bytes(),
        None,
    ) {
        let _ = coordinator.reject_group_before_publication(guard, operation_id);
        return Err(refused(map_catalog_stage_error(error)));
    }
    if let Err(error) = coordinator.transition(guard, operation_id, OperationPhase::Staged) {
        return Err(GeneratedPairPersistFailure::PublishedButUnsynchronized {
            error: catalog_publication_error(error),
        });
    }
    if let Err(error) = coordinator.transition(guard, operation_id, OperationPhase::Publishing) {
        return Err(GeneratedPairPersistFailure::PublishedButUnsynchronized {
            error: catalog_publication_error(error),
        });
    }
    if let Err(error) = coordinator.publish_staged_file_write_until_reconciled(guard, &recipe_child)
    {
        let _ = coordinator.transition(guard, operation_id, OperationPhase::RecoveryRequired);
        return Err(GeneratedPairPersistFailure::PublishedButUnsynchronized {
            error: catalog_publication_error(error),
        });
    }
    let recipe_snapshot = match capture_file_snapshot(&pair.recipe_destination) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let _ = coordinator.transition(guard, operation_id, OperationPhase::RecoveryRequired);
            return Err(GeneratedPairPersistFailure::PublishedButUnsynchronized { error });
        }
    };

    if interrupt_after_recipe {
        return Err(GeneratedPairPersistFailure::PublishedButUnsynchronized {
            error: AppDefinitionPersistenceError::new(
                "catalog_recovery_required",
                "The generated pair was interrupted after Recipe publication and requires catalog recovery.",
                Some(&pair.recipe_destination),
            ),
        });
    }

    before_final_check();
    if let Err(error) = verify_catalog_state_before_final_commit(pair, &recipe_snapshot.identity) {
        return Err(GeneratedPairPersistFailure::RecipeCommitted {
            error,
            rollback: rollback_generated_recipe(
                coordinator,
                guard,
                operation_id,
                &recipe_child,
                &pair.recipe_destination,
            ),
        });
    }
    if let Err(error) = coordinator.publish_staged_file_write_until_reconciled(guard, &app_child) {
        return Err(GeneratedPairPersistFailure::RecipeCommitted {
            error: catalog_publication_error(error),
            rollback: rollback_generated_recipe(
                coordinator,
                guard,
                operation_id,
                &recipe_child,
                &pair.recipe_destination,
            ),
        });
    }
    if let Err(error) = coordinator.transition(guard, operation_id, OperationPhase::Published) {
        return Err(GeneratedPairPersistFailure::PublishedButUnsynchronized {
            error: catalog_publication_error(error),
        });
    }
    let app = capture_opened_app_definition_file(&app_snapshot.destination)
        .map_err(|error| GeneratedPairPersistFailure::PublishedButUnsynchronized { error })?;
    if app.bytes != canonical_app_yaml.as_bytes()
        || recipe_snapshot.bytes != pair.recipe_canonical_yaml.as_bytes()
    {
        let _ = coordinator.transition(guard, operation_id, OperationPhase::RecoveryRequired);
        return Err(GeneratedPairPersistFailure::PublishedButUnsynchronized {
            error: AppDefinitionPersistenceError::new(
                "catalog_recovery_required",
                "The generated App/Recipe pair changed immediately after durable publication; inspect its catalog status before continuing.",
                Some(&app_snapshot.destination),
            ),
        });
    }
    let outcome = GeneratedPairOutcome {
        app,
        recipe_path: pair.recipe_destination.clone(),
        app_replaced: app_snapshot.publish_kind == AdmissionPublishKind::ReplaceOpenedFile,
    };
    if let Err(error) = reconcile(&outcome) {
        let _ = coordinator.transition(guard, operation_id, OperationPhase::RecoveryRequired);
        return Err(GeneratedPairPersistFailure::PublishedButUnsynchronized {
            error: AppDefinitionPersistenceError::new(
                "catalog_session_reconciliation_failed",
                format!("The App/Recipe pair was published, but the open App Definition session could not be reconciled: {error}"),
                Some(&app_snapshot.destination),
            ),
        });
    }
    for child in [&recipe_child, &app_child] {
        if let Err(error) = coordinator.transition(guard, child, OperationPhase::Completed) {
            return Err(GeneratedPairPersistFailure::PublishedButUnsynchronized {
                error: catalog_publication_error(error),
            });
        }
    }
    if let Err(error) = coordinator.transition(guard, operation_id, OperationPhase::Completed) {
        return Err(GeneratedPairPersistFailure::PublishedButUnsynchronized {
            error: catalog_publication_error(error),
        });
    }
    Ok(outcome)
}

#[cfg(all(test, unix))]
fn next_generated_pair_operation_id() -> String {
    let sequence = NEXT_GENERATED_PAIR_OPERATION.fetch_add(1, Ordering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!("app-generator-{timestamp}-{sequence}")
}

fn generated_pair_request_digest(
    pair: &GeneratedAppPairSnapshot,
    canonical_app_yaml: &str,
) -> String {
    let mut digest = Sha256::new();
    for value in [
        canonical_app_yaml.as_bytes(),
        pair.recipe_canonical_yaml.as_bytes(),
        pair.app_snapshot.destination.to_string_lossy().as_bytes(),
        pair.recipe_destination.to_string_lossy().as_bytes(),
        pair.app_snapshot.opened_file.raw_bytes(),
        format!("{:?}", pair.app_snapshot.opened_file.identity()).as_bytes(),
        format!("{:?}", pair.app_snapshot.directories).as_bytes(),
    ] {
        digest.update((value.len() as u64).to_le_bytes());
        digest.update(value);
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn replay_generated_pair(
    pair: &GeneratedAppPairSnapshot,
    canonical_app_yaml: &str,
) -> Result<GeneratedPairOutcome, GeneratedPairPersistFailure> {
    let app = capture_opened_app_definition_file(&pair.app_snapshot.destination)
        .map_err(|error| GeneratedPairPersistFailure::PublishedButUnsynchronized { error })?;
    let recipe = capture_file_snapshot(&pair.recipe_destination)
        .map_err(|error| GeneratedPairPersistFailure::PublishedButUnsynchronized { error })?;
    if app.bytes != canonical_app_yaml.as_bytes()
        || recipe.bytes != pair.recipe_canonical_yaml.as_bytes()
    {
        return Err(GeneratedPairPersistFailure::PublishedButUnsynchronized {
            error: AppDefinitionPersistenceError::new(
                "catalog_recovery_required",
                "The completed App Generator operation no longer matches its durable publication; inspect the catalog before continuing.",
                Some(&pair.app_snapshot.destination),
            ),
        });
    }
    Ok(GeneratedPairOutcome {
        app,
        recipe_path: pair.recipe_destination.clone(),
        app_replaced: pair.app_snapshot.publish_kind == AdmissionPublishKind::ReplaceOpenedFile,
    })
}

fn rollback_generated_recipe(
    coordinator: &CatalogChangeCoordinator,
    guard: &PublicationGuard,
    parent_operation_id: &str,
    recipe_child_id: &str,
    recipe_path: &Path,
) -> GeneratedPairRollback {
    let recipe_was_present = fs::symlink_metadata(recipe_path).is_ok();
    let rollback = coordinator.rollback_staged_file_write(guard, recipe_child_id);
    if let Ok(Some(child)) = coordinator.operation(recipe_child_id) {
        if child.phase != OperationPhase::RecoveryRequired && !child.phase.is_terminal() {
            let _ =
                coordinator.transition(guard, recipe_child_id, OperationPhase::RecoveryRequired);
        }
    }
    if let Ok(Some(parent)) = coordinator.operation(parent_operation_id) {
        if parent.phase != OperationPhase::RecoveryRequired && !parent.phase.is_terminal() {
            let _ = coordinator.transition(
                guard,
                parent_operation_id,
                OperationPhase::RecoveryRequired,
            );
        }
    }
    let recipe_present = fs::symlink_metadata(recipe_path).is_ok();
    GeneratedPairRollback {
        recipe_path: recipe_path.to_path_buf(),
        recipe_removed: rollback.is_ok() && recipe_was_present && !recipe_present,
        recipe_recovery_required: rollback.is_err() || recipe_present,
    }
}

/// Re-check the captured catalog state and the already committed Recipe
/// immediately before the final App commit.
///
/// Publication is the only operation allowed to change the catalog between
/// admission and this point, and the sole change it owns is the new Recipe at
/// the publication's Recipe destination. Every other entry must still match the
/// identity and bytes captured at admission: an App edited after the Recipe
/// commit, or a dependent Recipe edited in the same window, refuses the final
/// commit so the App is never published on state admission did not validate.
/// The owned Recipe itself must still be present with its committed bytes and
/// filesystem identity; the directory comparison tolerates that one addition,
/// so it cannot notice the Recipe's deletion on its own.
fn verify_catalog_state_before_final_commit(
    pair: &GeneratedAppPairSnapshot,
    committed_recipe_identity: &FileIdentity,
) -> Result<(), AppDefinitionPersistenceError> {
    verify_app_destination_identity(&pair.app_snapshot)?;
    verify_owned_recipe_committed(pair, committed_recipe_identity)?;
    let prepared_recipe_path = pair.recipe_destination.as_path();
    for directory in &pair.app_snapshot.directories {
        if !catalog_directory_is_unchanged_except_owned_recipe(
            directory,
            prepared_recipe_path,
            pair.recipe_canonical_yaml.as_bytes(),
        )? {
            return Err(stale_file(&directory.path));
        }
    }
    Ok(())
}

/// Require the Recipe this publication committed to still be present with the
/// committed bytes and filesystem identity.
///
/// An external removal or replacement in the commit window refuses the final
/// App commit: the App is never published without the Recipe saved alongside
/// it, and a foreign file left at the destination is preserved for recovery
/// instead of being adopted or removed.
fn verify_owned_recipe_committed(
    pair: &GeneratedAppPairSnapshot,
    committed_identity: &FileIdentity,
) -> Result<(), AppDefinitionPersistenceError> {
    match fs::symlink_metadata(&pair.recipe_destination) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(stale_file(&pair.recipe_destination));
        }
        Err(error) => {
            return Err(AppDefinitionPersistenceError::io(
                "recipe_destination_invalid",
                "The generated Recipe destination could not be inspected",
                &pair.recipe_destination,
                error,
            ));
        }
    }
    let current = capture_file_snapshot(&pair.recipe_destination)?;
    if current.bytes != pair.recipe_canonical_yaml.as_bytes()
        || &current.identity != committed_identity
    {
        return Err(stale_file(&pair.recipe_destination));
    }
    Ok(())
}

/// Compare one captured catalog directory against the current disk state.
///
/// Returns true when the directory still holds every captured file with its
/// captured identity and bytes. The only permitted addition is the Recipe this
/// publication created at `prepared_recipe_path` with `prepared_bytes`.
fn catalog_directory_is_unchanged_except_owned_recipe(
    captured: &CatalogDirectorySnapshot,
    prepared_recipe_path: &Path,
    prepared_bytes: &[u8],
) -> Result<bool, AppDefinitionPersistenceError> {
    let parent = captured.path.parent().unwrap_or(&captured.path);
    let current = capture_catalog_directory(&captured.path, parent)?;
    if current.path != captured.path || current.identity != captured.identity {
        return Ok(false);
    }
    let mut matched = vec![false; captured.files.len()];
    for file in &current.files {
        if file.path == prepared_recipe_path {
            if file.bytes != prepared_bytes {
                return Ok(false);
            }
            continue;
        }
        let Some(index) = captured
            .files
            .iter()
            .position(|expected| expected.path == file.path)
        else {
            return Ok(false);
        };
        if matched[index]
            || captured.files[index].bytes != file.bytes
            || captured.files[index].identity != file.identity
        {
            return Ok(false);
        }
        matched[index] = true;
    }
    Ok(matched.iter().all(|seen| *seen))
}

/// Re-check only the App destination owned by this publication.
fn verify_app_destination_identity(
    snapshot: &crate::app_definition_admission::AdmissionSnapshot,
) -> Result<(), AppDefinitionPersistenceError> {
    if snapshot.expect_new_destination {
        return match fs::symlink_metadata(&snapshot.destination) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Ok(_) => Err(stale_file(&snapshot.destination)),
            Err(error) => Err(AppDefinitionPersistenceError::io(
                "app_definition_destination_invalid",
                "The App Definition destination could not be inspected",
                &snapshot.destination,
                error,
            )),
        };
    }
    let current = capture_file_snapshot(&snapshot.opened_file.path)?;
    if current.path != snapshot.opened_file.path
        || current.bytes != snapshot.opened_file.bytes
        || current.identity != snapshot.opened_file.identity
    {
        return Err(stale_file(&snapshot.opened_file.path));
    }
    Ok(())
}

/// Validate the Recipe destination owned by this publication.
fn validate_generated_recipe_destination(
    pair: &GeneratedAppPairSnapshot,
) -> Result<(), AppDefinitionPersistenceError> {
    let destination = &pair.recipe_destination;
    if !is_yaml_catalog_file(destination) {
        return Err(AppDefinitionPersistenceError::new(
            "recipe_destination_invalid",
            "The generated Recipe destination must be a YAML catalog file.",
            Some(destination),
        ));
    }
    let parent = destination.parent().ok_or_else(|| {
        AppDefinitionPersistenceError::new(
            "recipe_destination_invalid",
            "The generated Recipe destination has no parent directory.",
            Some(destination),
        )
    })?;
    let canonical_parent = fs::canonicalize(parent).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "recipe_destination_invalid",
            "The generated Recipe destination directory is unavailable",
            parent,
            error,
        )
    })?;
    if canonical_parent != parent {
        return Err(AppDefinitionPersistenceError::new(
            "recipe_destination_invalid",
            "The generated Recipe destination must use its canonical directory path.",
            Some(parent),
        ));
    }
    match fs::symlink_metadata(destination) {
        Ok(_) => Err(AppDefinitionPersistenceError::new(
            "recipe_destination_exists",
            "A file already exists at the generated Recipe destination.",
            Some(destination),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(AppDefinitionPersistenceError::io(
            "recipe_destination_invalid",
            "The generated Recipe destination could not be inspected",
            destination,
            error,
        )),
    }
}

/// Remove the Recipe this publication created when it still matches the
/// written content and identity; otherwise report the state truthfully.
///
/// An already-absent destination means the committed Recipe is gone without
/// this publication removing it, so nothing of this publication remains to
/// recover. Any other mismatch means a foreign file occupies the destination:
/// it is preserved and recovery is reported.
fn validate_destination(
    snapshot: &crate::app_definition_admission::AdmissionSnapshot,
) -> Result<(), AppDefinitionPersistenceError> {
    let parent = snapshot.destination.parent().ok_or_else(|| {
        AppDefinitionPersistenceError::new(
            "app_definition_destination_invalid",
            "The App Definition destination has no parent directory.",
            Some(&snapshot.destination),
        )
    })?;
    let canonical_parent = fs::canonicalize(parent).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_destination_invalid",
            "The App Definition destination directory is unavailable",
            parent,
            error,
        )
    })?;
    if canonical_parent != parent {
        return Err(AppDefinitionPersistenceError::new(
            "app_definition_destination_invalid",
            "The App Definition destination must use its canonical directory path.",
            Some(parent),
        ));
    }

    match fs::symlink_metadata(&snapshot.destination) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(AppDefinitionPersistenceError::new(
                "app_definition_destination_invalid",
                "The App Definition destination is a symbolic link.",
                Some(&snapshot.destination),
            ))
        }
        Ok(_metadata) if snapshot.publish_kind == AdmissionPublishKind::CreateCatalogApp => {
            Err(AppDefinitionPersistenceError::new(
                "app_definition_destination_conflict",
                "An App Definition already exists at the requested catalog path.",
                Some(&snapshot.destination),
            ))
        }
        Ok(metadata) if !metadata.is_file() => Err(AppDefinitionPersistenceError::new(
            "app_definition_destination_invalid",
            "The App Definition destination is not a regular file.",
            Some(&snapshot.destination),
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if snapshot.publish_kind == AdmissionPublishKind::CreateCatalogApp {
                Ok(())
            } else {
                Err(AppDefinitionPersistenceError::new(
                    "app_definition_stale_state",
                    "The opened App Definition was removed before it could be saved.",
                    Some(&snapshot.destination),
                ))
            }
        }
        Err(error) => Err(AppDefinitionPersistenceError::io(
            "app_definition_destination_invalid",
            "The App Definition destination could not be inspected",
            &snapshot.destination,
            error,
        )),
    }
}

pub(crate) fn capture_catalog_directory(
    directory: &Path,
    canonical_root: &Path,
) -> Result<CatalogDirectorySnapshot, AppDefinitionPersistenceError> {
    let before = fs::symlink_metadata(directory).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_catalog_inventory_incomplete",
            "A required authored catalog directory could not be inspected",
            directory,
            error,
        )
    })?;
    if before.file_type().is_symlink() || !before.is_dir() {
        return Err(AppDefinitionPersistenceError::new(
            "app_catalog_path_invalid",
            "A required authored catalog directory must be a real directory inside the authored root.",
            Some(directory),
        ));
    }
    let canonical_directory = fs::canonicalize(directory).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_catalog_path_invalid",
            "A required authored catalog directory could not be canonicalized",
            directory,
            error,
        )
    })?;
    if canonical_directory != directory || !canonical_directory.starts_with(canonical_root) {
        return Err(AppDefinitionPersistenceError::new(
            "app_catalog_path_invalid",
            "A required authored catalog directory resolves outside its canonical root.",
            Some(directory),
        ));
    }

    let identity = DirectoryIdentity::from_metadata(&before);
    let entries = fs::read_dir(&canonical_directory).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_catalog_inventory_incomplete",
            "A required authored catalog directory could not be read",
            &canonical_directory,
            error,
        )
    })?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            AppDefinitionPersistenceError::io(
                "app_catalog_inventory_incomplete",
                "An authored catalog directory entry could not be read",
                &canonical_directory,
                error,
            )
        })?;
        let entry_path = entry.path();
        if !is_yaml_catalog_file(&entry_path) {
            continue;
        }
        let file_type = entry.file_type().map_err(|error| {
            AppDefinitionPersistenceError::io(
                "app_catalog_inventory_incomplete",
                "An authored YAML catalog entry could not be inspected",
                &entry_path,
                error,
            )
        })?;
        if file_type.is_symlink() || !file_type.is_file() {
            return Err(AppDefinitionPersistenceError::new(
                "app_catalog_path_invalid",
                "Every top-level authored YAML catalog entry must be a regular file, not a symbolic link or directory.",
                Some(&entry_path),
            ));
        }
        let snapshot = capture_file_snapshot(&entry_path)?;
        if snapshot.path.parent() != Some(canonical_directory.as_path()) {
            return Err(AppDefinitionPersistenceError::new(
                "app_catalog_path_invalid",
                "An authored YAML file resolves outside its catalog directory.",
                Some(&entry_path),
            ));
        }
        files.push(snapshot);
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));

    let after = fs::symlink_metadata(directory).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_catalog_inventory_incomplete",
            "An authored catalog directory changed while it was being read",
            directory,
            error,
        )
    })?;
    let canonical_after = fs::canonicalize(directory).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_catalog_inventory_incomplete",
            "An authored catalog directory changed while it was being read",
            directory,
            error,
        )
    })?;
    if after.file_type().is_symlink()
        || !after.is_dir()
        || canonical_after != canonical_directory
        || DirectoryIdentity::from_metadata(&after) != identity
    {
        return Err(AppDefinitionPersistenceError::new(
            "app_definition_stale_state",
            "An authored catalog directory changed while its save snapshot was being collected.",
            Some(&canonical_directory),
        ));
    }

    Ok(CatalogDirectorySnapshot {
        path: canonical_directory,
        identity,
        files,
    })
}

pub(crate) fn capture_file_snapshot(
    path: &Path,
) -> Result<FileSnapshot, AppDefinitionPersistenceError> {
    capture_file_snapshot_with_limit(path, None)
}

fn capture_file_snapshot_with_limit(
    path: &Path,
    maximum_bytes: Option<usize>,
) -> Result<FileSnapshot, AppDefinitionPersistenceError> {
    capture_file_snapshot_with_limit_using(path, maximum_bytes, open_snapshot_file)
}

fn capture_file_snapshot_with_limit_using(
    path: &Path,
    maximum_bytes: Option<usize>,
    open_file: impl FnOnce(&Path) -> io::Result<File>,
) -> Result<FileSnapshot, AppDefinitionPersistenceError> {
    let before = fs::symlink_metadata(path).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "An App Definition or catalog file could not be inspected",
            path,
            error,
        )
    })?;
    if before.file_type().is_symlink() || !before.is_file() {
        return Err(AppDefinitionPersistenceError::new(
            "app_definition_path_invalid",
            "An App Definition file path must identify a regular file and cannot follow a symbolic link.",
            Some(path),
        ));
    }
    if maximum_bytes.is_some_and(|maximum| before.len() > maximum as u64) {
        return Err(file_too_large(path));
    }
    let canonical_path = fs::canonicalize(path).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "An App Definition or catalog file could not be canonicalized",
            path,
            error,
        )
    })?;
    let before_identity = FileIdentity::from_metadata(&before);
    let mut file = open_file(&canonical_path).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "An App Definition or catalog file could not be opened",
            &canonical_path,
            error,
        )
    })?;
    let handle_before = file.metadata().map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "An App Definition or catalog file identity could not be read",
            &canonical_path,
            error,
        )
    })?;
    if !handle_before.is_file() || FileIdentity::from_metadata(&handle_before) != before_identity {
        return Err(stale_file(&canonical_path));
    }
    let (bytes, exceeded_limit) = match maximum_bytes {
        Some(maximum) => match read_bounded(&mut file, maximum) {
            Ok(bytes) => (bytes, false),
            Err(BoundedReadError::TooLarge) => (Vec::new(), true),
            Err(BoundedReadError::Io(error)) => {
                return Err(AppDefinitionPersistenceError::io(
                    "app_definition_file_unavailable",
                    "An App Definition or catalog file could not be read",
                    &canonical_path,
                    error,
                ));
            }
        },
        None => {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).map_err(|error| {
                AppDefinitionPersistenceError::io(
                    "app_definition_file_unavailable",
                    "An App Definition or catalog file could not be read",
                    &canonical_path,
                    error,
                )
            })?;
            (bytes, false)
        }
    };
    let handle_after = file.metadata().map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "An App Definition or catalog file identity could not be rechecked",
            &canonical_path,
            error,
        )
    })?;
    let path_after = fs::symlink_metadata(&canonical_path).map_err(|error| {
        AppDefinitionPersistenceError::io(
            "app_definition_file_unavailable",
            "An App Definition or catalog file changed while it was read",
            &canonical_path,
            error,
        )
    })?;
    if exceeded_limit
        || maximum_bytes.is_some_and(|maximum| {
            handle_after.len() > maximum as u64 || path_after.len() > maximum as u64
        })
    {
        return Err(file_too_large(&canonical_path));
    }
    if !path_after.is_file()
        || FileIdentity::from_metadata(&handle_after) != before_identity
        || FileIdentity::from_metadata(&path_after) != before_identity
    {
        return Err(stale_file(&canonical_path));
    }
    Ok(FileSnapshot {
        path: canonical_path,
        bytes,
        identity: before_identity,
    })
}

fn open_snapshot_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    }

    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

#[derive(Debug)]
enum BoundedReadError {
    TooLarge,
    Io(io::Error),
}

fn read_bounded<R: Read>(
    reader: &mut R,
    maximum_bytes: usize,
) -> Result<Vec<u8>, BoundedReadError> {
    let read_limit = (maximum_bytes as u64).saturating_add(1);
    let mut bytes = Vec::with_capacity(maximum_bytes.min(8192));
    reader
        .take(read_limit)
        .read_to_end(&mut bytes)
        .map_err(BoundedReadError::Io)?;
    if bytes.len() > maximum_bytes {
        return Err(BoundedReadError::TooLarge);
    }
    Ok(bytes)
}

fn file_too_large(path: &Path) -> AppDefinitionPersistenceError {
    AppDefinitionPersistenceError::new(
        "app_definition_file_too_large",
        "The opened App Definition or catalog file exceeds its byte limit.",
        Some(path),
    )
}

pub(crate) fn file_snapshots_equal(left: &FileSnapshot, right: &FileSnapshot) -> bool {
    left.path == right.path && left.bytes == right.bytes && left.identity == right.identity
}

pub(crate) fn stale_file(path: &Path) -> AppDefinitionPersistenceError {
    AppDefinitionPersistenceError::new(
        "app_definition_stale_state",
        "An opened App Definition or relevant catalog file changed after save admission; validate again before saving.",
        Some(path),
    )
}

fn is_yaml_catalog_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("yaml" | "yml")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct GrowingReader {
        remaining: usize,
        bytes_read: usize,
    }

    impl Read for GrowingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = buffer.len().min(self.remaining);
            buffer[..count].fill(b'x');
            self.remaining -= count;
            self.bytes_read += count;
            Ok(count)
        }
    }

    #[test]
    fn bounded_capture_stops_after_the_first_byte_beyond_limit() {
        let mut reader = GrowingReader {
            remaining: 128,
            bytes_read: 0,
        };

        let error = read_bounded(&mut reader, 8).expect_err("growth must exceed the limit");

        assert!(matches!(error, BoundedReadError::TooLarge));
        assert_eq!(reader.bytes_read, 9);
    }

    #[test]
    fn opened_file_snapshot_keeps_the_original_bytes_and_canonical_path() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.yaml");
        fs::write(&path, b"raw: bytes\n").unwrap();

        let snapshot = capture_opened_app_definition_file(&path).unwrap();

        assert_eq!(snapshot.path(), path.canonicalize().unwrap());
        assert_eq!(snapshot.raw_bytes(), b"raw: bytes\n");
    }

    #[cfg(unix)]
    #[test]
    fn confined_capture_rejects_fifo_without_blocking_on_open() {
        use std::ffi::CString;
        use std::fs::OpenOptions;
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        use std::sync::mpsc;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("template.cfg");
        let path_c = CString::new(path.as_os_str().as_bytes()).unwrap();
        let result = unsafe { libc::mkfifo(path_c.as_ptr(), 0o600) };
        assert_eq!(result, 0, "FIFO fixture should be created");

        let (opened_tx, opened_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let writer_path = path.clone();
        let writer = std::thread::spawn(move || {
            let file = OpenOptions::new()
                .write(true)
                .open(writer_path)
                .expect("writer should rendezvous with the nonblocking reader");
            opened_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            drop(file);
        });

        let root = File::open(directory.path()).unwrap();
        let reader = open_child_at(&root, std::ffi::OsStr::new("template.cfg"), false, &path)
            .expect("FIFO should open nonblocking so its type can be rejected");
        let flags = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_GETFL) };
        assert_ne!(flags, -1, "reader flags should be available");
        assert_ne!(
            flags & libc::O_NONBLOCK,
            0,
            "catalog opens must be nonblocking"
        );
        opened_rx.recv().unwrap();

        let error = capture_opened_app_definition_file_bounded_under_root(
            directory.path(),
            "template.cfg",
            1024,
        )
        .expect_err("a FIFO must not be admitted as a catalog file");
        assert_eq!(error.code, "app_definition_path_invalid");

        release_tx.send(()).unwrap();
        writer.join().unwrap();
        drop(reader);
    }

    #[cfg(unix)]
    #[test]
    fn user_template_capture_rejects_file_replaced_by_fifo_without_blocking() {
        use std::ffi::CString;
        use std::fs::OpenOptions;
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        use std::sync::mpsc;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("user-template.cfg");
        fs::write(&path, b"original template").unwrap();
        let (opened_tx, opened_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut writer = None;
        let result = capture_file_snapshot_with_limit_using(&path, Some(1024), |canonical_path| {
            fs::remove_file(canonical_path).unwrap();
            let path_c = CString::new(canonical_path.as_os_str().as_bytes()).unwrap();
            let result = unsafe { libc::mkfifo(path_c.as_ptr(), 0o600) };
            assert_eq!(result, 0, "FIFO replacement should be created");

            let writer_path = canonical_path.to_path_buf();
            writer = Some(std::thread::spawn(move || {
                let file = OpenOptions::new()
                    .write(true)
                    .open(writer_path)
                    .expect("writer should rendezvous with the opened FIFO");
                opened_tx.send(()).unwrap();
                let _ = release_rx.recv();
                drop(file);
            }));

            let file = open_snapshot_file(canonical_path)?;
            let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
            if flags == -1 || flags & libc::O_NONBLOCK == 0 {
                return Err(io::Error::other("snapshot file open must be nonblocking"));
            }
            opened_rx.recv().map_err(io::Error::other)?;
            Ok(file)
        });
        release_tx.send(()).unwrap();
        writer
            .expect("FIFO writer should be started")
            .join()
            .unwrap();

        let error = result.expect_err("a replaced special file must be rejected");
        assert_eq!(error.code, "app_definition_stale_state");
    }

    #[cfg(unix)]
    #[test]
    fn confined_capture_rejects_catalog_root_replaced_by_another_directory() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("catalog");
        let moved_root = directory.path().join("catalog-original");
        let replacement = directory.path().join("replacement");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&replacement).unwrap();
        fs::write(replacement.join("template.cfg"), b"outside=yes\n").unwrap();

        let error = capture_opened_app_definition_file_bounded_under_root_using(
            &root,
            "template.cfg",
            1024,
            |canonical_root| {
                fs::rename(canonical_root, &moved_root).unwrap();
                fs::rename(&replacement, canonical_root).unwrap();
                open_catalog_root(canonical_root)
            },
            || {},
        )
        .expect_err("a replaced root must not redirect a catalog read");

        assert_eq!(error.code, "app_definition_stale_state");
    }

    #[cfg(unix)]
    #[test]
    fn confined_capture_rejects_catalog_root_replacement_after_open() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("catalog");
        let moved_root = directory.path().join("catalog-original");
        let replacement = directory.path().join("replacement");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("template.cfg"), b"value=original\n").unwrap();
        fs::create_dir(&replacement).unwrap();
        fs::write(replacement.join("template.cfg"), b"value=replacement\n").unwrap();

        let error = capture_opened_app_definition_file_bounded_under_root_using(
            &root,
            "template.cfg",
            1024,
            |canonical_root| {
                let descriptor = open_catalog_root(canonical_root)?;
                fs::rename(canonical_root, &moved_root).unwrap();
                fs::rename(&replacement, canonical_root).unwrap();
                Ok(descriptor)
            },
            || {},
        )
        .expect_err("a root replaced after descriptor open must invalidate the capture");

        assert_eq!(error.code, "app_definition_stale_state");
    }

    #[cfg(unix)]
    #[test]
    fn confined_capture_rejects_intermediate_directory_replacement_after_read() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("catalog");
        let parent = root.join("templates");
        let original = parent.join("original");
        let moved = directory.path().join("moved-original");
        fs::create_dir_all(&original).unwrap();
        let original_file = original.join("template.cfg");
        fs::write(&original_file, b"value=original\n").unwrap();

        let error = capture_opened_app_definition_file_bounded_under_root_using(
            &root,
            "templates/original/template.cfg",
            1024,
            open_catalog_root,
            || {
                fs::rename(&original, &moved).unwrap();
                fs::create_dir(&original).unwrap();
                fs::hard_link(moved.join("template.cfg"), original_file).unwrap();
            },
        )
        .expect_err("a replaced intermediate directory must invalidate the captured path");

        assert_eq!(error.code, "app_definition_stale_state");
    }

    #[cfg(unix)]
    #[test]
    fn confined_capture_rejects_in_place_file_change_after_read() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("catalog");
        let template = root.join("template.cfg");
        fs::create_dir(&root).unwrap();
        fs::write(&template, b"value=old\n").unwrap();

        let error = capture_opened_app_definition_file_bounded_under_root_using(
            &root,
            "template.cfg",
            1024,
            open_catalog_root,
            || fs::write(&template, b"value=changed after capture\n").unwrap(),
        )
        .expect_err("a file changed after its bytes are read must invalidate the capture");

        assert_eq!(error.code, "app_definition_stale_state");
    }

    #[cfg(unix)]
    #[test]
    fn confined_capture_rejects_catalog_root_replaced_by_symlink() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("catalog");
        let moved_root = directory.path().join("catalog-original");
        let outside = directory.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("template.cfg"), b"outside=yes\n").unwrap();

        let error = capture_opened_app_definition_file_bounded_under_root_using(
            &root,
            "template.cfg",
            1024,
            |canonical_root| {
                fs::rename(canonical_root, &moved_root).unwrap();
                symlink(&outside, canonical_root).unwrap();
                open_catalog_root(canonical_root)
            },
            || {},
        )
        .expect_err("a symlinked replacement root must not redirect a catalog read");

        assert_eq!(error.code, "app_definition_file_unavailable");
    }

    #[cfg(unix)]
    #[test]
    fn confined_capture_rejects_catalog_root_replaced_by_fifo_without_blocking() {
        use std::ffi::CString;
        use std::fs::OpenOptions;
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        use std::sync::mpsc;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("catalog");
        let moved_root = directory.path().join("catalog-original");
        fs::create_dir(&root).unwrap();
        let (opened_tx, opened_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut writer = None;
        let result = capture_opened_app_definition_file_bounded_under_root_using(
            &root,
            "template.cfg",
            1024,
            |canonical_root| {
                fs::rename(canonical_root, &moved_root).unwrap();
                let root_c = CString::new(canonical_root.as_os_str().as_bytes()).unwrap();
                let result = unsafe { libc::mkfifo(root_c.as_ptr(), 0o600) };
                assert_eq!(result, 0, "FIFO replacement should be created");

                let writer_path = canonical_root.to_path_buf();
                writer = Some(std::thread::spawn(move || {
                    let file = OpenOptions::new()
                        .write(true)
                        .open(writer_path)
                        .expect("writer should rendezvous with the nonblocking root open");
                    opened_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    drop(file);
                }));

                let root_descriptor = open_catalog_root(canonical_root)?;
                let flags = unsafe { libc::fcntl(root_descriptor.as_raw_fd(), libc::F_GETFL) };
                assert_ne!(
                    flags, -1,
                    "catalog root descriptor flags should be readable"
                );
                assert_ne!(
                    flags & libc::O_NONBLOCK,
                    0,
                    "catalog root open must be nonblocking"
                );
                opened_rx.recv().expect("writer should open the FIFO");
                Ok(root_descriptor)
            },
            || {},
        );
        release_tx.send(()).unwrap();
        writer
            .expect("FIFO writer should be started")
            .join()
            .unwrap();

        let error = result.expect_err("a FIFO root must be rejected");
        assert_eq!(error.code, "app_definition_path_invalid");
    }

    #[cfg(unix)]
    #[test]
    fn opened_file_capture_rejects_symbolic_links() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target.yaml");
        let link = directory.path().join("link.yaml");
        fs::write(&target, b"raw: bytes\n").unwrap();
        symlink(&target, &link).unwrap();

        let error = capture_opened_app_definition_file(&link).unwrap_err();

        assert_eq!(error.code, "app_definition_path_invalid");
    }
    use crate::app_definition_admission::{
        admit_app_definition_save, AppDefinitionSaveContext, AppDefinitionSaveDestination,
    };
    use crate::authored_models::AppDefinitionV1;

    fn app(id: &str, package_id: &str) -> AppDefinitionV1 {
        crate::authored_models::parse_app_definition_yaml(&format!(
            "schema_version: 1\nkind: app_definition\nid: {id}\nname: Example App\npackage_id: {package_id}\n"
        )).unwrap()
    }

    fn write_app(path: &Path, app: &AppDefinitionV1) {
        fs::write(
            path,
            crate::authored_models::emit_app_definition_yaml(app).unwrap(),
        )
        .unwrap();
    }

    fn opened_context(path: &Path) -> AppDefinitionSaveContext {
        AppDefinitionSaveContext {
            opened_file: capture_opened_app_definition_file(path).unwrap(),
            authored_root: None,
            opened_catalog_identity: None,
            destination: AppDefinitionSaveDestination::OpenedFile,
        }
    }

    fn catalog() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("apps")).unwrap();
        fs::create_dir(root.path().join("recipes")).unwrap();
        root
    }

    fn save_as_context(root: &Path, path: &Path) -> AppDefinitionSaveContext {
        let mut context = opened_context(path);
        context.authored_root = Some(root.to_path_buf());
        context.destination = AppDefinitionSaveDestination::NewCatalogApp;
        context
    }

    #[test]
    #[cfg(unix)]
    fn unix_permission_change_before_final_check_rejects_replacement_and_preserves_existing_file() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.yaml");
        let opened = app("sample", "com.example.sample");
        write_app(&path, &opened);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let original_bytes = fs::read(&path).unwrap();
        let original_inode = fs::metadata(&path).unwrap().ino();
        let mut edited = opened.clone();
        edited.description = Some("Rejected update".to_string());
        let admission = admit_app_definition_save(&edited, &opened_context(&path));
        assert!(admission.can_save(), "{:?}", admission.diagnostics);

        let error = persist_app_definition_with_hook(&edited, &admission, || {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        })
        .unwrap_err();

        assert_eq!(error.code, "app_definition_stale_state");
        assert_eq!(fs::read(&path).unwrap(), original_bytes);
        let current = fs::metadata(&path).unwrap();
        assert_eq!(current.ino(), original_inode);
        assert_eq!(current.permissions().mode() & 0o7777, 0o640);
    }

    #[test]
    fn save_as_rejects_a_new_destination_present_before_the_final_snapshot_check() {
        let root = catalog();
        let external = tempfile::tempdir().unwrap();
        let opened_path = external.path().join("draft.yaml");
        let opened = app("sample", "com.example.sample");
        write_app(&opened_path, &opened);
        let admission =
            admit_app_definition_save(&opened, &save_as_context(root.path(), &opened_path));
        assert!(admission.can_save(), "{:?}", admission.diagnostics);
        let destination = root.path().join("apps/sample.yaml");
        let conflicting_bytes = b"owner-created this destination after admission".to_vec();

        let error = persist_app_definition_with_hook(&opened, &admission, || {
            fs::write(&destination, &conflicting_bytes).unwrap();
        })
        .unwrap_err();

        assert_eq!(error.code, "app_definition_stale_state");
        assert_eq!(fs::read(destination).unwrap(), conflicting_bytes);
        assert!(!fs::read(opened_path).unwrap().is_empty());
    }
}
