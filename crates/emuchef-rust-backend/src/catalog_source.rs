//! Catalog-source resolution for product planning and discovery.
//!
//! A source resolves to an immutable local snapshot. Planner and executor code
//! consume only that snapshot, so a future cached remote source can populate a
//! local directory without changing planning semantics. This module performs
//! no networking or update checks.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const CATALOG_DIRECTORIES: &[&str] = &["apps", "recipes", "device_profiles", "device_plans"];
type NormalizedCatalogPath = (String, PathBuf);
type RetainedCatalogDocuments = std::collections::BTreeMap<String, Vec<u8>>;

/// Stable source classifications exposed by the additive product protocol.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSourceKind {
    Bundled,
    LocalDirectory,
    /// Reserved for a future resolver that materializes a verified remote
    /// catalog into a local cache. Phase 0 deliberately has no implementation.
    CachedRemote,
}

/// Optional content integrity, independent from source identity and version.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogContentDigest {
    pub algorithm: String,
    pub value: String,
}

impl CatalogContentDigest {
    pub fn sha256(value: impl Into<String>) -> Self {
        Self {
            algorithm: "sha256".to_string(),
            value: value.into(),
        }
    }
}

/// Identity metadata carried by product-facing catalog and plan DTOs.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogIdentity {
    pub source_kind: CatalogSourceKind,
    pub source_id: String,
    pub version: Option<String>,
    pub cache_key: Option<String>,
    pub content_digest: Option<CatalogContentDigest>,
}

/// A source-neutral, locally readable catalog snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogSnapshot {
    root: PathBuf,
    identity: Option<CatalogIdentity>,
}

impl CatalogSnapshot {
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn identity(&self) -> Option<&CatalogIdentity> {
        self.identity.as_ref()
    }

    /// Adapt the legacy `authoredRoot` contract without inventing product
    /// identity or integrity metadata.
    pub fn legacy_local(root: impl AsRef<Path>) -> Result<Self, CatalogSourceError> {
        resolve_root(root.as_ref()).map(|root| Self {
            root,
            identity: None,
        })
    }
}

