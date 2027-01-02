//! Resolves and pins the durable, per-user Engine state directory.
//!
//! The resolver keeps a permanent lock outside the Engine state directory so
//! every process agrees on one root before it can begin a mutation. Root
//! selection records are immutable: an interrupted Linux initialization resumes
//! the exact path saved in its intent, and a completed initialization never
//! follows a later `XDG_STATE_HOME` change.

use std::{
    error::Error,
    fmt,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const RECORD_HEADER: &str = "EMU-CHEF-ENGINE-ROOT\n1\n";
const MAX_RECORD_BYTES: u64 = 16 * 1024;
static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// Failure to select or safely establish an Engine state root.
#[derive(Debug)]
pub(crate) enum RootError {
    /// Another process currently owns the per-user Engine lock.
    Busy { path: PathBuf },
    /// A path or durable record conflicts with the established root identity.
    Integrity { path: PathBuf, reason: String },
    /// The host cannot establish a required filesystem or locking guarantee.
    Io {
        operation: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    /// Required operating-system configuration is absent or invalid.
    Configuration { reason: String },
}

impl fmt::Display for RootError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy { path } => write!(
                formatter,
                "another process holds the Engine lock at {}",
                path.display()
            ),
            Self::Integrity { path, reason } => {
                write!(
                    formatter,
                    "Engine root state at {}: {reason}",
                    path.display()
                )
            }
            Self::Io {
                operation,
                path,
                source,
            } => write!(
                formatter,
                "could not {operation} at {}: {source}",
                path.display()
            ),
            Self::Configuration { reason } => {
                write!(formatter, "invalid Engine root configuration: {reason}")
            }
        }
    }
}

impl Error for RootError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// A resolved Engine root with its cross-process lock held for its lifetime.
pub(crate) struct ResolvedRoot {
    pub(crate) state_root: PathBuf,
    #[cfg(test)]
    pub(crate) mutation_lock_path: PathBuf,
    needs_initialization: bool,
    witness_path: PathBuf,
    intent_path: Option<PathBuf>,
    binding_path: Option<PathBuf>,
    _lock_file: File,
}

impl ResolvedRoot {
    /// Returns the durable directory selected for Engine state.
    pub(crate) fn state_root(&self) -> &Path {
        &self.state_root
    }

    /// Reports whether the caller still needs to durably initialize Engine state.
    pub(crate) fn needs_initialization(&self) -> bool {
        self.needs_initialization
    }

    /// Records that the caller has durably initialized the Engine state layout.
    ///
    /// The witness is written only after the root directory has been flushed.
    /// The caller remains responsible for flushing any nested layout it creates.
    pub(crate) fn mark_initialized(&mut self) -> Result<(), RootError> {
        ensure_engine_state_directory(
            &self.state_root,
            EngineStateDirectoryMode::ExistingUnwitnessed,
        )?;

        if let (Some(intent_path), Some(binding_path)) = (&self.intent_path, &self.binding_path) {
            let intent = read_record(intent_path, "intent")?
                .ok_or_else(|| integrity(intent_path, "the initialization intent is missing"))?;
            let binding = read_record(binding_path, "binding")?
                .ok_or_else(|| integrity(binding_path, "the root binding is missing"))?;
            if intent != self.state_root || binding != self.state_root {
                return Err(integrity(
                    &self.state_root,
                    "the initialization intent or root binding changed",
                ));
            }
        }

        write_record_if_missing(&self.witness_path, "witness", &self.state_root)?;
        self.needs_initialization = false;
        Ok(())
    }
}

#[cfg(test)]
impl ResolvedRoot {
    pub(super) fn for_test(state_root: PathBuf, needs_initialization: bool) -> Self {
        fs::create_dir_all(&state_root).expect("create temporary Engine root");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&state_root, fs::Permissions::from_mode(0o700))
                .expect("make the temporary Engine root private");
        }
        let mutation_lock_path = state_root.join("mutation.lock");
        let lock_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&mutation_lock_path)
            .expect("create temporary Engine lock");
        lock_file.try_lock().expect("lock temporary Engine root");

        Self {
            witness_path: state_root.join("root.witness"),
            state_root,
            mutation_lock_path,
            needs_initialization,
            intent_path: None,
            binding_path: None,
            _lock_file: lock_file,
        }
    }

    #[cfg(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64")
    ))]
    pub(super) fn fixture_lease(&self) -> io::Result<File> {
        self._lock_file.try_clone()
    }

    pub(super) fn release_fixture_lock(self) {
        // Other tests can fork while this fixture is open. Release the lock
        // explicitly so those children cannot delay the next fixture step.
        self._lock_file.unlock().expect("release fixture lock");
    }
}

/// Resolves the platform's fixed Engine state root and acquires its permanent lock.
pub(crate) fn resolve_engine_root() -> Result<ResolvedRoot, RootError> {
    let inputs = RootInputs::from_environment()?;
    resolve_with_inputs(inputs, HostPlatform::current()?)
}

/// Opens an initialized Engine root without creating first-run root records.
pub(crate) fn resolve_existing_engine_root() -> Result<Option<ResolvedRoot>, RootError> {
    let inputs = RootInputs::from_environment()?;
    resolve_existing_with_inputs(inputs, HostPlatform::current()?)
}

#[derive(Clone, Debug)]
struct RootInputs {
    home: PathBuf,
    xdg_state_home: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
}

impl RootInputs {
    fn from_environment() -> Result<Self, RootError> {
        let account = super::account::AccountDirectories::current().map_err(|error| {
            RootError::Configuration {
                reason: format!("cannot resolve the current OS account: {error}"),
            }
        })?;
        let xdg_state_home = super::account::AccountDirectories::xdg_directory("XDG_STATE_HOME");
        Ok(Self {
            home: account.home,
            xdg_state_home,
            local_app_data: account.local_app_data,
        })
    }
}

/// Identifies an Engine root layout independently of the host running its tests.
/// The production constructor selects one variant per target; the shared resolver
/// keeps every supported platform layout available to the same code path.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
enum HostPlatform {
    Linux,
    MacOs,
    Windows,
}

impl HostPlatform {
    fn current() -> Result<Self, RootError> {
        #[cfg(target_os = "linux")]
        {
            return Ok(Self::Linux);
        }
        #[cfg(target_os = "macos")]
        {
            return Ok(Self::MacOs);
        }
        #[cfg(target_os = "windows")]
        {
            return Ok(Self::Windows);
        }
        #[allow(unreachable_code)]
        Err(RootError::Configuration {
            reason: "this operating system has no qualified Engine root layout".to_string(),
        })
    }
}

fn resolve_with_inputs(
    inputs: RootInputs,
    platform: HostPlatform,
) -> Result<ResolvedRoot, RootError> {
    let home = normalize_absolute(&inputs.home)?;
    match platform {
        HostPlatform::Linux => resolve_linux(&inputs, &home),
        HostPlatform::MacOs => {
            let state_root =
                normalize_absolute(&home.join("Library/Application Support/EmuChef/Engine"))?;
            resolve_fixed_root(state_root)
        }
        HostPlatform::Windows => {
            let local_app_data =
                inputs
                    .local_app_data
                    .as_ref()
                    .ok_or_else(|| RootError::Configuration {
                        reason: "LOCALAPPDATA is not set".to_string(),
                    })?;
            let state_root = normalize_absolute(&local_app_data.join("EmuChef/Engine"))?;
            resolve_fixed_root(state_root)
        }
    }
}

fn resolve_existing_with_inputs(
    inputs: RootInputs,
    platform: HostPlatform,
) -> Result<Option<ResolvedRoot>, RootError> {
    let home = normalize_absolute(&inputs.home)?;
    match platform {
        HostPlatform::Linux => resolve_existing_linux(&home),
        HostPlatform::MacOs => {
            let state_root =
                normalize_absolute(&home.join("Library/Application Support/EmuChef/Engine"))?;
            let witness = state_root
                .parent()
                .ok_or_else(|| RootError::Configuration {
                    reason: "the fixed Engine state root has no parent directory".to_string(),
                })?
                .join(".engine-root-witness");
            if !record_exists(&witness)? {
                return Ok(None);
            }
            resolve_fixed_root_existing(state_root).map(Some)
        }
        HostPlatform::Windows => {
            let local_app_data =
                inputs
                    .local_app_data
                    .as_ref()
                    .ok_or_else(|| RootError::Configuration {
                        reason: "LOCALAPPDATA is not set".to_string(),
                    })?;
            let state_root = normalize_absolute(&local_app_data.join("EmuChef/Engine"))?;
            let witness = state_root
                .parent()
                .ok_or_else(|| RootError::Configuration {
                    reason: "the fixed Engine state root has no parent directory".to_string(),
                })?
                .join(".engine-root-witness");
            if !record_exists(&witness)? {
                return Ok(None);
            }
            resolve_fixed_root_existing(state_root).map(Some)
        }
    }
}

