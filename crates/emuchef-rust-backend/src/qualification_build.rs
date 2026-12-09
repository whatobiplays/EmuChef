//! Read-only build identity emitted by the qualification-only sidecar.

use serde::{Deserialize, Serialize};
#[cfg(all(feature = "real-execution", feature = "android-copy-commit-helper"))]
use serde_json::json;
use serde_json::Value;

/// Names the single controlled emulator fixture accepted for ROM qualification.
pub(crate) const CONTROLLED_ROM_AVD_NAME: &str = "EmuChef-ARMSX1-Android16-ARM64";
/// Host-side ADB serial assigned to the dedicated ROM qualification AVD.
pub(crate) const CONTROLLED_ROM_ADB_SERIAL: &str = "emulator-5554";
/// Android guest serial observed on the dedicated ROM qualification AVD.
pub(crate) const CONTROLLED_ROM_ANDROID_SERIAL: &str = "EMULATOR37X3X10X0";

const RESTRICT_PRIVILEGED_EXECUTION_ARGUMENT: &str = "--restrict-privileged-execution";
const QUALIFICATION_SOURCE_IDENTITY_ARGUMENT: &str = "--qualification-source-identity";
const RUNTIME_GENERATION_ARGUMENT: &str = "--runtime-generation";

#[cfg(any(
    feature = "android-copy-commit-helper",
    restricted_execution_copy_commit_helper
))]
pub(crate) fn verified_android_helper(abi: &str) -> Option<&'static [u8]> {
    let (bytes, machine, expected): (&[u8], u16, &str) = match abi {
        "arm64-v8a" => (
            include_bytes!(env!("EMU_CHEF_COPY_COMMIT_HELPER_AARCH64")),
            183,
            env!("EMU_CHEF_COPY_COMMIT_HELPER_AARCH64_SHA256"),
        ),
        "x86_64" => (
            include_bytes!(env!("EMU_CHEF_COPY_COMMIT_HELPER_X86_64")),
            62,
            env!("EMU_CHEF_COPY_COMMIT_HELPER_X86_64_SHA256"),
        ),
        _ => return None,
    };
    helper_matches(bytes, machine, expected).then_some(bytes)
}

#[cfg(any(
    feature = "android-copy-commit-helper",
    restricted_execution_copy_commit_helper
))]
fn helper_matches(bytes: &[u8], machine: u16, expected: &str) -> bool {
    // ELF64, little endian, current ELF version, and the intended machine.
    bytes.starts_with(b"\x7fELF\x02\x01\x01")
        && bytes.get(18..20) == Some(machine.to_le_bytes().as_slice())
        && crate::runtime_configuration::sha256_hex(bytes) == expected
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct QualificationSourceIdentity {
    app_version: String,
    git_commit: String,
    material_build_digest: String,
    real_execution_enabled: bool,
    qualification_contract: u32,
}

/// Validates the private sidecar launch arguments for restricted execution.
///
/// The requested identity must match the identity embedded by a clean,
/// real-execution debug build. The returned JSON is canonicalized from that
/// embedded identity for the sidecar's startup handshake.
pub fn restricted_execution_policy(
    arguments: &[String],
    debug_build: bool,
    real_execution_enabled: bool,
    runtime_opt_in: bool,
    embedded_identity: Option<&str>,
) -> Result<Option<String>, String> {
    let restriction_count = arguments
        .iter()
        .filter(|argument| argument.as_str() == RESTRICT_PRIVILEGED_EXECUTION_ARGUMENT)
        .count();
    let identity_positions = arguments
        .iter()
        .enumerate()
        .filter_map(|(index, argument)| {
            (argument == QUALIFICATION_SOURCE_IDENTITY_ARGUMENT).then_some(index)
        })
        .collect::<Vec<_>>();

    if restriction_count == 0 {
        return if identity_positions.is_empty() {
            Ok(None)
        } else {
            Err("qualification identity requires restricted execution".to_string())
        };
    }
    if restriction_count != 1 || identity_positions.len() != 1 {
        return Err("restricted execution startup arguments are invalid".to_string());
    }
    if !(debug_build && real_execution_enabled && runtime_opt_in) {
        return Err("restricted execution requires an enabled qualification build".to_string());
    }

    let requested_identity = arguments
        .get(identity_positions[0] + 1)
        .ok_or_else(|| "restricted execution build identity is missing".to_string())?;
    let embedded_identity = embedded_identity
        .ok_or_else(|| "restricted execution build identity is unavailable".to_string())?;
    let requested_identity = parse_qualification_source_identity(requested_identity)?;
    let embedded_identity = parse_qualification_source_identity(embedded_identity)?;
    if !valid_qualification_source_identity(&embedded_identity)
        || requested_identity != embedded_identity
    {
        return Err("restricted execution build identity does not match".to_string());
    }

    serde_json::to_string(&embedded_identity)
        .map(Some)
        .map_err(|_| "restricted execution build identity is invalid".to_string())
}

/// Returns the identity embedded for the restricted sidecar build, if present.
pub fn embedded_restricted_execution_build_identity() -> Option<&'static str> {
    option_env!("EMU_CHEF_RESTRICTED_EXECUTION_BUILD_IDENTITY")
        .filter(|identity| !identity.is_empty())
}