/// The file bytes and digest captured for one guarded planning invocation.
///
/// Consumers parse these retained bytes instead of reopening authored files.
/// A later capture is used only to check whether the source has changed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CapturedCatalog {
    root: PathBuf,
    files: Vec<CapturedCatalogFile>,
    template_references: std::collections::BTreeMap<String, String>,
    template_path_kinds: std::collections::BTreeMap<String, CapturedTemplatePathKind>,
    content_sha256: [u8; 32],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CapturedTemplatePathKind {
    File,
    Directory,
    Missing,
    Unsafe,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CapturedCatalogFile {
    relative_path: String,
    source_path: PathBuf,
    bytes: Vec<u8>,
}

struct SavedSetupCapturePaths {
    paths: Vec<NormalizedCatalogPath>,
    retained_documents: RetainedCatalogDocuments,
    template_references: std::collections::BTreeMap<String, String>,
    template_path_kinds: std::collections::BTreeMap<String, CapturedTemplatePathKind>,
}

impl CapturedCatalog {
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn files(&self) -> &[CapturedCatalogFile] {
        &self.files
    }

    pub(crate) fn content_sha256(&self) -> [u8; 32] {
        self.content_sha256
    }

    #[cfg(test)]
    pub(crate) fn file(&self, relative_path: &str) -> Option<&[u8]> {
        self.files
            .iter()
            .find(|file| file.relative_path == relative_path)
            .map(|file| file.bytes.as_slice())
    }

    pub(crate) fn template_file(
        &self,
        authored_relative_path: &str,
    ) -> Option<&CapturedCatalogFile> {
        let relative_path = self
            .template_references
            .get(authored_relative_path)
            .map(String::as_str)
            .unwrap_or(authored_relative_path);
        self.files
            .iter()
            .find(|file| file.relative_path == relative_path)
    }

    pub(crate) fn template_path_kind(
        &self,
        authored_relative_path: &str,
    ) -> Option<CapturedTemplatePathKind> {
        self.template_path_kinds
            .get(authored_relative_path)
            .copied()
    }
}

impl CapturedCatalogFile {
    pub(crate) fn relative_path(&self) -> &str {
        &self.relative_path
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(crate) fn source_path(&self) -> &Path {
        &self.source_path
    }
}

/// Resolver boundary implemented by bundled and local-directory sources.
pub trait CatalogSource {
    fn resolve(&self) -> Result<CatalogSnapshot, CatalogSourceError>;
}

/// Phase 0 source backed by an already materialized local directory.
#[derive(Clone, Debug)]
pub struct LocalCatalogSource {
    root: PathBuf,
    identity: CatalogIdentity,
}

impl LocalCatalogSource {
    pub fn new(root: impl Into<PathBuf>, identity: CatalogIdentity) -> Self {
        Self {
            root: root.into(),
            identity,
        }
    }
}

impl CatalogSource for LocalCatalogSource {
    fn resolve(&self) -> Result<CatalogSnapshot, CatalogSourceError> {
        if self.identity.source_kind == CatalogSourceKind::CachedRemote {
            return Err(CatalogSourceError::new(
                "catalog_source_unsupported",
                "Catalog source kind 'cached_remote' is reserved and is not implemented.",
            ));
        }
        if self.identity.source_id.trim().is_empty() {
            return Err(CatalogSourceError::new(
                "catalog_source_invalid",
                "Catalog source id must be a non-empty string.",
            ));
        }

        let root = resolve_root(&self.root)?;
        if let Some(expected) = &self.identity.content_digest {
            validate_expected_digest(expected)?;
            let actual = compute_catalog_sha256(&root)?;
            if !actual.eq_ignore_ascii_case(&expected.value) {
                return Err(CatalogSourceError::new(
                    "catalog_integrity_mismatch",
                    "Resolved catalog content does not match the supplied SHA-256 digest.",
                ));
            }
        }

        Ok(CatalogSnapshot {
            root,
            identity: Some(self.identity.clone()),
        })
    }
}

/// Stable catalog resolution failure used by protocol and planning adapters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogSourceError {
    code: &'static str,
    message: String,
}

impl CatalogSourceError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn code(&self) -> &'static str {
        self.code
    }
}

impl std::fmt::Display for CatalogSourceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CatalogSourceError {}

fn resolve_root(root: &Path) -> Result<PathBuf, CatalogSourceError> {
    root.canonicalize().map_err(|_| {
        CatalogSourceError::new(
            "catalog_unavailable",
            "Catalog snapshot root is unavailable or unreadable.",
        )
    })
}

fn validate_expected_digest(digest: &CatalogContentDigest) -> Result<(), CatalogSourceError> {
    if digest.algorithm != "sha256"
        || digest.value.len() != 64
        || !digest.value.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(CatalogSourceError::new(
            "catalog_integrity_invalid",
            "Catalog content digest must be a 64-character SHA-256 hexadecimal value.",
        ));
    }
    Ok(())
}

/// Hash authored YAML files and app configuration templates in normalized path order.
///
/// Each record is framed as `<path-length>:<path><content-length>:<content>`.
/// Length framing prevents path/content boundary ambiguity while preserving raw
/// file bytes as the integrity input.
pub fn compute_catalog_sha256(root: &Path) -> Result<String, CatalogSourceError> {
    capture_catalog(root).map(|captured| hex::encode(captured.content_sha256()))
}

/// Capture catalog files once and compute the digest from the retained bytes.
pub(crate) fn capture_catalog(root: &Path) -> Result<CapturedCatalog, CatalogSourceError> {
    capture_catalog_with_saved_setup_template_assets(root, false)
}

/// Capture the catalog inputs admitted by one saved-setup description.
pub(crate) fn capture_saved_setup_catalog(
    root: &Path,
) -> Result<CapturedCatalog, CatalogSourceError> {
    capture_catalog_with_saved_setup_template_assets(root, true)
}