fn resolve_existing_linux(home: &Path) -> Result<Option<ResolvedRoot>, RootError> {
    let state_base = normalize_absolute(&home.join(".local/state"))?;
    let fixed_anchor = state_base.join("emuchef");
    let anchor_witness = state_base.join("emuchef.anchor-witness");
    if !record_exists(&anchor_witness)? {
        return Ok(None);
    }

    let lock_path = state_base.join("emuchef-engine-mutation.lock");
    let lock_file = open_existing_permanent_lock(&lock_path)?;
    acquire_lock(&lock_file, &lock_path)?;

    let anchor = read_record(&anchor_witness, "anchor")?
        .ok_or_else(|| integrity(&anchor_witness, "the safety anchor witness is missing"))?;
    if anchor != fixed_anchor {
        return Err(integrity(
            &anchor_witness,
            "the fixed safety anchor does not match its witness",
        ));
    }
    if !is_directory_without_following_links(&fixed_anchor)? {
        return Err(integrity(
            &fixed_anchor,
            "a witnessed fixed safety anchor is missing",
        ));
    }
    ensure_existing_directory_durable(&fixed_anchor)?;
    let intent_path = fixed_anchor.join("engine-root-intent");
    let binding_path = fixed_anchor.join("engine-root-binding");
    let witness_path = fixed_anchor.join("engine-root-witness");
    let intent = read_record(&intent_path, "intent")?
        .ok_or_else(|| integrity(&intent_path, "the initialization intent is missing"))?;
    let binding = read_record(&binding_path, "binding")?
        .ok_or_else(|| integrity(&binding_path, "the root binding is missing"))?;
    let witnessed_root = read_record(&witness_path, "witness")?
        .ok_or_else(|| integrity(&witness_path, "the completed root witness is missing"))?;
    if intent != witnessed_root || binding != witnessed_root {
        return Err(integrity(
            &fixed_anchor,
            "the initialized Engine root records do not agree",
        ));
    }
    if !is_directory_without_following_links(&witnessed_root)? {
        return Err(integrity(
            &witnessed_root,
            "a witnessed Engine state directory is missing",
        ));
    }
    ensure_engine_state_directory(&witnessed_root, EngineStateDirectoryMode::Witnessed)?;
    Ok(Some(ResolvedRoot {
        state_root: witnessed_root,
        #[cfg(test)]
        mutation_lock_path: lock_path,
        needs_initialization: false,
        witness_path,
        intent_path: Some(intent_path),
        binding_path: Some(binding_path),
        _lock_file: lock_file,
    }))
}

fn resolve_fixed_root_existing(state_root: PathBuf) -> Result<ResolvedRoot, RootError> {
    let parent = state_root
        .parent()
        .ok_or_else(|| RootError::Configuration {
            reason: "the fixed Engine state root has no parent directory".to_string(),
        })?;
    let lock_parent = parent.parent().ok_or_else(|| RootError::Configuration {
        reason: "the fixed Engine mutation lock has no parent directory".to_string(),
    })?;
    let witness_path = parent.join(".engine-root-witness");
    let lock_path = lock_parent.join(".engine-mutation.lock");
    let lock_file = open_existing_permanent_lock(&lock_path)?;
    acquire_lock(&lock_file, &lock_path)?;
    let witnessed_root = read_record(&witness_path, "witness")?
        .ok_or_else(|| integrity(&witness_path, "the fixed Engine root witness is missing"))?;
    if witnessed_root != state_root {
        return Err(integrity(
            &witness_path,
            "the fixed Engine root differs from its outside-root witness",
        ));
    }
    if !is_directory_without_following_links(&state_root)? {
        return Err(integrity(
            &state_root,
            "a witnessed Engine state directory is missing",
        ));
    }
    ensure_engine_state_directory(&state_root, EngineStateDirectoryMode::Witnessed)?;
    Ok(ResolvedRoot {
        state_root,
        #[cfg(test)]
        mutation_lock_path: lock_path,
        needs_initialization: false,
        witness_path,
        intent_path: None,
        binding_path: None,
        _lock_file: lock_file,
    })
}

fn open_existing_permanent_lock(path: &Path) -> Result<File, RootError> {
    let parent = path.parent().ok_or_else(|| RootError::Configuration {
        reason: "the Engine lock path has no parent directory".to_string(),
    })?;
    ensure_existing_directory_durable(parent)?;

    let metadata = fs::symlink_metadata(path)
        .map_err(|error| io_error("inspect the existing Engine mutation lock", path, error))?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(integrity(path, "the permanent lock is not a regular file"));
    }

    let mut options = OpenOptions::new();
    options.read(true).write(true);
    let file = options
        .open(path)
        .map_err(|error| io_error("open the existing Engine mutation lock", path, error))?;
    file.sync_all()
        .map_err(|error| io_error("flush the existing Engine mutation lock", path, error))?;
    sync_directory(parent)?;
    Ok(file)
}

