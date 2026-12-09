use std::io;
use std::path::{Path, PathBuf};

const LEGACY_MARKER_RELATIVE_PATH: &str = "com.emuchef.desktop/active-device-operation.marker";

#[derive(Debug)]
pub(crate) enum LegacyStateError {
    Account(io::Error),
    Io { path: PathBuf, source: io::Error },
    Unresolved(PathBuf),
}

impl std::fmt::Display for LegacyStateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Account(source) => {
                write!(formatter, "cannot resolve legacy state account: {source}")
            }
            Self::Io { path, source } => {
                write!(formatter, "cannot inspect {}: {source}", path.display())
            }
            Self::Unresolved(path) => write!(
                formatter,
                "legacy operation marker remains at {}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for LegacyStateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Account(source) => Some(source),
            Self::Io { source, .. } => Some(source),
            Self::Unresolved(_) => None,
        }
    }
}

pub(crate) fn check_known_legacy_obligations(
    additional_roots: &[PathBuf],
) -> Result<(), LegacyStateError> {
    let account =
        super::account::AccountDirectories::current().map_err(LegacyStateError::Account)?;
    let current_dir = std::env::current_dir().map_err(LegacyStateError::Account)?;
    let mut roots = default_runtime_roots(&account);
    roots.extend(additional_roots.iter().cloned());
    for root in &mut roots {
        if !root.is_absolute() {
            *root = current_dir.join(&*root);
        }
    }
    let xdg_data_home = super::account::AccountDirectories::xdg_directory("XDG_DATA_HOME");
    let paths = legacy_marker_paths(&account, xdg_data_home.as_deref(), &roots);
    check_paths(&paths)
}

#[cfg(test)]
fn known_legacy_marker_paths(account: &super::account::AccountDirectories) -> Vec<PathBuf> {
    let xdg_data_home = super::account::AccountDirectories::xdg_directory("XDG_DATA_HOME");
    legacy_marker_paths(
        account,
        xdg_data_home.as_deref(),
        &default_runtime_roots(account),
    )
}

fn default_runtime_roots(account: &super::account::AccountDirectories) -> Vec<PathBuf> {
    #[cfg(test)]
    {
        return vec![
            account.home.join(".emuchef_runtime"),
            account.home.join(".emuchef_cache/artifacts"),
        ];
    }

    #[cfg(not(test))]
    {
        let config = crate::execution_session::SidecarRuntimeConfig::default();
        vec![config.runtime_root, config.cache_root]
    }
}

/// Finds the app-data and sidecar roots where a durable marker may exist.
///
/// App-data candidates include the current and historical platform defaults,
/// plus the active absolute `XDG_DATA_HOME`. Runtime, cache, and custom roots
/// are checked for both known marker layouts.
fn legacy_marker_paths(
    account: &super::account::AccountDirectories,
    xdg_data_home: Option<&Path>,
    configured_roots: &[PathBuf],
) -> Vec<PathBuf> {
    let mut roots = vec![
        account.home.join("Library/Application Support"),
        account.home.join(".local/share"),
    ];
    roots.extend(account.local_app_data.iter().cloned());
    roots.extend(account.roaming_app_data.iter().cloned());

    if let Some(xdg_data_home) = xdg_data_home.filter(|path| path.is_absolute()) {
        roots.push(xdg_data_home.to_path_buf());
    }

    let mut paths = roots
        .into_iter()
        .map(|root| root.join(LEGACY_MARKER_RELATIVE_PATH))
        .collect::<Vec<_>>();
    for root in configured_roots {
        paths.push(root.join("active-device-operation.marker"));
        paths.push(root.join(LEGACY_MARKER_RELATIVE_PATH));
    }
    paths.sort();
    paths.dedup();
    paths
}

fn check_paths(paths: &[PathBuf]) -> Result<(), LegacyStateError> {
    for path in paths {
        match std::fs::symlink_metadata(path) {
            Ok(_) => return Err(LegacyStateError::Unresolved(path.clone())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Windows can report a missing path when a parent is a regular file.
                if let Err(source) = check_marker_parent(path) {
                    return Err(LegacyStateError::Io {
                        path: path.clone(),
                        source,
                    });
                }
            }
            Err(source) => {
                return Err(LegacyStateError::Io {
                    path: path.clone(),
                    source,
                });
            }
        }
    }
    Ok(())
}

fn check_marker_parent(path: &std::path::Path) -> io::Result<()> {
    for parent in path.ancestors().skip(1) {
        match std::fs::metadata(parent) {
            Ok(metadata) if metadata.is_dir() => return Ok(()),
            Ok(_) => return Err(io::ErrorKind::NotADirectory.into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "legacy_state_tests.rs"]
mod tests;

#[cfg(test)]
pub(super) fn check_paths_for_test(paths: &[PathBuf]) -> Result<(), LegacyStateError> {
    check_paths(paths)
}
