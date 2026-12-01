use std::io;
use std::path::PathBuf;

const LEGACY_MARKER_RELATIVE_PATH: &str = "com.emuchef.desktop/active-device-operation.marker";

#[derive(Debug)]
pub(crate) enum LegacyStateError {
    Io { path: PathBuf, source: io::Error },
    Unresolved(PathBuf),
}

impl std::fmt::Display for LegacyStateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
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
            Self::Io { source, .. } => Some(source),
            Self::Unresolved(_) => None,
        }
    }
}

pub(crate) fn check_known_legacy_obligations() -> Result<(), LegacyStateError> {
    let paths = known_legacy_marker_paths();
    check_paths(&paths)
}

fn known_legacy_marker_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        paths.push(
            PathBuf::from(home)
                .join("Library/Application Support")
                .join(LEGACY_MARKER_RELATIVE_PATH),
        );
    }

    #[cfg(target_os = "windows")]
    if let Some(app_data) = std::env::var_os("APPDATA") {
        paths.push(PathBuf::from(app_data).join(LEGACY_MARKER_RELATIVE_PATH));
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            paths.push(home.join(".local/share").join(LEGACY_MARKER_RELATIVE_PATH));
        }
        if let Some(xdg_data_home) = std::env::var_os("XDG_DATA_HOME") {
            let xdg_data_home = PathBuf::from(xdg_data_home);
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