fn resolve_linux(inputs: &RootInputs, home: &Path) -> Result<ResolvedRoot, RootError> {
    let state_base = normalize_absolute(&home.join(".local/state"))?;
    let fixed_anchor = state_base.join("emuchef");
    let anchor_witness_path = state_base.join("emuchef.anchor-witness");
    let lock_path = state_base.join("emuchef-engine-mutation.lock");
    let intent_path = fixed_anchor.join("engine-root-intent");
    let binding_path = fixed_anchor.join("engine-root-binding");
    let witness_path = fixed_anchor.join("engine-root-witness");

    ensure_directory_durable(&state_base)?;

    // The metadata-only check prevents recreating a permanent lock after a root was initialized.
    let anchor_witness_exists = path_entry_exists(&anchor_witness_path)?;
    let lock_exists = path_entry_exists(&lock_path)?;
    if anchor_witness_exists && !lock_exists {
        return Err(integrity(
            &lock_path,
            "the permanent lock is missing from a witnessed safety anchor",
        ));
    }
    let (lock_file, lock_was_created) = open_permanent_lock(&lock_path)?;
    acquire_lock(&lock_file, &lock_path)?;

    let anchor_witness = read_record(&anchor_witness_path, "anchor")?;
    if anchor_witness.is_some() && lock_was_created {
        return Err(integrity(
            &lock_path,
            "the permanent lock is missing from a witnessed safety anchor",
        ));
    }
    match anchor_witness {
        Some(recorded_anchor) if recorded_anchor != fixed_anchor => {
            return Err(integrity(
                &anchor_witness_path,
                "the fixed safety anchor does not match its witness",
            ));
        }
        Some(_) if !is_directory_without_following_links(&fixed_anchor)? => {
            return Err(integrity(
                &fixed_anchor,
                "a witnessed fixed safety anchor is missing",
            ));
        }
        _ => {}
    }

    if !is_directory_without_following_links(&fixed_anchor)? {
        ensure_directory_durable(&fixed_anchor)?;
    } else {
        ensure_existing_directory_durable(&fixed_anchor)?;
    }

    if anchor_witness.is_none() && (record_exists(&binding_path)? || record_exists(&witness_path)?)
    {
        return Err(integrity(
            &anchor_witness_path,
            "a root binding or witness exists but the fixed-anchor witness is missing",
        ));
    }

    let witnessed_root = read_record(&witness_path, "witness")?;
    let needs_initialization = witnessed_root.is_none();
    let mut intent_root = read_record(&intent_path, "intent")?;
    let bound_root = read_record(&binding_path, "binding")?;

    if anchor_witness.is_none() {
        let selected_root = match intent_root.as_ref() {
            Some(intent_root) => intent_root.clone(),
            None => {
                let selected = selected_linux_root(inputs, home)?;
                let fallback = normalize_absolute(&home.join(".local/state/emuchef/engine"))?;
                for candidate in [&selected, &fallback] {
                    if is_directory_without_following_links(candidate)?
                        && fs::read_dir(candidate)
                            .map_err(|error| {
                                io_error("inspect unbound Engine state", candidate, error)
                            })?
                            .next()
                            .transpose()
                            .map_err(|error| {
                                io_error("inspect unbound Engine state", candidate, error)
                            })?
                            .is_some()
                    {
                        return Err(integrity(
                            candidate,
                            "unbound Engine state exists without an initialization intent",
                        ));
                    }
                }
                selected
            }
        };
        write_record_if_missing(&intent_path, "intent", &selected_root)?;
        intent_root = Some(selected_root);
        write_record_if_missing(&anchor_witness_path, "anchor", &fixed_anchor)?;
    } else if witnessed_root.is_none() && intent_root.is_none() && bound_root.is_none() {
        return Err(integrity(
            &anchor_witness_path,
            "the fixed-anchor witness exists without an initialization intent",
        ));
    }

    let state_root = if let Some(witnessed_root) = witnessed_root {
        if !is_directory_without_following_links(&witnessed_root)? {
            return Err(integrity(
                &witnessed_root,
                "a witnessed Engine state directory is missing",
            ));
        }
        let intent_root = intent_root
            .ok_or_else(|| integrity(&intent_path, "the initialization intent is missing"))?;
        if intent_root != witnessed_root {
            return Err(integrity(
                &intent_path,
                "the initialization intent differs from the completed root witness",
            ));
        }
        if let Some(bound_root) = bound_root {
            if bound_root != witnessed_root {
                return Err(integrity(
                    &binding_path,
                    "the root binding differs from the completed root witness",
                ));
            }
        } else {
            write_record_if_missing(&binding_path, "binding", &witnessed_root)?;
        }
        witnessed_root
    } else {
        if bound_root.is_some() && intent_root.is_none() {
            return Err(integrity(
                &binding_path,
                "a root binding exists without its initialization intent",
            ));
        }
        let selected_root = match intent_root {
            Some(intent_root) => intent_root,
            None => selected_linux_root(inputs, home)?,
        };
        if let Some(bound_root) = bound_root.as_ref() {
            if bound_root != &selected_root {
                return Err(integrity(
                    &binding_path,
                    "the root binding differs from the initialization intent",
                ));
            }
        } else if !record_exists(&intent_path)? {
            // The intent must be durable before any directory at this path is created.
            write_record_if_missing(&intent_path, "intent", &selected_root)?;
        }

        let target_exists = is_directory_without_following_links(&selected_root)?;
        if !target_exists && bound_root.is_some() {
            return Err(integrity(
                &selected_root,
                "a bound Engine state directory is missing before initialization completed",
            ));
        }
        let directory_mode = if bound_root.is_some() {
            EngineStateDirectoryMode::ExistingUnwitnessed
        } else {
            EngineStateDirectoryMode::FirstUse
        };
        ensure_engine_state_directory(&selected_root, directory_mode)?;
        if bound_root.is_none() {
            write_record_if_missing(&binding_path, "binding", &selected_root)?;
        }
        selected_root
    };

    let directory_mode = if needs_initialization {
        EngineStateDirectoryMode::ExistingUnwitnessed
    } else {
        EngineStateDirectoryMode::Witnessed
    };
    ensure_engine_state_directory(&state_root, directory_mode)?;
    Ok(ResolvedRoot {
        state_root,
        #[cfg(test)]
        mutation_lock_path: lock_path,
        needs_initialization,
        witness_path,
        intent_path: Some(intent_path),
        binding_path: Some(binding_path),
        _lock_file: lock_file,
    })
}

fn selected_linux_root(inputs: &RootInputs, home: &Path) -> Result<PathBuf, RootError> {
    let state_home = match inputs.xdg_state_home.as_ref() {
        Some(path) => normalize_absolute(path)?,
        None => normalize_absolute(&home.join(".local/state"))?,
    };
    normalize_absolute(&state_home.join("emuchef/engine"))
}

fn resolve_fixed_root(state_root: PathBuf) -> Result<ResolvedRoot, RootError> {
    let parent = state_root
        .parent()
        .ok_or_else(|| RootError::Configuration {
            reason: "the fixed Engine state root has no parent directory".to_string(),
        })?;
    let lock_parent = parent.parent().ok_or_else(|| RootError::Configuration {
        reason: "the fixed Engine mutation lock has no parent directory".to_string(),
    })?;
    let witness_path = parent.join(".engine-root-witness");
    let lock_path = lock_parent.join(".engine-mutation.lock");

    ensure_directory_durable(lock_parent)?;
    // Inspect only path presence before locking so a missing permanent lock is not recreated.
    let witness_exists = path_entry_exists(&witness_path)?;
    let lock_exists = path_entry_exists(&lock_path)?;
    if witness_exists && !lock_exists {
        return Err(integrity(
            &lock_path,
            "the permanent lock is missing from an initialized Engine root",
        ));
    }

    let (lock_file, lock_was_created) = open_permanent_lock(&lock_path)?;
    acquire_lock(&lock_file, &lock_path)?;
    let witnessed_root = read_record(&witness_path, "witness")?;
    if witnessed_root.is_some() && lock_was_created {
        return Err(integrity(
            &lock_path,
            "the permanent lock is missing from an initialized Engine root",
        ));
    }
    if let Some(witnessed_root) = witnessed_root.as_ref() {
        if witnessed_root != &state_root {
            return Err(integrity(
                &witness_path,
                "the fixed Engine root differs from its outside-root witness",
            ));
        }
        if !is_directory_without_following_links(&state_root)? {
            return Err(integrity(
                &state_root,
                "a witnessed Engine state directory is missing",
            ));
        }
    }

    let directory_mode = if witnessed_root.is_some() {
        EngineStateDirectoryMode::Witnessed
    } else {
        EngineStateDirectoryMode::FirstUse
    };
    ensure_engine_state_directory(&state_root, directory_mode)?;
    let needs_initialization = witnessed_root.is_none();

    Ok(ResolvedRoot {
        state_root,
        #[cfg(test)]
        mutation_lock_path: lock_path,
        needs_initialization,
        witness_path,
        intent_path: None,
        binding_path: None,
        _lock_file: lock_file,
    })
}

fn open_permanent_lock(path: &Path) -> Result<(File, bool), RootError> {
    let parent = path.parent().ok_or_else(|| RootError::Configuration {
        reason: "the Engine lock path has no parent directory".to_string(),
    })?;
    ensure_existing_directory_durable(parent)?;

    let mut options = OpenOptions::new();
    options.read(true).write(true);
    set_private_file_mode(&mut options);

    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return Err(integrity(path, "the permanent lock is not a regular file"));
            }
            let file = options
                .open(path)
                .map_err(|error| io_error("open the permanent lock", path, error))?;
            file.sync_all()
                .map_err(|error| io_error("flush the permanent lock", path, error))?;
            sync_directory(parent)?;
            Ok((file, false))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            options.create_new(true);
            match options.open(path) {
                Ok(file) => {
                    file.sync_all()
                        .map_err(|error| io_error("flush the permanent lock", path, error))?;
                    sync_directory(parent)?;
                    Ok((file, true))
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    open_permanent_lock(path)
                }
                Err(error) => Err(io_error("create the permanent lock", path, error)),
            }
        }
        Err(error) => Err(io_error("inspect the permanent lock", path, error)),
    }
}

fn acquire_lock(file: &File, path: &Path) -> Result<(), RootError> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => Err(RootError::Busy {
            path: path.to_path_buf(),
        }),
        Err(TryLockError::Error(source)) => {
            Err(io_error("acquire the permanent lock", path, source))
        }
    }
}

#[derive(Clone, Copy)]
enum EngineStateDirectoryMode {
    FirstUse,
    ExistingUnwitnessed,
    Witnessed,
}