fn capture_catalog_with_saved_setup_template_assets(
    root: &Path,
    include_saved_setup_template_assets: bool,
) -> Result<CapturedCatalog, CatalogSourceError> {
    let paths = normalized_catalog_files_with_saved_setup_template_assets(
        root,
        include_saved_setup_template_assets,
    )?;
    let SavedSetupCapturePaths {
        paths,
        mut retained_documents,
        template_references,
        template_path_kinds,
    } = if include_saved_setup_template_assets {
        saved_setup_capture_paths(root, paths)?
    } else {
        SavedSetupCapturePaths {
            paths,
            retained_documents: std::collections::BTreeMap::new(),
            template_references: std::collections::BTreeMap::new(),
            template_path_kinds: std::collections::BTreeMap::new(),
        }
    };
    let mut hasher = Sha256::new();
    let mut captured_files = Vec::with_capacity(paths.len());
    for (relative, path) in paths {
        let content = if is_app_configuration_template_asset(
            root,
            &path,
            include_saved_setup_template_assets,
        ) {
            capture_template_file(&mut hasher, &relative, &path)?
        } else {
            let content = retained_documents
                .remove(&relative)
                .map(Ok)
                .unwrap_or_else(|| read_catalog_file(&path))?;
            update_catalog_digest(&mut hasher, &relative, &content);
            content
        };
        captured_files.push(CapturedCatalogFile {
            relative_path: relative,
            source_path: path,
            bytes: content,
        });
    }
    Ok(CapturedCatalog {
        root: root.to_path_buf(),
        files: captured_files,
        template_references,
        template_path_kinds,
        content_sha256: hasher.finalize().into(),
    })
}

fn saved_setup_capture_paths(
    root: &Path,
    available: Vec<NormalizedCatalogPath>,
) -> Result<SavedSetupCapturePaths, CatalogSourceError> {
    let available_by_path = available
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut selected = std::collections::BTreeMap::<String, PathBuf>::new();
    let mut available_by_canonical_path = std::collections::BTreeMap::new();
    for (relative, path) in &available_by_path {
        let canonical = fs::canonicalize(path).map_err(|_| {
            CatalogSourceError::new(
                "catalog_integrity_failed",
                "Catalog file could not be resolved during template admission.",
            )
        })?;
        available_by_canonical_path.insert(canonical, relative.clone());
    }
    let mut template_references = std::collections::BTreeMap::new();
    let mut template_path_kinds = std::collections::BTreeMap::new();
    let mut app_definitions = Vec::new();
    let mut retained_documents = RetainedCatalogDocuments::new();
    for (relative, path) in &available_by_path {
        if is_app_configuration_template_asset(root, path, true) {
            continue;
        }
        if !is_yaml(path) {
            continue;
        }
        selected.insert(relative.clone(), path.clone());
        let Some(app_file_name) = relative.strip_prefix("apps/") else {
            continue;
        };
        if app_file_name.contains('/') {
            continue;
        }
        let bytes = read_catalog_file(path)?;
        if let Ok(source) = std::str::from_utf8(&bytes) {
            if let Ok(app) = crate::authored_models::parse_app_definition_yaml(source) {
                app_definitions.push(app);
            }
        }
        retained_documents.insert(relative.clone(), bytes);
    }
    for app in app_definitions {
        for configuration in app.configurations.values() {
            for template in configuration.templates.values() {
                if !crate::authored_models::is_valid_app_configuration_template_path(
                    &app.id,
                    &template.path,
                ) {
                    continue;
                }
                let authored_relative = format!("apps/{}", template.path);
                let (kind, resolved) = resolve_enumerated_template_path(
                    root,
                    &app.id,
                    &template.path,
                    &available_by_canonical_path,
                );
                template_path_kinds.insert(authored_relative.clone(), kind);
                if let Some(relative) = resolved {
                    let path = available_by_path.get(&relative).expect("indexed path");
                    selected.insert(relative.clone(), path.clone());
                    template_references.insert(authored_relative, relative);
                }
            }
        }
    }
    Ok(SavedSetupCapturePaths {
        paths: selected.into_iter().collect(),
        retained_documents,
        template_references,
        template_path_kinds,
    })
}

