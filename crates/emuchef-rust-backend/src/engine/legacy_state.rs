use std::io;
use std::path::PathBuf;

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

pub(crate) fn check_known_legacy_obligations() -> Result<(), LegacyStateError> {
    let account =
        super::account::AccountDirectories::current().map_err(LegacyStateError::Account)?;
    let paths = known_legacy_marker_paths(&account);
    check_paths(&paths)
}

fn known_legacy_marker_paths(account: &super::account::AccountDirectories) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    #[cfg(target_os = "macos")]
    {
        paths.push(
            account
                .home
                .join("Library/Application Support")
                .join(LEGACY_MARKER_RELATIVE_PATH),
        );
    }

    #[cfg(target_os = "windows")]
    if let Some(app_data) = &account.roaming_app_data {
        paths.push(app_data.join(LEGACY_MARKER_RELATIVE_PATH));
    }

    #[cfg(target_os = "linux")]
    {
        paths.push(
            account
                .home
                .join(".local/share")
                .join(LEGACY_MARKER_RELATIVE_PATH),
        );
        if let Some(xdg_data_home) =
            super::account::AccountDirectories::xdg_directory("XDG_DATA_HOME")
        {
            if xdg_data_home.is_absolute() {
                paths.push(xdg_data_home.join(LEGACY_MARKER_RELATIVE_PATH));
            }
        }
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