/// Checks the Engine state root, creating it only during first use.
///
/// A recorded root must still exist. Existing permissions are tightened only
/// after the root witness confirms its identity.
#[cfg(unix)]
fn ensure_engine_state_directory(
    path: &Path,
    mode: EngineStateDirectoryMode,
) -> Result<(), RootError> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

    let create_if_missing = matches!(mode, EngineStateDirectoryMode::FirstUse);
    let witness_verified = matches!(mode, EngineStateDirectoryMode::Witnessed);
    let parent = path.parent().ok_or_else(|| RootError::Configuration {
        reason: "the Engine state directory has no parent".to_string(),
    })?;
    if create_if_missing {
        ensure_directory_durable(parent)?;
    } else {
        ensure_existing_directory_durable(parent)?;
    }

    let created = match fs::symlink_metadata(path) {
        Ok(_) => false,
        Err(error) if error.kind() == io::ErrorKind::NotFound && create_if_missing => {
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(path) {
                Ok(()) => true,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                Err(error) => {
                    return Err(io_error("create the Engine state directory", path, error))
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(integrity(
                path,
                "a recorded Engine state directory is missing",
            ));
        }
        Err(error) => return Err(io_error("inspect the Engine state directory", path, error)),
    };

    let metadata = fs::symlink_metadata(path)
        .map_err(|error| io_error("inspect the Engine state directory", path, error))?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return Err(integrity(
            path,
            "the Engine state root is not a real directory",
        ));
    }

    let parent_metadata = fs::symlink_metadata(parent)
        .map_err(|error| io_error("inspect the Engine state parent", parent, error))?;
    if parent_metadata.file_type().is_symlink() || !parent_metadata.file_type().is_dir() {
        return Err(integrity(
            parent,
            "the Engine state parent is not a real directory",
        ));
    }
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(integrity(
            path,
            "the Engine state root is not owned by the current user",
        ));
    }
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
    let directory = options.open(path).map_err(|error| {
        io_error(
            "open the Engine state directory without following links",
            path,
            error,
        )
    })?;
    let opened = directory
        .metadata()
        .map_err(|error| io_error("inspect the open Engine state directory", path, error))?;
    if !opened.file_type().is_dir()
        || opened.dev() != metadata.dev()
        || opened.ino() != metadata.ino()
        || opened.uid() != metadata.uid()
    {
        return Err(integrity(
            path,
            "the Engine state directory changed while opening",
        ));
    }

    if opened.permissions().mode() & 0o777 != 0o700 {
        if !created && !witness_verified {
            return Err(integrity(
                path,
                "an unverified Engine state directory does not have private permissions",
            ));
        }
        directory
            .set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|error| io_error("set private Engine state permissions", path, error))?;
    }
    if directory
        .metadata()
        .map_err(|error| io_error("verify Engine state permissions", path, error))?
        .permissions()
        .mode()
        & 0o777
        != 0o700
    {
        return Err(integrity(
            path,
            "the Engine state root could not be made private",
        ));
    }

    sync_directory(parent)?;
    directory
        .sync_all()
        .map_err(|error| io_error("flush the Engine state directory", path, error))
}

#[cfg(not(unix))]
fn ensure_engine_state_directory(
    path: &Path,
    mode: EngineStateDirectoryMode,
) -> Result<(), RootError> {
    match mode {
        EngineStateDirectoryMode::FirstUse => ensure_directory_durable(path),
        EngineStateDirectoryMode::ExistingUnwitnessed | EngineStateDirectoryMode::Witnessed => {
            ensure_existing_directory_durable(path)
        }
    }
}

fn ensure_directory_durable(path: &Path) -> Result<(), RootError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                return Err(integrity(path, "the selected path is not a real directory"));
            }
            if let Some(parent) = path.parent().filter(|parent| *parent != path) {
                sync_directory(parent)?;
            }
            sync_directory(path)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or_else(|| RootError::Configuration {
                reason: "the selected directory has no parent".to_string(),
            })?;
            ensure_directory_durable(parent)?;
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let metadata = fs::symlink_metadata(path)
                        .map_err(|error| io_error("inspect the created directory", path, error))?;
                    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                        return Err(integrity(path, "the selected path is not a real directory"));
                    }
                }
                Err(error) => return Err(io_error("create the selected directory", path, error)),
            }
            sync_directory(parent)?;
            sync_directory(path)
        }
        Err(error) => Err(io_error("inspect the selected directory", path, error)),
    }
}

fn ensure_existing_directory_durable(path: &Path) -> Result<(), RootError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| io_error("inspect the existing directory", path, error))?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return Err(integrity(path, "the selected path is not a real directory"));
    }
    if let Some(parent) = path.parent().filter(|parent| *parent != path) {
        sync_directory(parent)?;
    }
    sync_directory(path)
}

fn is_directory_without_following_links(path: &Path) -> Result<bool, RootError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                Err(integrity(path, "the selected path is not a real directory"))
            } else {
                Ok(true)
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error("inspect the selected directory", path, error)),
    }
}

fn record_exists(path: &Path) -> Result<bool, RootError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                Err(integrity(path, "the durable record is not a regular file"))
            } else {
                Ok(true)
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error("inspect the durable record", path, error)),
    }
}

fn path_entry_exists(path: &Path) -> Result<bool, RootError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error("inspect path entry", path, error)),
    }
}

fn read_record(path: &Path, kind: &str) -> Result<Option<PathBuf>, RootError> {
    if !record_exists(path)? {
        return Ok(None);
    }
    let parent = path.parent().ok_or_else(|| RootError::Configuration {
        reason: "a durable record has no parent directory".to_string(),
    })?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| io_error("open the durable record", path, error))?;
    file.sync_all()
        .map_err(|error| io_error("re-flush the durable record", path, error))?;
    sync_directory(parent)?;

    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| io_error("read the durable record", path, error))?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(integrity(path, "the durable record is too large"));
    }
    decode_record(&bytes, kind)
        .map(Some)
        .map_err(|reason| integrity(path, reason))
}

fn write_record_if_missing(path: &Path, kind: &str, value: &Path) -> Result<(), RootError> {
    if let Some(existing) = read_record(path, kind)? {
        if existing != value {
            return Err(integrity(path, "the immutable durable record has changed"));
        }
        return Ok(());
    }
    write_record_atomically(path, kind, value)
}

fn write_record_atomically(path: &Path, kind: &str, value: &Path) -> Result<(), RootError> {
    let parent = path.parent().ok_or_else(|| RootError::Configuration {
        reason: "a durable record has no parent directory".to_string(),
    })?;
    ensure_existing_directory_durable(parent)?;

    let file_name = path
        .file_name()
        .ok_or_else(|| RootError::Configuration {
            reason: "a durable record has no file name".to_string(),
        })?
        .to_string_lossy();
    let temp_path = loop {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.tmp-{}-{id}", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        set_private_file_mode(&mut options);
        match options.open(&candidate) {
            Ok(mut file) => {
                let bytes = encode_record(kind, value)?;
                if let Err(error) = file.write_all(&bytes) {
                    let _ = fs::remove_file(&candidate);
                    return Err(io_error("write the durable record", &candidate, error));
                }
                file.sync_all()
                    .map_err(|error| io_error("flush the durable record", &candidate, error))?;
                break candidate;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error("create the durable record", &candidate, error)),
        }
    };

    match fs::hard_link(&temp_path, path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&temp_path);
            sync_directory(parent)?;
            let existing = read_record(path, kind)?;
            if existing.as_deref() == Some(value) {
                return Ok(());
            }
            return Err(integrity(
                path,
                "a conflicting immutable record already exists",
            ));
        }
        Err(error) => {
            let _ = fs::remove_file(&temp_path);
            return Err(io_error("publish the durable record", path, error));
        }
    }

    sync_directory(parent)?;
    fs::remove_file(&temp_path)
        .map_err(|error| io_error("remove the temporary durable record", &temp_path, error))?;
    sync_directory(parent)
}

fn encode_record(kind: &str, path: &Path) -> Result<Vec<u8>, RootError> {
    let normalized = normalize_absolute(path)?;
    let encoded_path = encode_path(&normalized)?;
    Ok(format!("{RECORD_HEADER}{kind}\n{encoded_path}\n").into_bytes())
}

fn decode_record(bytes: &[u8], expected_kind: &str) -> Result<PathBuf, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "the durable record is not UTF-8")?;
    let mut lines = text.split('\n');
    if lines.next() != Some("EMU-CHEF-ENGINE-ROOT")
        || lines.next() != Some("1")
        || lines.next() != Some(expected_kind)
    {
        return Err("the durable record has an unknown format or role".to_string());
    }
    let encoded_path = lines
        .next()
        .ok_or_else(|| "the durable record has no path".to_string())?;
    if lines.next() != Some("") || lines.next().is_some() {
        return Err("the durable record has trailing or missing data".to_string());
    }
    let path = decode_path(encoded_path)?;
    if !path.is_absolute() {
        return Err("the durable record contains a relative path".to_string());
    }
    Ok(path)
}

fn encode_path(path: &Path) -> Result<String, RootError> {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };
    #[cfg(windows)]
    let bytes = {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()
    };
    #[cfg(not(any(unix, windows)))]
    let bytes = return Err(RootError::Configuration {
        reason: "this platform cannot encode native paths for durable records".to_string(),
    });

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(encoded)
}