fn resolve_enumerated_template_path(
    root: &Path,
    app_id: &str,
    authored_path: &str,
    available_by_canonical_path: &std::collections::BTreeMap<PathBuf, String>,
) -> (CapturedTemplatePathKind, Option<String>) {
    let app_directory = root.join("apps").join(app_id);
    let mut candidate = app_directory.clone();
    let components = authored_path.split('/').skip(1).collect::<Vec<_>>();
    if components.is_empty() {
        return (CapturedTemplatePathKind::Unsafe, None);
    }
    for (index, component) in components.iter().enumerate() {
        candidate.push(component);
        let metadata = match fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return (CapturedTemplatePathKind::Missing, None)
            }
            Err(_) => return (CapturedTemplatePathKind::Unsafe, None),
        };
        if metadata.file_type().is_symlink() {
            return (CapturedTemplatePathKind::Unsafe, None);
        }
        if index + 1 == components.len() && metadata.is_dir() {
            return (CapturedTemplatePathKind::Directory, None);
        }
        if (index + 1 == components.len() && !metadata.is_file())
            || (index + 1 < components.len() && !metadata.is_dir())
        {
            return (CapturedTemplatePathKind::Unsafe, None);
        }
    }
    let Some(canonical_app) = fs::canonicalize(app_directory).ok() else {
        return (CapturedTemplatePathKind::Unsafe, None);
    };
    let Some(canonical_template) = fs::canonicalize(candidate).ok() else {
        return (CapturedTemplatePathKind::Unsafe, None);
    };
    if !canonical_template.starts_with(canonical_app) {
        return (CapturedTemplatePathKind::Unsafe, None);
    }
    let result = available_by_canonical_path
        .get(&canonical_template)
        .cloned();
    if result.is_some() {
        (CapturedTemplatePathKind::File, result)
    } else {
        (CapturedTemplatePathKind::Missing, None)
    }
}

fn read_catalog_file(path: &Path) -> Result<Vec<u8>, CatalogSourceError> {
    fs::read(path).map_err(|_| {
        CatalogSourceError::new(
            "catalog_integrity_failed",
            "Catalog file could not be read for integrity verification.",
        )
    })
}

/// Retain bounded template bytes while hashing the entire file for freshness.
///
/// Selected templates are parsed later from these retained bytes. An oversized
/// template keeps only one byte beyond the render limit, which is enough to
/// reject it when selected without making an unused asset block catalog capture.
fn capture_template_file(
    hasher: &mut Sha256,
    relative: &str,
    path: &Path,
) -> Result<Vec<u8>, CatalogSourceError> {
    let mut file = fs::File::open(path).map_err(|_| {
        CatalogSourceError::new(
            "catalog_integrity_failed",
            "Catalog file could not be read for integrity verification.",
        )
    })?;
    let expected_length = file
        .metadata()
        .map_err(|_| {
            CatalogSourceError::new(
                "catalog_integrity_failed",
                "Catalog file could not be read for integrity verification.",
            )
        })?
        .len();
    let maximum = crate::authored_models::MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT;
    let retained_limit = maximum.saturating_add(1);
    update_catalog_digest_prefix(hasher, relative, expected_length);
    let expected_capacity = usize::try_from(expected_length)
        .unwrap_or(retained_limit)
        .min(retained_limit);
    let mut retained = Vec::with_capacity(expected_capacity);
    let mut actual_length = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|_| {
            CatalogSourceError::new(
                "catalog_integrity_failed",
                "Catalog file could not be read for integrity verification.",
            )
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        actual_length = actual_length.checked_add(read as u64).ok_or_else(|| {
            CatalogSourceError::new(
                "catalog_integrity_failed",
                "Catalog file length changed during integrity verification.",
            )
        })?;
        let retained_count = retained_limit.saturating_sub(retained.len()).min(read);
        retained.extend_from_slice(&buffer[..retained_count]);
    }
    if actual_length != expected_length {
        return Err(CatalogSourceError::new(
            "catalog_integrity_failed",
            "Catalog file length changed during integrity verification.",
        ));
    }
    Ok(retained)
}