/// Reports the running restricted Engine CLI and the artifacts it can verify.
pub fn restricted_engine_artifact_identity() -> Option<Value> {
    #[cfg(restricted_execution_copy_commit_helper)]
    {
        let source: Value =
            serde_json::from_str(embedded_restricted_execution_build_identity()?).ok()?;
        let executable = std::fs::read(std::env::current_exe().ok()?).ok()?;
        let digest = |bytes: &[u8]| crate::runtime_configuration::sha256_hex(bytes);
        Some(serde_json::json!({
            "schemaVersion": 1,
            "source": source,
            "cargoLockSha256": digest(include_bytes!("../Cargo.lock")),
            "features": ["real-execution"],
            "host": env!("EMU_CHEF_CONFIG_CREATE_QUALIFICATION_BUILD_HOST"),
            "target": env!("EMU_CHEF_CONFIG_CREATE_QUALIFICATION_BUILD_TARGET"),
            "rustc": env!("EMU_CHEF_CONFIG_CREATE_QUALIFICATION_RUSTC_VERSION"),
            "androidNdk": env!("EMU_CHEF_CONFIG_CREATE_QUALIFICATION_ANDROID_NDK_REVISION"),
            "helperCompiler": env!("EMU_CHEF_CONFIG_CREATE_QUALIFICATION_HELPER_COMPILER_VERSION"),
            "helperLinker": env!("EMU_CHEF_CONFIG_CREATE_QUALIFICATION_HELPER_LINKER_VERSION"),
            "cliSha256": digest(&executable),
            "verifiedHelpers": {
                "aarch64-linux-android24": digest(verified_android_helper("arm64-v8a")?),
                "x86_64-linux-android24": digest(verified_android_helper("x86_64")?),
            },
        }))
    }
    #[cfg(not(restricted_execution_copy_commit_helper))]
    None
}

/// Reads the positive runtime generation trusted from the native process launcher.
pub fn restricted_execution_runtime_generation(
    arguments: &[String],
    restriction_enabled: bool,
) -> Result<Option<u64>, String> {
    let positions = arguments
        .iter()
        .enumerate()
        .filter_map(|(index, argument)| (argument == RUNTIME_GENERATION_ARGUMENT).then_some(index))
        .collect::<Vec<_>>();
    if positions.len() > 1 || (restriction_enabled && positions.len() != 1) {
        return Err("restricted execution runtime generation is invalid".to_string());
    }
    let Some(position) = positions.first().copied() else {
        return Ok(None);
    };
    let generation = arguments
        .get(position + 1)
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|generation| *generation > 0)
        .ok_or_else(|| "restricted execution runtime generation is invalid".to_string())?;
    Ok(Some(generation))
}

fn parse_qualification_source_identity(value: &str) -> Result<QualificationSourceIdentity, String> {
    serde_json::from_str(value)
        .map_err(|_| "restricted execution build identity is invalid".to_string())
}