fn decode_path(encoded: &str) -> Result<PathBuf, String> {
    if !encoded.len().is_multiple_of(2) {
        return Err("the durable record path encoding is truncated".to_string());
    }
    let mut bytes = Vec::with_capacity(encoded.len() / 2);
    for pair in encoded.as_bytes().as_chunks::<2>().0 {
        let high = decode_hex_digit(pair[0])?;
        let low = decode_hex_digit(pair[1])?;
        bytes.push((high << 4) | low);
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        if bytes.len() % 2 != 0 {
            return Err("the durable record contains a truncated Windows path".to_string());
        }
        let wide = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect::<Vec<_>>();
        Ok(PathBuf::from(std::ffi::OsString::from_wide(&wide)))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = bytes;
        Err("this platform cannot decode native paths in durable records".to_string())
    }
}

fn decode_hex_digit(byte: u8) -> Result<u8, String> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err("the durable record path encoding is invalid".to_string()),
    }
}

fn normalize_absolute(path: &Path) -> Result<PathBuf, RootError> {
    if !path.is_absolute() {
        return Err(RootError::Configuration {
            reason: format!("{} is not an absolute path", path.display()),
        });
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(RootError::Configuration {
                        reason: "the selected path escapes its filesystem root".to_string(),
                    });
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    if !normalized.is_absolute() {
        return Err(RootError::Configuration {
            reason: "the selected path could not be normalized as absolute".to_string(),
        });
    }
    Ok(normalized)
}

fn set_private_file_mode(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = options;
}

fn sync_directory(path: &Path) -> Result<(), RootError> {
    #[cfg(unix)]
    {
        let directory = File::open(path)
            .map_err(|error| io_error("open a directory for synchronization", path, error))?;
        directory
            .sync_all()
            .map_err(|error| io_error("synchronize directory metadata", path, error))
    }
    #[cfg(windows)]
    {
        sync_windows_directory(path).map_err(|error| {
            io_error(
                "synchronize directory metadata with FlushFileBuffers",
                path,
                error,
            )
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(RootError::Configuration {
            reason: "this platform has no supported directory synchronization primitive"
                .to_string(),
        })
    }
}

#[cfg(windows)]
fn sync_windows_directory(path: &Path) -> io::Result<()> {
    super::platform_sync::sync_windows_directory(
        path,
        super::platform_sync::DirectoryFlushMode::Standard,
    )
}

fn integrity(path: &Path, reason: impl Into<String>) -> RootError {
    RootError::Integrity {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

fn io_error(operation: &'static str, path: &Path, source: io::Error) -> RootError {
    RootError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        decode_record, encode_record, ensure_directory_durable, normalize_absolute,
        open_permanent_lock, resolve_existing_with_inputs, resolve_with_inputs,
        write_record_atomically, HostPlatform, ResolvedRoot, RootError, RootInputs,
    };
    use std::{
        fs::{self, OpenOptions},
        path::{Path, PathBuf},
        process::{Command, Stdio},
        sync::atomic::{AtomicU64, Ordering},
        thread,
        time::{Duration, Instant},
    };

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

    struct TestRoot(PathBuf);

    impl TestRoot {
        fn new() -> Self {
            let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "emuchef-engine-root-test-{}-{id}",
                std::process::id()
            ));
            fs::create_dir(&path).expect("isolated test directory should be created");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn engine_state_root_is_private_and_only_verified_permissions_are_tightened() {
        use std::os::unix::fs::PermissionsExt;

        let temporary = TestRoot::new();
        let state_root = temporary.path().join("engine");
        super::ensure_engine_state_directory(
            &state_root,
            super::EngineStateDirectoryMode::FirstUse,
        )
        .expect("create a private Engine state directory");
        assert_eq!(
            fs::symlink_metadata(&state_root)
                .expect("inspect the private state root")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        fs::set_permissions(&state_root, fs::Permissions::from_mode(0o755))
            .expect("make an existing root too broad");
        assert!(super::ensure_engine_state_directory(
            &state_root,
            super::EngineStateDirectoryMode::ExistingUnwitnessed,
        )
        .is_err());
        assert_eq!(
            fs::symlink_metadata(&state_root)
                .expect("inspect the unchanged unverified root")
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        super::ensure_engine_state_directory(
            &state_root,
            super::EngineStateDirectoryMode::Witnessed,
        )
        .expect("tighten the identity-verified root");
        assert_eq!(
            fs::symlink_metadata(&state_root)
                .expect("inspect the tightened root")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        let outside = temporary.path().join("outside");
        fs::create_dir(&outside).expect("create a symlink target");
        let outside_mode = fs::symlink_metadata(&outside)
            .expect("inspect the symlink target")
            .permissions()
            .mode()
            & 0o777;
        let link = temporary.path().join("engine-link");
        std::os::unix::fs::symlink(&outside, &link).expect("create a symlinked root");
        assert!(super::ensure_engine_state_directory(
            &link,
            super::EngineStateDirectoryMode::Witnessed,
        )
        .is_err());
        assert_eq!(
            fs::symlink_metadata(&outside)
                .expect("inspect the untouched symlink target")
                .permissions()
                .mode()
                & 0o777,
            outside_mode
        );
    }

    fn linux_inputs(home: &Path, state_home: &Path) -> RootInputs {
        RootInputs {
            home: home.to_path_buf(),
            xdg_state_home: Some(state_home.to_path_buf()),
            local_app_data: None,
        }
    }

    fn fixed_inputs(home: &Path, local_app_data: &Path) -> RootInputs {
        RootInputs {
            home: home.to_path_buf(),
            xdg_state_home: None,
            local_app_data: Some(local_app_data.to_path_buf()),
        }
    }

    fn overwrite_root_record(path: &Path, kind: &str, value: &Path) {
        let record = encode_record(kind, value).expect("encode replacement root record");
        fs::write(path, record).expect("replace root record with test corruption");
    }

    fn is_integrity_error(result: Result<super::ResolvedRoot, RootError>) -> bool {
        matches!(result, Err(RootError::Integrity { .. }))
    }

    #[test]
    fn fixed_root_requires_local_app_data() {
        let root = TestRoot::new();
        let mut inputs = fixed_inputs(root.path(), root.path());
        inputs.local_app_data = None;

        assert!(matches!(
            resolve_with_inputs(inputs, HostPlatform::Windows),
            Err(RootError::Configuration { reason }) if reason.contains("LOCALAPPDATA")
        ));
    }

    #[test]
    fn linux_root_rejects_a_relative_xdg_state_home() {
        let root = TestRoot::new();
        let home = root.path().join("home");
        fs::create_dir(&home).expect("create test home");
        let inputs = linux_inputs(&home, Path::new("relative-state"));

        assert!(matches!(
            resolve_with_inputs(inputs, HostPlatform::Linux),
            Err(RootError::Configuration { .. })
        ));
    }

    #[test]
    fn initialization_witness_is_immutable_after_first_write() {
        let root = TestRoot::new();
        let mut resolved = ResolvedRoot::for_test(root.path().to_path_buf(), true);

        resolved
            .mark_initialized()
            .expect("write initialization witness");
        let witness_path = resolved.witness_path.clone();
        let witness = fs::read(&witness_path).expect("read initialization witness");
        resolved
            .mark_initialized()
            .expect("retain existing initialization witness");

        assert_eq!(
            fs::read(witness_path).expect("read retained initialization witness"),
            witness
        );
    }

    #[test]
    fn linux_initialization_rejects_a_changed_root_record() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("state");
        let mut resolved = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("initial root should resolve");
        let intent = resolved
            .intent_path
            .as_ref()
            .expect("Linux root has an initialization intent")
            .clone();
        let alternate = temp.path().join("alternate-root");
        overwrite_root_record(&intent, "intent", &alternate);

        assert!(matches!(
            resolved.mark_initialized(),
            Err(RootError::Integrity { .. })
        ));
    }

    #[test]
    fn linux_initialization_rejects_a_missing_intent_record() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("state");
        let mut resolved = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("initial root should resolve");
        let intent = resolved
            .intent_path
            .as_ref()
            .expect("Linux root has an initialization intent")
            .clone();
        fs::remove_file(&intent).expect("remove initialization intent");

        assert!(matches!(
            resolved.mark_initialized(),
            Err(RootError::Integrity { path, .. }) if path == intent
        ));
    }

    #[test]
    fn linux_initialization_rejects_a_missing_binding_record() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("state");
        let mut resolved = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("initial root should resolve");
        let binding = resolved
            .binding_path
            .as_ref()
            .expect("Linux root has a binding record")
            .clone();
        fs::remove_file(&binding).expect("remove root binding");

        assert!(matches!(
            resolved.mark_initialized(),
            Err(RootError::Integrity { path, .. }) if path == binding
        ));
    }

    #[test]
    fn linux_initialization_rejects_a_malformed_intent_record() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("state");
        let mut resolved = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("initial root should resolve");
        let intent = resolved
            .intent_path
            .as_ref()
            .expect("Linux root has an initialization intent")
            .clone();
        fs::write(&intent, b"malformed").expect("corrupt initialization intent");

        assert!(matches!(
            resolved.mark_initialized(),
            Err(RootError::Integrity { path, .. }) if path == intent
        ));
    }

    #[test]
    fn a_linux_root_record_without_its_fixed_anchor_witness_fails_closed() {
        let root = TestRoot::new();
        let home = root.path().join("home");
        let state_home = root.path().join("xdg-state");
        fs::create_dir(&home).expect("create test home");
        fs::create_dir(&state_home).expect("create test XDG state home");

        let mut resolved =
            resolve_with_inputs(linux_inputs(&home, &state_home), HostPlatform::Linux)
                .expect("resolve initial Linux root");
        resolved.mark_initialized().expect("write the root witness");
        resolved.release_fixture_lock();

        let anchor_witness = home.join(".local/state/emuchef.anchor-witness");
        fs::remove_file(anchor_witness).expect("remove only the fixed-anchor witness");

        assert!(is_integrity_error(resolve_with_inputs(
            linux_inputs(&home, &state_home),
            HostPlatform::Linux,
        )));
    }

    #[test]
    fn a_durable_record_cannot_be_replaced_with_a_different_root() {
        let root = TestRoot::new();
        let record_directory = root.path().join("records");
        let alternate_root = root.path().join("alternate");
        fs::create_dir(&record_directory).expect("create record directory");
        fs::create_dir(&alternate_root).expect("create alternate root");
        let record_path = record_directory.join("binding");

        write_record_atomically(&record_path, "binding", root.path())
            .expect("write initial durable record");
        write_record_atomically(&record_path, "binding", root.path())
            .expect("retain the identical durable record");
        assert!(matches!(
            write_record_atomically(&record_path, "binding", &alternate_root),
            Err(RootError::Integrity { .. })
        ));
    }

    #[test]
    fn durable_records_require_a_parent_and_file_name() {
        let root = TestRoot::new();

        assert!(matches!(
            write_record_atomically(Path::new(""), "record", root.path()),
            Err(RootError::Configuration { .. })
        ));
        assert!(matches!(
            write_record_atomically(&root.path().join(".."), "record", root.path()),
            Err(RootError::Configuration { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_directory_cannot_accept_a_durable_record() {
        use std::os::unix::fs::PermissionsExt;

        let root = TestRoot::new();
        let read_only = root.path().join("read-only");
        fs::create_dir(&read_only).expect("create record directory");
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o555))
            .expect("make record directory read-only");

        let result = write_record_atomically(&read_only.join("binding"), "binding", root.path());
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o755))
            .expect("restore record directory permissions");

        assert!(matches!(result, Err(RootError::Io { .. })));
    }

    #[test]
    fn existing_root_resolution_leaves_a_clean_fixed_root_untouched() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let local_app_data = temp.path().join("local-app-data");

        assert!(resolve_existing_with_inputs(
            fixed_inputs(&home, &local_app_data),
            HostPlatform::MacOs,
        )
        .expect("inspect absent fixed root")
        .is_none());
        assert!(!home.exists());
        assert!(!local_app_data.exists());
    }

    #[test]
    fn existing_root_resolution_leaves_a_clean_linux_anchor_untouched() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("xdg-state");

        assert!(
            resolve_existing_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux,)
                .expect("inspect absent Linux root")
                .is_none()
        );
        assert!(!home.exists());
        assert!(!xdg.exists());
    }

    #[test]
    fn existing_root_resolution_opens_a_completed_fixed_root() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let local_app_data = temp.path().join("local-app-data");
        let mut initial =
            resolve_with_inputs(fixed_inputs(&home, &local_app_data), HostPlatform::MacOs)
                .expect("initialize fixture root");
        initial
            .mark_initialized()
            .expect("mark fixture initialized");
        initial.release_fixture_lock();

        let existing =
            resolve_existing_with_inputs(fixed_inputs(&home, &local_app_data), HostPlatform::MacOs)
                .expect("open completed root")
                .expect("completed root exists");
        assert!(!existing.needs_initialization());
        existing.release_fixture_lock();
    }

    #[test]
    fn a_directory_cannot_serve_as_the_permanent_lock_file() {
        let root = TestRoot::new();
        let lock_path = root.path().join("mutation.lock");
        fs::create_dir(&lock_path).expect("create invalid lock path");

        assert!(matches!(
            open_permanent_lock(&lock_path),
            Err(RootError::Integrity { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_cannot_be_used_as_a_durable_engine_directory() {
        use std::os::unix::fs::symlink;

        let root = TestRoot::new();
        let target = root.path().join("target");
        let link = root.path().join("linked-state");
        fs::create_dir(&target).expect("create target directory");
        symlink(&target, &link).expect("create directory symlink");

        assert!(matches!(
            ensure_directory_durable(&link),
            Err(RootError::Integrity { .. })
        ));
    }

    #[test]
    fn durable_engine_directories_are_created_from_the_nearest_existing_parent() {
        let root = TestRoot::new();
        let nested = root.path().join("account/state/Engine");

        ensure_directory_durable(&nested).expect("create durable Engine directory tree");

        assert!(nested.is_dir());
        assert!(nested.parent().expect("nested parent").is_dir());
    }

    #[test]
    fn absolute_root_paths_are_normalized_without_parent_segments() {
        let root = TestRoot::new();
        let path = root.path().join("nested/../state");

        assert_eq!(
            normalize_absolute(&path).expect("normalize absolute root path"),
            root.path().join("state")
        );
    }

    #[test]
    fn linux_first_use_refuses_existing_unbound_state_in_either_candidate_root() {
        for (fallback_exists, xdg_exists) in [(true, false), (false, true), (true, true)] {
            let temp = TestRoot::new();
            let home = temp.path().join("home");
            let xdg = temp.path().join("xdg");
            let fallback = home.join(".local/state/emuchef/engine");
            let configured = xdg.join("emuchef/engine");
            for (present, path) in [(fallback_exists, &fallback), (xdg_exists, &configured)] {
                if present {
                    fs::create_dir_all(path).unwrap();
                    fs::write(path.join("state-format.json"), b"existing state").unwrap();
                }
            }
            assert!(matches!(
                resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux),
                Err(RootError::Integrity { .. })
            ));
            assert!(!home
                .join(".local/state/emuchef/engine-root-intent")
                .exists());
            for (present, path) in [(fallback_exists, &fallback), (xdg_exists, &configured)] {
                if present {
                    assert_eq!(
                        fs::read(path.join("state-format.json")).unwrap(),
                        b"existing state"
                    );
                } else {
                    assert!(!path.exists());
                }
            }
        }
    }

    #[test]
    fn linux_binding_prevents_xdg_rebinding_after_initialization() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let first_xdg = temp.path().join("state-a");
        let second_xdg = temp.path().join("state-b");

        let mut first = resolve_with_inputs(linux_inputs(&home, &first_xdg), HostPlatform::Linux)
            .expect("first root should resolve");
        let expected = first_xdg.join("emuchef/engine");
        assert_eq!(first.state_root(), expected);
        assert!(first.needs_initialization());
        first
            .mark_initialized()
            .expect("root witness should persist");
        assert!(!first.needs_initialization());
        first.release_fixture_lock();

        let second = resolve_with_inputs(linux_inputs(&home, &second_xdg), HostPlatform::Linux)
            .expect("a changed XDG value should not move the bound root");
        assert_eq!(second.state_root(), expected);
        assert!(!second.needs_initialization());
        assert!(!second_xdg.join("emuchef/engine").exists());
    }

    #[test]
    fn linux_missing_witnessed_target_fails_closed_without_recreation() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let first_xdg = temp.path().join("state-a");
        let second_xdg = temp.path().join("state-b");

        let mut resolved =
            resolve_with_inputs(linux_inputs(&home, &first_xdg), HostPlatform::Linux)
                .expect("initial root should resolve");
        let target = resolved.state_root().to_path_buf();
        resolved
            .mark_initialized()
            .expect("root witness should persist");
        resolved.release_fixture_lock();
        fs::remove_dir_all(&target).expect("test should remove the witnessed target");

        let result = resolve_with_inputs(linux_inputs(&home, &second_xdg), HostPlatform::Linux);
        assert!(is_integrity_error(result));
        assert!(!target.exists(), "a witnessed target must not be recreated");
        assert!(!second_xdg.join("emuchef/engine").exists());
    }

    #[test]
    fn mark_initialized_does_not_recreate_a_missing_state_root() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("state");
        let mut resolved = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("first-use root should resolve");
        let target = resolved.state_root().to_path_buf();
        fs::remove_dir_all(&target).expect("remove the uninitialized Engine state root");

        assert!(resolved.mark_initialized().is_err());
        assert!(
            !target.exists(),
            "initialization must not recreate the root"
        );
    }

    #[test]
    fn linux_interrupted_initialization_resumes_the_intent_target() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let first_xdg = temp.path().join("state-a");
        let second_xdg = temp.path().join("state-b");

        let first = resolve_with_inputs(linux_inputs(&home, &first_xdg), HostPlatform::Linux)
            .expect("initial root should resolve");
        let expected = first.state_root().to_path_buf();
        first.release_fixture_lock();

        let resumed = resolve_with_inputs(linux_inputs(&home, &second_xdg), HostPlatform::Linux)
            .expect("the durable intent should select the original target");
        assert_eq!(resumed.state_root(), expected);
        assert!(!second_xdg.join("emuchef/engine").exists());
    }

    #[test]
    fn linux_witness_restores_only_the_original_missing_binding() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let first_xdg = temp.path().join("state-a");
        let second_xdg = temp.path().join("state-b");

        let mut first = resolve_with_inputs(linux_inputs(&home, &first_xdg), HostPlatform::Linux)
            .expect("initial root should resolve");
        let expected = first.state_root().to_path_buf();
        first
            .mark_initialized()
            .expect("root witness should persist");
        let binding = first
            .binding_path
            .as_ref()
            .expect("Linux root has a binding")
            .clone();
        first.release_fixture_lock();
        fs::remove_file(binding).expect("test should remove the binding");

        let restored = resolve_with_inputs(linux_inputs(&home, &second_xdg), HostPlatform::Linux)
            .expect("witness should restore the prior binding");
        assert_eq!(restored.state_root(), expected);
    }

    #[test]
    fn linux_completed_root_rejects_changed_intent_and_binding_records() {
        for (record_name, kind) in [
            ("engine-root-intent", "intent"),
            ("engine-root-binding", "binding"),
        ] {
            let temp = TestRoot::new();
            let home = temp.path().join("home");
            let xdg = temp.path().join("state");
            let mut resolved = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
                .expect("initial root should resolve");
            resolved
                .mark_initialized()
                .expect("root witness should persist");
            let anchor = home.join(".local/state/emuchef");
            resolved.release_fixture_lock();

            overwrite_root_record(
                &anchor.join(record_name),
                kind,
                &temp.path().join("alternate-root"),
            );

            assert!(is_integrity_error(resolve_with_inputs(
                linux_inputs(&home, &xdg),
                HostPlatform::Linux
            )));
        }
    }

    #[test]
    fn linux_completed_root_rejects_a_binding_without_its_intent() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("state");
        let mut resolved = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("initial root should resolve");
        resolved
            .mark_initialized()
            .expect("root witness should persist");
        let intent = resolved
            .intent_path
            .as_ref()
            .expect("Linux root has an initialization intent")
            .clone();
        resolved.release_fixture_lock();
        fs::remove_file(intent).expect("remove initialization intent");

        assert!(is_integrity_error(resolve_with_inputs(
            linux_inputs(&home, &xdg),
            HostPlatform::Linux
        )));
    }

    #[test]
    fn linux_incomplete_initialization_rejects_a_binding_without_its_intent() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("state");
        let resolved = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("initial root should resolve");
        let intent = resolved
            .intent_path
            .as_ref()
            .expect("Linux root has an initialization intent")
            .clone();
        resolved.release_fixture_lock();
        fs::remove_file(intent).expect("remove initialization intent");

        assert!(is_integrity_error(resolve_with_inputs(
            linux_inputs(&home, &xdg),
            HostPlatform::Linux
        )));
    }

    #[test]
    fn linux_fixed_anchor_rejects_a_changed_anchor_witness() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("state");
        let resolved = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("initial root should resolve");
        resolved.release_fixture_lock();
        let anchor_witness = home.join(".local/state/emuchef.anchor-witness");
        overwrite_root_record(
            &anchor_witness,
            "anchor",
            &temp.path().join("alternate-anchor"),
        );

        assert!(is_integrity_error(resolve_with_inputs(
            linux_inputs(&home, &xdg),
            HostPlatform::Linux
        )));
    }

    #[test]
    fn linux_incomplete_initialization_rejects_a_conflicting_binding() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("state");
        let resolved = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("initial root should resolve");
        let binding = resolved
            .binding_path
            .as_ref()
            .expect("Linux root has a binding")
            .clone();
        resolved.release_fixture_lock();
        overwrite_root_record(&binding, "binding", &temp.path().join("alternate-root"));

        assert!(is_integrity_error(resolve_with_inputs(
            linux_inputs(&home, &xdg),
            HostPlatform::Linux
        )));
    }

    #[test]
    fn linux_bound_root_missing_before_initialization_fails_closed() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("state");
        let resolved = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("initial root should resolve");
        let state_root = resolved.state_root().to_path_buf();
        resolved.release_fixture_lock();
        fs::remove_dir_all(&state_root).expect("remove not-yet-initialized bound root");

        assert!(is_integrity_error(resolve_with_inputs(
            linux_inputs(&home, &xdg),
            HostPlatform::Linux
        )));
        assert!(!state_root.exists(), "a bound root must not be recreated");
    }

    #[test]
    fn durable_root_records_reject_invalid_roles_trailing_data_and_relative_paths() {
        for (bytes, kind) in [
            (
                b"EMU-CHEF-ENGINE-ROOT\n1\nother\n/absolute/path\n".as_slice(),
                "binding",
            ),
            (
                b"EMU-CHEF-ENGINE-ROOT\n1\nbinding\n/absolute/path\nextra\n".as_slice(),
                "binding",
            ),
            (
                b"EMU-CHEF-ENGINE-ROOT\n1\nbinding\n72656c61746976652f70617468\n".as_slice(),
                "binding",
            ),
            (
                b"EMU-CHEF-ENGINE-ROOT\n1\nbinding\n0\n".as_slice(),
                "binding",
            ),
            (
                b"EMU-CHEF-ENGINE-ROOT\n1\nbinding\ng0\n".as_slice(),
                "binding",
            ),
        ] {
            assert!(decode_record(bytes, kind).is_err());
        }
    }

    #[test]
    fn absolute_root_paths_normalize_parent_components_and_reject_root_escape() {
        let root = Path::new(if cfg!(windows) { r"C:\" } else { "/" });
        let normalized = normalize_absolute(&root.join("var/tmp/../lib"))
            .expect("parent components within the root should normalize");
        assert_eq!(normalized, root.join("var/lib"));
        assert!(matches!(
            normalize_absolute(&root.join("../escape")),
            Err(RootError::Configuration { .. })
        ));
    }

    #[test]
    fn a_fixed_anchor_witness_with_missing_root_records_cannot_rebind_xdg() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let first_xdg = temp.path().join("state-a");
        let second_xdg = temp.path().join("state-b");
        let mut resolved =
            resolve_with_inputs(linux_inputs(&home, &first_xdg), HostPlatform::Linux)
                .expect("initial root should resolve");
        let first_root = resolved.state_root().to_path_buf();
        resolved
            .mark_initialized()
            .expect("root witness should persist");
        let anchor = home.join(".local/state/emuchef");
        resolved.release_fixture_lock();

        for name in [
            "engine-root-intent",
            "engine-root-binding",
            "engine-root-witness",
        ] {
            fs::remove_file(anchor.join(name)).expect("remove recorded root identity");
        }

        let result = resolve_with_inputs(linux_inputs(&home, &second_xdg), HostPlatform::Linux);
        assert!(is_integrity_error(result));
        assert!(first_root.is_dir());
        assert!(!second_xdg.join("emuchef/engine").exists());
    }

    #[test]
    fn linux_missing_fixed_anchor_fails_closed_when_its_witness_remains() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("separate-state");
        let mut resolved = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("initial root should resolve");
        resolved
            .mark_initialized()
            .expect("root witness should persist");
        let anchor = home.join(".local/state/emuchef");
        resolved.release_fixture_lock();
        fs::remove_dir_all(anchor).expect("test should remove the fixed anchor");

        let result = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux);
        assert!(is_integrity_error(result));
        assert!(!home.join(".local/state/emuchef").exists());
    }

    #[cfg(unix)]
    #[test]
    fn linux_read_only_open_rejects_relocated_anchor_symlink_without_changing_records() {
        use std::os::unix::fs::symlink;

        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("separate-state");
        let mut initialized = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("initial root should resolve");
        initialized
            .mark_initialized()
            .expect("root should be initialized for the read-only open");
        let state_root = initialized.state_root().to_path_buf();
        initialized.release_fixture_lock();

        let existing = resolve_existing_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("the initialized fixed anchor should be readable")
            .expect("initialized root should be present");
        existing.release_fixture_lock();

        let state_base = home.join(".local/state");
        let anchor = state_base.join("emuchef");
        let relocated_anchor = temp.path().join("relocated-anchor");
        let anchor_witness = state_base.join("emuchef.anchor-witness");
        let lock_path = state_base.join("emuchef-engine-mutation.lock");
        let record_paths = [
            anchor.join("engine-root-intent"),
            anchor.join("engine-root-binding"),
            anchor.join("engine-root-witness"),
            anchor_witness.clone(),
            lock_path.clone(),
        ];
        let state_entries_before = fs::read_dir(&state_root)
            .expect("read initialized Engine state directory")
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        let records_before = record_paths
            .iter()
            .map(|path| fs::read(path).expect("read initialized root record"))
            .collect::<Vec<_>>();

        fs::rename(&anchor, &relocated_anchor).expect("relocate initialized anchor");
        symlink(&relocated_anchor, &anchor).expect("link fixed anchor to relocated directory");

        assert!(matches!(
            resolve_existing_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux),
            Err(RootError::Integrity { .. })
        ));
        let metadata = fs::symlink_metadata(&anchor).expect("inspect fixed anchor entry");
        assert!(metadata.file_type().is_symlink());
        for (path, expected) in record_paths.iter().zip(records_before) {
            let actual_path = if path.starts_with(&anchor) {
                relocated_anchor.join(path.strip_prefix(&anchor).unwrap())
            } else {
                path.clone()
            };
            assert_eq!(fs::read(actual_path).unwrap(), expected);
        }
        let state_entries_after = fs::read_dir(&state_root)
            .expect("read Engine state after rejected open")
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(state_entries_after, state_entries_before);
    }

    #[test]
    fn lock_is_reported_busy_only_when_another_resolver_holds_it() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("state");
        let first = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("first resolver should acquire the lock");
        let second = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux);
        assert!(matches!(second, Err(RootError::Busy { .. })));
        first.release_fixture_lock();

        let available = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux);
        assert!(available.is_ok(), "released lock should be available");
    }

    #[test]
    fn all_platform_resolvers_acquire_exclusion_before_reading_root_witnesses() {
        for platform in [
            HostPlatform::MacOs,
            HostPlatform::Windows,
            HostPlatform::Linux,
        ] {
            let temp = TestRoot::new();
            let home = temp.path().join("home");
            let local_app_data = temp.path().join("local-app-data");
            let xdg = temp.path().join("state");
            let inputs = if matches!(platform, HostPlatform::Linux) {
                linux_inputs(&home, &xdg)
            } else {
                fixed_inputs(&home, &local_app_data)
            };
            let mut first = resolve_with_inputs(inputs.clone(), platform)
                .expect("first resolver should acquire exclusion");
            first
                .mark_initialized()
                .expect("the first resolver should persist its witness");
            let witness = if matches!(platform, HostPlatform::Linux) {
                home.join(".local/state/emuchef.anchor-witness")
            } else {
                first.witness_path.clone()
            };
            fs::write(&witness, b"corrupt witness")
                .expect("corrupt the witness while the first resolver holds the lock");

            assert!(matches!(
                resolve_with_inputs(inputs.clone(), platform),
                Err(RootError::Busy { .. })
            ));
            first.release_fixture_lock();
            assert!(is_integrity_error(resolve_with_inputs(inputs, platform)));
        }
    }

    #[test]
    fn missing_permanent_lock_fails_closed_without_recreation() {
        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let xdg = temp.path().join("state");
        let mut resolved = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux)
            .expect("initial root should resolve");
        resolved
            .mark_initialized()
            .expect("root witness should persist");
        let lock_path = resolved.mutation_lock_path.clone();
        resolved.release_fixture_lock();
        fs::remove_file(&lock_path).expect("test should remove the permanent lock");

        let result = resolve_with_inputs(linux_inputs(&home, &xdg), HostPlatform::Linux);
        assert!(is_integrity_error(result));
        assert!(
            !lock_path.exists(),
            "a missing permanent lock must not be recreated"
        );
    }

    #[test]
    fn fixed_platform_roots_fail_closed_after_the_bound_directory_disappears() {
        let temp = TestRoot::new();
        let home = temp.path().join("home with spaces");
        let local_app_data = temp.path().join("local app data");
        for platform in [HostPlatform::MacOs, HostPlatform::Windows] {
            let mut root = resolve_with_inputs(fixed_inputs(&home, &local_app_data), platform)
                .expect("fixed root should initialize");
            let state_root = root.state_root().to_path_buf();
            root.mark_initialized()
                .expect("fixed root witness should persist");
            root.release_fixture_lock();
            fs::remove_dir_all(&state_root).expect("remove the bound Engine state directory");

            let result = resolve_with_inputs(fixed_inputs(&home, &local_app_data), platform);
            assert!(is_integrity_error(result));
            assert!(!state_root.exists());
        }
    }

    #[test]
    fn an_independent_process_holding_the_lock_is_classified_as_busy() {
        const CHILD_LOCK_PATH: &str = "EMU_CHEF_ENGINE_LOCK_CHILD_PATH";
        const CHILD_READY_PATH: &str = "EMU_CHEF_ENGINE_LOCK_CHILD_READY";
        const CHILD_RELEASE_PATH: &str = "EMU_CHEF_ENGINE_LOCK_CHILD_RELEASE";

        if let Some(lock_path) = std::env::var_os(CHILD_LOCK_PATH) {
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .open(lock_path)
                .expect("child should open the permanent lock");
            lock.try_lock()
                .expect("child should acquire the permanent lock");
            fs::write(
                std::env::var_os(CHILD_READY_PATH).expect("child ready path is supplied"),
                b"ready",
            )
            .expect("child should signal lock ownership");
            let release_path = PathBuf::from(
                std::env::var_os(CHILD_RELEASE_PATH).expect("child release path is supplied"),
            );
            let deadline = Instant::now() + Duration::from_secs(8);
            while !release_path.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(release_path.exists(), "parent should release the child");
            return;
        }

        let temp = TestRoot::new();
        let home = temp.path().join("home");
        let state_home = temp.path().join("state");
        let root = resolve_with_inputs(linux_inputs(&home, &state_home), HostPlatform::Linux)
            .expect("root should initialize");
        let lock_path = root.mutation_lock_path.clone();
        root.release_fixture_lock();

        let ready_path = temp.path().join("child-ready");
        let release_path = temp.path().join("child-release");
        let executable = std::env::current_exe().expect("test executable path");
        let mut child = Command::new(executable)
            .args([
                "an_independent_process_holding_the_lock_is_classified_as_busy",
                "--nocapture",
            ])
            .env(CHILD_LOCK_PATH, &lock_path)
            .env(CHILD_READY_PATH, &ready_path)
            .env(CHILD_RELEASE_PATH, &release_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn independent lock holder");

        let deadline = Instant::now() + Duration::from_secs(8);
        while !ready_path.exists() && Instant::now() < deadline {
            if let Some(status) = child.try_wait().expect("check child startup") {
                panic!("lock holder exited before acquiring the lock: {status}");
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(ready_path.exists(), "child should acquire the lock");

        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("parent should open the permanent lock");
        assert!(matches!(
            super::acquire_lock(&lock, &lock_path),
            Err(RootError::Busy { .. })
        ));

        fs::write(&release_path, b"release").expect("release the child lock holder");
        let status = child.wait().expect("wait for lock holder");
        assert!(status.success(), "lock holder should exit cleanly");
    }
}