fn normalized_catalog_files_with_saved_setup_template_assets(
    root: &Path,
    include_saved_setup_template_assets: bool,
) -> Result<Vec<(String, PathBuf)>, CatalogSourceError> {
    let mut files = Vec::new();
    for directory in CATALOG_DIRECTORIES {
        let path = root.join(directory);
        let metadata = fs::symlink_metadata(&path).map_err(|_| {
            CatalogSourceError::new(
                "catalog_unavailable",
                "Catalog snapshot is missing a required authored directory.",
            )
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(CatalogSourceError::new(
                "catalog_unavailable",
                "Catalog snapshot is missing a required authored directory.",
            ));
        }
        collect_catalog_files(root, &path, &mut files, include_saved_setup_template_assets)?;
    }
    let mut paths = files
        .into_iter()
        .map(|path| {
            let relative = path.strip_prefix(root).map_err(|_| {
                CatalogSourceError::new(
                    "catalog_integrity_failed",
                    "Catalog file could not be normalized beneath the snapshot root.",
                )
            })?;
            let relative = relative.to_str().ok_or_else(|| {
                CatalogSourceError::new(
                    "catalog_integrity_failed",
                    "Catalog file path is not representable as a portable catalog path.",
                )
            })?;
            #[cfg(not(windows))]
            if relative.contains('\\') {
                return Err(CatalogSourceError::new(
                    "catalog_integrity_failed",
                    "Catalog file path is not representable as a portable catalog path.",
                ));
            }
            let relative = relative.replace('\\', "/");
            Ok((relative, path))
        })
        .collect::<Result<Vec<_>, CatalogSourceError>>()?;
    paths.sort_by(|left, right| left.0.cmp(&right.0));
    if paths.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(CatalogSourceError::new(
            "catalog_integrity_failed",
            "Catalog contains multiple files with the same portable path.",
        ));
    }
    Ok(paths)
}

fn update_catalog_digest(hasher: &mut Sha256, relative: &str, content: &[u8]) {
    update_catalog_digest_prefix(hasher, relative, content.len() as u64);
    hasher.update(content);
}

fn update_catalog_digest_prefix(hasher: &mut Sha256, relative: &str, content_length: u64) {
    hasher.update(relative.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(relative.as_bytes());
    hasher.update(content_length.to_string().as_bytes());
    hasher.update(b":");
}

fn is_yaml(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("yaml" | "yml")
    )
}