fn valid_qualification_source_identity(identity: &QualificationSourceIdentity) -> bool {
    identity.real_execution_enabled
        && !identity.app_version.is_empty()
        && identity.qualification_contract > 0
        && is_lowercase_hex(&identity.git_commit, 40)
        && identity
            .material_build_digest
            .strip_prefix("sha256:")
            .is_some_and(|digest| is_lowercase_hex(digest, 64))
}

fn is_lowercase_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(any(
    test,
    all(feature = "real-execution", feature = "android-copy-commit-helper")
))]
fn source_identity<'a>(
    git_commit: Option<&'a str>,
    material_build_digest: Option<&'a str>,
    material_inputs_digest: Option<&'a str>,
) -> Option<(&'a str, &'a str, &'a str)> {
    Some((git_commit?, material_build_digest?, material_inputs_digest?))
}

#[cfg(all(feature = "real-execution", feature = "android-copy-commit-helper"))]
fn required_build_metadata(value: Option<&'static str>) -> Option<&'static str> {
    let value = value?;
    (!value.trim().is_empty()).then_some(value)
}

/// Reports the source, toolchain, target, and helper identity embedded in a qualification build.
pub fn sidecar_provenance() -> Option<Value> {
    #[cfg(all(feature = "real-execution", feature = "android-copy-commit-helper"))]
    {
        let (git_commit, material_build_digest, material_inputs_digest) = source_identity(
            option_env!("EMU_CHEF_CONFIG_CREATE_QUALIFICATION_BUILD_GIT_COMMIT"),
            option_env!("EMU_CHEF_CONFIG_CREATE_QUALIFICATION_MATERIAL_DIGEST"),
            option_env!("EMU_CHEF_CONFIG_CREATE_QUALIFICATION_MATERIAL_INPUTS_DIGEST"),
        )?;
        let build_host = required_build_metadata(option_env!(
            "EMU_CHEF_CONFIG_CREATE_QUALIFICATION_BUILD_HOST"
        ))?;
        let build_target = required_build_metadata(option_env!(
            "EMU_CHEF_CONFIG_CREATE_QUALIFICATION_BUILD_TARGET"
        ))?;
        let rustc_version = required_build_metadata(option_env!(
            "EMU_CHEF_CONFIG_CREATE_QUALIFICATION_RUSTC_VERSION"
        ))?;
        let android_ndk_revision = required_build_metadata(option_env!(
            "EMU_CHEF_CONFIG_CREATE_QUALIFICATION_ANDROID_NDK_REVISION"
        ))?;
        let helper_compiler_version = required_build_metadata(option_env!(
            "EMU_CHEF_CONFIG_CREATE_QUALIFICATION_HELPER_COMPILER_VERSION"
        ))?;
        let helper_linker_version = required_build_metadata(option_env!(
            "EMU_CHEF_CONFIG_CREATE_QUALIFICATION_HELPER_LINKER_VERSION"
        ))?;
        let arm64_helper = verified_android_helper("arm64-v8a")?;
        let x86_64_helper = verified_android_helper("x86_64")?;
        let arm64_helper_digest = format!(
            "sha256:{}",
            crate::runtime_configuration::sha256_hex(arm64_helper)
        );
        let x86_64_helper_digest = format!(
            "sha256:{}",
            crate::runtime_configuration::sha256_hex(x86_64_helper)
        );
        Some(json!({
            "schemaVersion": 2,
            "provenanceCommand": ["emuchef", "--qualification-build-provenance"],
            "backendFeatures": ["real-execution", "android-copy-commit-helper"],
            "buildHost": build_host,
            "buildTarget": build_target,
            "rustcVersion": rustc_version,
            "androidNdkRevision": android_ndk_revision,
            "helperCompilerVersion": helper_compiler_version,
            "helperLinkerVersion": helper_linker_version,
            "helperTargets": ["aarch64-linux-android24", "x86_64-linux-android24"],
            "arm64HelperSha256": arm64_helper_digest,
            "x86_64HelperSha256": x86_64_helper_digest,
            "gitCommit": git_commit,
            "materialBuildDigest": material_build_digest,
            "materialInputsDigest": material_inputs_digest,
        }))
    }

    #[cfg(not(all(feature = "real-execution", feature = "android-copy-commit-helper")))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(
        feature = "android-copy-commit-helper",
        restricted_execution_copy_commit_helper
    ))]
    #[test]
    fn embedded_android_helpers_require_the_build_digest_and_intended_abi() {
        let arm = super::verified_android_helper("arm64-v8a").unwrap();
        let x86 = super::verified_android_helper("x86_64").unwrap();
        let expected = env!("EMU_CHEF_COPY_COMMIT_HELPER_AARCH64_SHA256");
        assert!(!super::helper_matches(x86, 183, expected));
        assert!(!super::helper_matches(arm, 62, expected));
        let mut changed = arm.to_vec();
        *changed.last_mut().unwrap() ^= 1;
        assert!(!super::helper_matches(&changed, 183, expected));
        assert!(super::verified_android_helper("unsupported-abi").is_none());
    }
    use super::{restricted_execution_policy, source_identity};
    use serde_json::json;

    #[test]
    fn source_identity_requires_the_complete_compile_time_binding() {
        assert_eq!(
            source_identity(Some("commit"), Some("build"), Some("inputs")),
            Some(("commit", "build", "inputs")),
        );
        assert_eq!(source_identity(Some("a"), None, Some("sha256:cccc")), None,);
    }

    #[test]
    fn restricted_execution_startup_requires_all_gates_and_matching_identity() {
        let identity = json!({
            "appVersion": "0.1.0",
            "gitCommit": "1".repeat(40),
            "materialBuildDigest": format!("sha256:{}", "a".repeat(64)),
            "realExecutionEnabled": true,
            "qualificationContract": 1,
        });
        let encoded = serde_json::to_string(&identity).unwrap();
        let arguments = vec![
            "--restrict-privileged-execution".to_string(),
            "--qualification-source-identity".to_string(),
            encoded.clone(),
        ];

        assert_eq!(
            restricted_execution_policy(&arguments, true, true, true, Some(&encoded)).unwrap(),
            Some(encoded.clone())
        );
        for (debug_build, real_execution, runtime_opt_in) in [
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            assert!(restricted_execution_policy(
                &arguments,
                debug_build,
                real_execution,
                runtime_opt_in,
                Some(&encoded),
            )
            .is_err());
        }
    }

    #[test]
    fn restricted_execution_startup_rejects_missing_or_mismatched_identity() {
        let identity = json!({
            "appVersion": "0.1.0",
            "gitCommit": "1".repeat(40),
            "materialBuildDigest": format!("sha256:{}", "a".repeat(64)),
            "realExecutionEnabled": true,
            "qualificationContract": 1,
        });
        let encoded = serde_json::to_string(&identity).unwrap();
        let arguments = vec![
            "--restrict-privileged-execution".to_string(),
            "--qualification-source-identity".to_string(),
            encoded.clone(),
        ];
        let no_restriction = vec!["--cache-root".to_string(), "/tmp/cache".to_string()];

        assert_eq!(
            restricted_execution_policy(&no_restriction, true, true, true, None).unwrap(),
            None
        );
        assert!(restricted_execution_policy(&arguments, true, true, true, None).is_err());
        assert!(restricted_execution_policy(
            &arguments,
            true,
            true,
            true,
            Some(r#"{"unexpected":true}"#),
        )
        .is_err());
    }

    #[test]
    fn restricted_execution_generation_requires_one_positive_native_value() {
        use super::restricted_execution_runtime_generation;

        assert!(restricted_execution_runtime_generation(&[], true).is_err());
        assert!(restricted_execution_runtime_generation(
            &["--runtime-generation".to_string(), "0".to_string()],
            true,
        )
        .is_err());
        assert!(restricted_execution_runtime_generation(
            &[
                "--runtime-generation".to_string(),
                "7".to_string(),
                "--runtime-generation".to_string(),
                "8".to_string(),
            ],
            true,
        )
        .is_err());
        assert_eq!(
            restricted_execution_runtime_generation(
                &["--runtime-generation".to_string(), "7".to_string()],
                true,
            )
            .unwrap(),
            Some(7)
        );
    }
}