fn collect_catalog_files(
    root: &Path,
    directory: &Path,
    files: &mut Vec<PathBuf>,
    include_saved_setup_template_assets: bool,
) -> Result<(), CatalogSourceError> {
    let entries = fs::read_dir(directory).map_err(|_| {
        CatalogSourceError::new(
            "catalog_unavailable",
            "Catalog snapshot directory is unreadable.",
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|_| {
            CatalogSourceError::new(
                "catalog_integrity_failed",
                "Catalog snapshot entry is unreadable.",
            )
        })?;
        let file_type = entry.file_type().map_err(|_| {
            CatalogSourceError::new(
                "catalog_integrity_failed",
                "Catalog snapshot entry type is unavailable.",
            )
        })?;
        let path = entry.path();
        if file_type.is_symlink() {
            return Err(CatalogSourceError::new(
                "catalog_integrity_failed",
                "Catalog snapshot must not contain symlinks.",
            ));
        }
        if file_type.is_dir() {
            collect_catalog_files(root, &path, files, include_saved_setup_template_assets)?;
        } else if file_type.is_file()
            && entry.file_name() == ".gitkeep"
            && (!include_saved_setup_template_assets
                || !is_app_configuration_template_asset(root, &path, true))
        {
            continue;
        } else if file_type.is_file()
            && (is_yaml(&path)
                || is_app_configuration_template_asset(
                    root,
                    &path,
                    include_saved_setup_template_assets,
                ))
        {
            files.push(path);
        } else {
            return Err(CatalogSourceError::new(
                "catalog_integrity_failed",
                "Catalog snapshot contains an unsupported entry.",
            ));
        }
    }
    Ok(())
}

/// Recognizes app-owned assets that a validated template path may reference.
fn is_app_configuration_template_asset(
    root: &Path,
    path: &Path,
    include_saved_setup_template_assets: bool,
) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let components = relative.components().collect::<Vec<_>>();
    let Some(app_id) = components
        .get(1)
        .and_then(|component| component.as_os_str().to_str())
    else {
        return false;
    };
    components.len() >= 3
        && components[0].as_os_str() == "apps"
        && app_id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte)
        })
        && app_id
            .bytes()
            .any(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && (include_saved_setup_template_assets
            || matches!(
                path.extension().and_then(|value| value.to_str()),
                Some("cfg" | "yaml" | "yml")
            ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for directory in CATALOG_DIRECTORIES {
            fs::create_dir_all(root.path().join(directory)).unwrap();
        }
        fs::write(root.path().join("recipes/example.yaml"), "example\n").unwrap();
        root
    }

    #[cfg(unix)]
    #[test]
    fn capture_rejects_noncanonical_paths_in_each_authored_catalog_directory() {
        for directory in ["recipes", "apps", "device_profiles", "device_plans"] {
            let root = root();
            let path = root.path().join(directory).join("literal\\segment.yaml");
            fs::write(path, "kind: fixture\n").unwrap();
            assert_eq!(
                capture_saved_setup_catalog(root.path()).unwrap_err().code(),
                "catalog_integrity_failed",
                "directory {directory} must reject a native filename that normalizes into a path"
            );
        }

        #[cfg(target_os = "linux")]
        {
            let root = root();
            use std::os::unix::ffi::OsStringExt;
            let invalid_utf8 = std::ffi::OsString::from_vec(b"invalid-\xff.yaml".to_vec());
            fs::write(
                root.path().join("recipes").join(invalid_utf8),
                "kind: fixture\n",
            )
            .unwrap();
            assert_eq!(
                capture_saved_setup_catalog(root.path()).unwrap_err().code(),
                "catalog_integrity_failed"
            );
        }
    }

    #[test]
    fn captured_recipe_loader_keeps_top_level_depth_boundary() {
        let root = root();
        fs::write(
            root.path().join("recipes/example.yaml"),
            "schema_version: 1\nkind: recipe\nid: example\nname: Example\nrecipe_dependencies: []\nprovides: {features: []}\ninputs: {}\nartifacts: {}\nartifact_groups: {}\nsteps: []\n",
        )
        .unwrap();
        let nested = root.path().join("recipes/nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(
            nested.join("hidden.yaml"),
            "schema_version: 1\nkind: recipe\nid: nested.hidden\nname: Hidden\nrecipe_dependencies: []\nprovides: {features: []}\ninputs: {}\nartifacts: {}\nartifact_groups: {}\nsteps: []\n",
        )
        .unwrap();
        let captured = capture_saved_setup_catalog(root.path()).unwrap();
        let recipes =
            crate::planner::load_top_level_recipes_from_captured_catalog(&captured).unwrap();
        assert_eq!(
            recipes
                .iter()
                .map(|recipe| recipe.id.as_str())
                .collect::<Vec<_>>(),
            ["example"]
        );
    }

    #[test]
    fn local_sources_resolve_identity_and_verify_optional_content_digest() {
        let root = root();
        let digest = compute_catalog_sha256(root.path()).unwrap();
        let identity = CatalogIdentity {
            source_kind: CatalogSourceKind::Bundled,
            source_id: "bundled.test".to_string(),
            version: Some("1".to_string()),
            cache_key: Some("test-cache".to_string()),
            content_digest: Some(CatalogContentDigest::sha256(digest)),
        };
        let snapshot = LocalCatalogSource::new(root.path(), identity.clone())
            .resolve()
            .unwrap();
        assert_eq!(snapshot.identity(), Some(&identity));
        assert_eq!(snapshot.root(), root.path().canonicalize().unwrap());
    }

    #[test]
    fn catalog_digest_tracks_app_configuration_template_assets() {
        let root = root();
        let template_dir = root.path().join("apps/retroarch");
        fs::create_dir_all(&template_dir).unwrap();
        let template = template_dir.join("default.cfg");
        fs::write(&template, "video_threaded=false\n").unwrap();

        let first = compute_catalog_sha256(root.path()).unwrap();
        fs::write(&template, "video_threaded=true\n").unwrap();
        let second = compute_catalog_sha256(root.path()).unwrap();

        assert_ne!(
            first, second,
            "template bytes must be bound by the catalog digest"
        );
    }

    #[test]
    fn saved_setup_capture_accepts_template_assets_without_widening_catalog_hashes() {
        let root = root();
        let app_root = root.path().join("apps/test.app");
        fs::create_dir_all(&app_root).unwrap();
        fs::write(app_root.join("default.json"), "{\"mode\":\"balanced\"}").unwrap();
        fs::write(app_root.join("default.txt"), "mode=balanced\n").unwrap();
        fs::write(app_root.join("unused.bin"), b"not a selected template").unwrap();
        fs::write(
            root.path().join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\nartifacts: {}\ntargets:\n  config:\n    kind: file\n    location: external_app_data\n    path: files/test.cfg\nconfigurations:\n  main:\n    format: key_value/v1\n    target: config\n    templates:\n      json-template:\n        path: test.app/default.json\n        variables: {}\n      text-template:\n        path: test.app/default.txt\n        variables: {}\n    managed_properties: {}\nmetadata: {}\n",
        )
        .unwrap();

        assert_eq!(
            capture_catalog(root.path()).unwrap_err().code(),
            "catalog_integrity_failed"
        );
        assert_eq!(
            compute_catalog_sha256(root.path()).unwrap_err().code(),
            "catalog_integrity_failed"
        );
        let captured = capture_saved_setup_catalog(root.path()).unwrap();

        assert_eq!(
            captured.file("apps/test.app/default.json"),
            Some(b"{\"mode\":\"balanced\"}".as_slice())
        );
        assert_eq!(
            captured.file("apps/test.app/default.txt"),
            Some(b"mode=balanced\n".as_slice())
        );
        assert!(captured.file("apps/test.app/unused.bin").is_none());
    }

    #[test]
    fn saved_setup_capture_includes_declared_gitkeep_but_omits_unused_gitkeep() {
        let root = root();
        let app_root = root.path().join("apps/test.app");
        fs::create_dir_all(&app_root).unwrap();
        fs::write(app_root.join(".gitkeep"), "mode=selected\n").unwrap();
        let unused_app_root = root.path().join("apps/unused.app");
        fs::create_dir_all(&unused_app_root).unwrap();
        fs::write(unused_app_root.join(".gitkeep"), "placeholder only\n").unwrap();
        fs::write(
            root.path().join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\nartifacts: {}\ntargets:\n  config:\n    kind: file\n    location: external_app_data\n    path: files/test.cfg\nconfigurations:\n  main:\n    format: key_value/v1\n    target: config\n    templates:\n      keep-template:\n        path: test.app/.gitkeep\n        variables: {}\n    managed_properties: {}\nmetadata: {}\n",
        )
        .unwrap();

        let captured = capture_saved_setup_catalog(root.path()).unwrap();

        assert_eq!(
            captured.file("apps/test.app/.gitkeep"),
            Some(b"mode=selected\n".as_slice())
        );
        assert!(captured.file("apps/unused.app/.gitkeep").is_none());
    }

    #[test]
    fn captured_catalog_hashes_oversized_templates_and_retains_a_size_sentinel() {
        let root = root();
        let app_root = root.path().join("apps/test.app");
        fs::create_dir_all(&app_root).unwrap();
        fs::create_dir_all(root.path().join("recipes")).unwrap();
        fs::write(
            root.path().join("apps/test.app.yaml"),
            "schema_version: 1\nkind: app_definition\nid: test.app\nname: Test app\ncategory: emulator\npackage_id: com.example.test\ntargets:\n  config:\n    kind: file\n    location: external_app_data\n    path: files/test.cfg\nconfigurations:\n  main:\n    format: key_value/v1\n    target: config\n    templates:\n      default:\n        path: test.app/default.yaml\n",
        )
        .unwrap();
        fs::write(
            root.path().join("recipes/selected.yaml"),
            "schema_version: 1\nkind: recipe\nid: selected.recipe\nname: Selected recipe\nrecipe_dependencies: []\nprovides: {features: []}\ninputs: {}\nartifacts: {}\nsteps: []\nconfig:\n  app_ref: test.app\n  configuration: main\n  target: config\n  base:\n    template: default\n",
        )
        .unwrap();
        let template = app_root.join("default.yaml");
        fs::create_dir_all(template.parent().unwrap()).unwrap();
        let mut oversized =
            vec![b'x'; crate::authored_models::MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT + 257];
        fs::write(&template, &oversized).unwrap();

        let captured = capture_catalog(root.path()).unwrap();
        let maximum = crate::authored_models::MAX_INLINE_CONFIG_LITERAL_BYTES_PER_DOCUMENT;

        assert_eq!(
            captured.file("apps/test.app/default.yaml").unwrap().len(),
            maximum + 1
        );
        assert_eq!(
            hex::encode(captured.content_sha256()),
            compute_catalog_sha256(root.path()).unwrap()
        );

        let last_byte = oversized.len() - 1;
        oversized[last_byte] = b'y';
        fs::write(&template, &oversized).unwrap();
        assert_ne!(
            capture_catalog(root.path()).unwrap().content_sha256(),
            captured.content_sha256()
        );
    }

    #[test]
    fn captured_catalog_keeps_the_first_bytes_across_change_and_revert() {
        let root = root();
        let path = root.path().join("recipes/example.yaml");
        let captured = capture_catalog(root.path()).unwrap();
        let captured_digest = captured.content_sha256();

        fs::write(&path, "changed during preparation\n").unwrap();
        assert_eq!(
            captured.file("recipes/example.yaml"),
            Some(b"example\n".as_slice())
        );
        fs::write(&path, "example\n").unwrap();

        assert_eq!(
            capture_catalog(root.path()).unwrap().content_sha256(),
            captured_digest
        );
        assert_eq!(
            captured.file("recipes/example.yaml"),
            Some(b"example\n".as_slice())
        );
    }

    #[test]
    fn retained_catalog_bytes_do_not_admit_a_source_that_stays_changed() {
        let root = root();
        let path = root.path().join("recipes/example.yaml");
        let captured = capture_catalog(root.path()).unwrap();

        fs::write(&path, "changed and still present\n").unwrap();

        assert_ne!(
            capture_catalog(root.path()).unwrap().content_sha256(),
            captured.content_sha256()
        );
        assert_eq!(
            captured.file("recipes/example.yaml"),
            Some(b"example\n".as_slice())
        );
    }

    #[test]
    fn reserved_remote_and_bad_integrity_are_rejected() {
        let root = root();
        let mut identity = CatalogIdentity {
            source_kind: CatalogSourceKind::CachedRemote,
            source_id: "remote".to_string(),
            version: None,
            cache_key: None,
            content_digest: None,
        };
        assert_eq!(
            LocalCatalogSource::new(root.path(), identity.clone())
                .resolve()
                .unwrap_err()
                .code(),
            "catalog_source_unsupported"
        );
        identity.source_kind = CatalogSourceKind::LocalDirectory;
        identity.content_digest = Some(CatalogContentDigest::sha256("0".repeat(64)));
        assert_eq!(
            LocalCatalogSource::new(root.path(), identity)
                .resolve()
                .unwrap_err()
                .code(),
            "catalog_integrity_mismatch"
        );
    }
}
