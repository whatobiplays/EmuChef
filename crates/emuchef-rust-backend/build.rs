use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const AUTHORED_CATALOG_DIRECTORIES: &[&str] =
    &["apps", "recipes", "device_profiles", "device_plans"];

/// Identifies the compiler and linker selected for both embedded Android helpers.
struct HelperToolchain {
    compiler: PathBuf,
    additional_compilers: Vec<PathBuf>,
    linker: PathBuf,
    linker_version_args: Vec<&'static str>,
}

const RESTRICTED_EXECUTION_BUILD_IDENTITY_ENV: &str =
    "EMU_CHEF_RESTRICTED_EXECUTION_BUILD_IDENTITY";

/// Hashes the authored files included by runtime catalog integrity checks.
fn authored_catalog_sha256() -> String {
    let manifest_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").expect("Cargo provides CARGO_MANIFEST_DIR"),
    );
    let root = manifest_dir.join("../../authored");
    let mut files = Vec::new();
    for directory in AUTHORED_CATALOG_DIRECTORIES {
        let directory_path = root.join(directory);
        let metadata = fs::symlink_metadata(&directory_path)
            .expect("authored catalog is missing a required directory");
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            panic!("authored catalog required directory must be a real directory");
        }
        collect_authored_catalog_files(&root, &directory_path, &mut files);
    }
    files.sort_by(|left: &(String, PathBuf), right| left.0.cmp(&right.0));

    let mut hasher = Sha256::new();
    for (relative, path) in files {
        let content = fs::read(&path).expect("authored catalog file is readable");
        hasher.update(relative.len().to_string().as_bytes());
        hasher.update(b":");
        hasher.update(relative.as_bytes());
        hasher.update(content.len().to_string().as_bytes());
        hasher.update(b":");
        hasher.update(&content);
    }
    hex::encode(hasher.finalize())
}

/// Collects and watches the YAML and app templates hashed at runtime.
/// Watching each visited directory makes later file additions and removals
/// rerun the build script before it embeds the catalog digest.
fn collect_authored_catalog_files(
    root: &Path,
    directory: &Path,
    files: &mut Vec<(String, PathBuf)>,
) {
    println!("cargo:rerun-if-changed={}", directory.display());
    let entries = fs::read_dir(directory).expect("authored catalog directory is readable");
    for entry in entries {
        let entry = entry.expect("authored catalog entry is readable");
        let path = entry.path();
        println!("cargo:rerun-if-changed={}", path.display());
        let file_type = entry
            .file_type()
            .expect("authored catalog entry type is readable");
        if file_type.is_symlink() {
            panic!("authored catalog must not contain symlinks");
        } else if file_type.is_dir() {
            collect_authored_catalog_files(root, &path, files);
        } else if file_type.is_file() && entry.file_name() == ".gitkeep" {
            continue;
        } else if file_type.is_file()
            && (is_authored_yaml(&path) || is_app_configuration_template_asset(root, &path))
        {
            let relative = path
                .strip_prefix(root)
                .expect("catalog file remains below its root")
                .to_string_lossy()
                .replace('\\', "/");
            files.push((relative, path));
        } else {
            panic!("authored catalog contains an unsupported entry");
        }
    }
}

fn is_authored_yaml(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("yaml" | "yml")
    )
}

fn is_app_configuration_template_asset(root: &Path, path: &Path) -> bool {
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
        && path.extension().and_then(|extension| extension.to_str()) == Some("cfg")
}

fn main() {
    let authored_catalog_sha256 = authored_catalog_sha256();
    println!("cargo:rustc-env=EMUCHEF_AUTHORED_CATALOG_SHA256={authored_catalog_sha256}");
    println!("cargo:rerun-if-env-changed={RESTRICTED_EXECUTION_BUILD_IDENTITY_ENV}");
    let restricted_execution = embed_restricted_execution_identity();
    // A restricted sidecar still uses Android CopyCommit. Its existing build
    // identity enables the helper without changing Cargo feature provenance.
    println!("cargo:rustc-check-cfg=cfg(restricted_execution_copy_commit_helper)");
    if restricted_execution {
        println!("cargo:rustc-cfg=restricted_execution_copy_commit_helper");
    }
    let source = PathBuf::from("src/executor/copy_commit_helper.c");
    println!("cargo:rerun-if-changed={}", source.display());
    let qualification_identity = [
        (
            "EMUCHEF_CONFIG_CREATE_QUALIFICATION_BUILD_GIT_COMMIT",
            "EMU_CHEF_CONFIG_CREATE_QUALIFICATION_BUILD_GIT_COMMIT",
        ),
        (
            "EMUCHEF_CONFIG_CREATE_QUALIFICATION_MATERIAL_DIGEST",
            "EMU_CHEF_CONFIG_CREATE_QUALIFICATION_MATERIAL_DIGEST",
        ),
        (
            "EMUCHEF_CONFIG_CREATE_QUALIFICATION_MATERIAL_INPUTS_DIGEST",
            "EMU_CHEF_CONFIG_CREATE_QUALIFICATION_MATERIAL_INPUTS_DIGEST",
        ),
    ];
    let mut identity_values = Vec::with_capacity(qualification_identity.len());
    for (input_name, output_name) in qualification_identity {
        println!("cargo:rerun-if-env-changed={input_name}");
        identity_values.push((output_name, env::var(input_name).ok()));
    }
    let supplied_identity_count = identity_values
        .iter()
        .filter(|(_, value)| value.is_some())
        .count();
    if supplied_identity_count != 0 && supplied_identity_count != identity_values.len() {
        panic!(
            "configuration-create qualification build identity must be supplied as a complete set"
        );
    }
    if supplied_identity_count == identity_values.len() {
        for (name, value) in identity_values {
            let value = value.expect("complete qualification identity was checked");
            if value.contains('\n') || value.contains('\r') {
                panic!("configuration-create qualification build identity contains a line break");
            }
            println!("cargo:rustc-env={name}={value}");
        }
    }
    for name in [
        "ANDROID_NDK_HOME",
        "ANDROID_NDK_ROOT",
        "ANDROID_SDK_ROOT",
        "ANDROID_HOME",
        "CC",
        "PATH",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }

    if env::var_os("CARGO_FEATURE_ANDROID_COPY_COMMIT_HELPER").is_none() && !restricted_execution {
        return;
    }

    let target = required_env("TARGET");
    let host = required_env("HOST");
    println!("cargo:rerun-if-env-changed=RUSTC");
    let rustc = env::var_os("RUSTC")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| panic!("Cargo did not provide RUSTC"));
    let rustc_version = command_version(
        rustc.as_os_str(),
        &["--version"],
        "configured Rust compiler",
    );
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo"));
    let ndk = find_ndk()
        .unwrap_or_else(|| panic!("android-copy-commit-helper requires an installed Android NDK"));
    let ndk_revision = ndk_revision(&ndk);
    let host_tag = match (env::consts::OS, env::consts::ARCH) {
        ("macos", "aarch64") => "darwin-arm64",
        ("macos", "x86_64") => "darwin-x86_64",
        ("linux", "x86_64") => "linux-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        ("windows", "x86_64") => "windows-x86_64",
        target => panic!("Android NDK host toolchain is unsupported for {target:?}"),
    };
    let prebuilt = ndk.join("toolchains/llvm/prebuilt");
    let expected_toolchain = prebuilt.join(host_tag);
    let (toolchain, has_native_ndk_tools) = if expected_toolchain.is_dir() {
        (expected_toolchain, true)
    } else if env::consts::OS == "macos"
        && env::consts::ARCH == "aarch64"
        && prebuilt.join("darwin-x86_64").is_dir()
    {
        // Apple Clang and Rust's native rust-lld can use the NDK sysroot and
        // runtime archives without executing the NDK's x86_64 host binaries.
        (prebuilt.join("darwin-x86_64"), false)
    } else {
        panic!("Android NDK host tools are missing for {host_tag}");
    };
    let tool_bin = toolchain.join("bin");
    let aarch64_output = out_dir.join("copy-commit-helper-aarch64");
    let x86_64_output = out_dir.join("copy-commit-helper-x86_64");
    let helper_toolchain = if !cfg!(windows)
        && has_native_ndk_tools
        && tool_bin.join("aarch64-linux-android24-clang").is_file()
        && tool_bin.join("x86_64-linux-android24-clang").is_file()
    {
        let compiler = tool_bin.join("aarch64-linux-android24-clang");
        let x86_64_compiler = tool_bin.join("x86_64-linux-android24-clang");
        let linker = ndk_linker(&tool_bin);
        compile_android_helper(&compiler, &linker, &source, &aarch64_output);
        compile_android_helper(&x86_64_compiler, &linker, &source, &x86_64_output);
        HelperToolchain {
            compiler,
            additional_compilers: vec![x86_64_compiler],
            linker,
            linker_version_args: vec!["--version"],
        }
    } else {
        let aarch64_toolchain = compile_android_helper_with_host_tools(
            &toolchain,
            &source,
            &aarch64_output,
            "aarch64-linux-android24",
            "aarch64-linux-android",
            "aarch64",
        );
        let x86_64_toolchain = compile_android_helper_with_host_tools(
            &toolchain,
            &source,
            &x86_64_output,
            "x86_64-linux-android24",
            "x86_64-linux-android",
            "x86_64",
        );
        if aarch64_toolchain.compiler != x86_64_toolchain.compiler
            || aarch64_toolchain.linker != x86_64_toolchain.linker
        {
            panic!("Android helper targets selected different compiler or linker tools");
        }
        aarch64_toolchain
    };

    emit_provenance(
        &target,
        &host,
        &rustc_version,
        &ndk_revision,
        &helper_toolchain,
    );
    for (name, artifact) in [
        (
            "EMU_CHEF_COPY_COMMIT_HELPER_AARCH64_SHA256",
            &aarch64_output,
        ),
        ("EMU_CHEF_COPY_COMMIT_HELPER_X86_64_SHA256", &x86_64_output),
    ] {
        use sha2::{Digest, Sha256};
        let bytes = fs::read(artifact).expect("read built Android helper for verification");
        println!(
            "cargo:rustc-env={name}={}",
            hex::encode(Sha256::digest(bytes))
        );
    }

    #[cfg(unix)]
    {
        let host_compiler = env::var_os("CC").unwrap_or_else(|| "cc".into());
        let host_output = out_dir.join("copy-commit-helper-host");
        run_compiler(
            Command::new(host_compiler)
                .arg("-std=c11")
                .arg("-O2")
                .arg("-Wall")
                .arg("-Wextra")
                .arg("-Werror")
                .arg(&source)
                .arg("-o")
                .arg(&host_output),
            "host contract helper",
        );
        println!(
            "cargo:rustc-env=EMU_CHEF_COPY_COMMIT_HELPER_HOST={}",
            host_output.display()
        );
    }

    println!(
        "cargo:rustc-env=EMU_CHEF_COPY_COMMIT_HELPER_AARCH64={}",
        out_dir.join("copy-commit-helper-aarch64").display()
    );
    println!(
        "cargo:rustc-env=EMU_CHEF_COPY_COMMIT_HELPER_X86_64={}",
        out_dir.join("copy-commit-helper-x86_64").display()
    );
}

fn embed_restricted_execution_identity() -> bool {
    let Some(identity) = env::var_os(RESTRICTED_EXECUTION_BUILD_IDENTITY_ENV) else {
        println!("cargo:rustc-env={RESTRICTED_EXECUTION_BUILD_IDENTITY_ENV}=");
        return false;
    };
    let identity = identity.to_string_lossy();
    if identity.is_empty() || identity.contains(['\n', '\r']) {
        panic!("restricted execution build identity is malformed");
    }
    if env::var("PROFILE").as_deref() != Ok("debug")
        || env::var_os("CARGO_FEATURE_REAL_EXECUTION").is_none()
    {
        panic!("restricted execution identity requires a debug real-execution build");
    }

    for name in ["HOST", "TARGET", "PROFILE", "CARGO_FEATURE_REAL_EXECUTION"] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    let manifest_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").expect("Cargo provides CARGO_MANIFEST_DIR"),
    );
    let repository_root = manifest_dir.join("../..");
    let host = env::var("HOST").expect("Cargo provides HOST");
    let target = env::var("TARGET").expect("Cargo provides TARGET");
    if host != target {
        panic!("restricted execution identity requires a native host target");
    }
    let target_os = env::var("CARGO_CFG_TARGET_OS").expect("Cargo provides target OS");
    let target_arch =
        env::var("CARGO_CFG_TARGET_ARCH").expect("Cargo provides target architecture");
    if !matches!(target_os.as_str(), "linux" | "macos")
        || !matches!(target_arch.as_str(), "aarch64" | "x86_64")
    {
        panic!("restricted execution identity requires a supported native host and target");
    }

    let tracked_files = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(&repository_root)
        .output()
        .expect("git must be available to validate a restricted candidate");
    if !tracked_files.status.success() {
        panic!("could not enumerate restricted candidate source inputs");
    }
    let tracked_files = String::from_utf8(tracked_files.stdout)
        .expect("tracked restricted candidate paths must be UTF-8");
    for path in tracked_files.split('\0').filter(|path| !path.is_empty()) {
        println!(
            "cargo:rerun-if-changed={}",
            repository_root.join(path).display()
        );
    }

    let computed_identity = Command::new("node")
        .args([
            "tools/device-qualification.mjs",
            "--build-identity",
            "--require-clean",
        ])
        .current_dir(&repository_root)
        .output()
        .expect("Node.js must be available to validate a restricted candidate");
    if !computed_identity.status.success() {
        panic!(
            "restricted candidate identity validation failed: {}",
            String::from_utf8_lossy(&computed_identity.stderr).trim()
        );
    }
    let computed_identity = String::from_utf8(computed_identity.stdout)
        .expect("restricted candidate identity must be UTF-8");
    if computed_identity.trim_end_matches(['\r', '\n']) != identity.as_ref() {
        panic!("restricted execution identity does not match the clean source candidate");
    }

    println!("cargo:rustc-env={RESTRICTED_EXECUTION_BUILD_IDENTITY_ENV}={identity}");
    true
}

fn find_ndk() -> Option<PathBuf> {
    for name in ["ANDROID_NDK_HOME", "ANDROID_NDK_ROOT"] {
        if let Some(path) = env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
        {
            return Some(path);
        }
    }

    let mut sdk_roots = Vec::new();
    for name in ["ANDROID_SDK_ROOT", "ANDROID_HOME"] {
        if let Some(path) = env::var_os(name).map(PathBuf::from) {
            sdk_roots.push(path);
        }
    }
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        sdk_roots.push(home.join("Library/Android/sdk"));
        sdk_roots.push(home.join("Android/Sdk"));
    }

    for sdk in sdk_roots {
        let ndk_root = sdk.join("ndk");
        let Ok(entries) = fs::read_dir(ndk_root) else {
            continue;
        };
        let mut versions = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect::<Vec<_>>();
        versions.sort();
        if let Some(latest) = versions.pop() {
            return Some(latest);
        }
    }
    None
}

/// Reads the NDK revision from the selected installation's package metadata.
fn ndk_revision(ndk: &Path) -> String {
    let properties = ndk.join("source.properties");
    println!("cargo:rerun-if-changed={}", properties.display());
    let contents = fs::read_to_string(&properties).unwrap_or_else(|error| {
        panic!(
            "could not read Android NDK metadata at {}: {error}",
            properties.display()
        )
    });
    let revision = contents
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once('=')?;
            (name.trim() == "Pkg.Revision").then(|| value.trim())
        })
        .unwrap_or_else(|| {
            panic!(
                "Android NDK metadata has no Pkg.Revision: {}",
                properties.display()
            )
        });
    sanitize_provenance("Android NDK revision", revision)
}

fn ndk_linker(tool_bin: &Path) -> PathBuf {
    let linker = tool_bin.join("ld.lld");
    if !linker.is_file() {
        panic!("Android NDK linker is missing: {}", linker.display());
    }
    linker
}

/// Emits build provenance after both Android helpers compile with one toolchain.
fn emit_provenance(
    target: &str,
    host: &str,
    rustc_version: &str,
    ndk_revision: &str,
    toolchain: &HelperToolchain,
) {
    let compiler_version = command_version(
        toolchain.compiler.as_os_str(),
        &["--version"],
        "Android helper compiler",
    );
    for compiler in &toolchain.additional_compilers {
        let version = command_version(
            compiler.as_os_str(),
            &["--version"],
            "Android helper compiler",
        );
        if version != compiler_version {
            panic!("Android helper targets selected compiler versions that do not match");
        }
    }
    let linker_version = command_version(
        toolchain.linker.as_os_str(),
        &toolchain.linker_version_args,
        "Android helper linker",
    );
    for (name, value) in [
        ("EMU_CHEF_CONFIG_CREATE_QUALIFICATION_BUILD_TARGET", target),
        ("EMU_CHEF_CONFIG_CREATE_QUALIFICATION_BUILD_HOST", host),
        (
            "EMU_CHEF_CONFIG_CREATE_QUALIFICATION_RUSTC_VERSION",
            rustc_version,
        ),
        (
            "EMU_CHEF_CONFIG_CREATE_QUALIFICATION_ANDROID_NDK_REVISION",
            ndk_revision,
        ),
        (
            "EMU_CHEF_CONFIG_CREATE_QUALIFICATION_HELPER_COMPILER_VERSION",
            &compiler_version,
        ),
        (
            "EMU_CHEF_CONFIG_CREATE_QUALIFICATION_HELPER_LINKER_VERSION",
            &linker_version,
        ),
    ] {
        let value = sanitize_provenance(name, value);
        println!("cargo:rustc-env={name}={value}");
    }
}

fn required_env(name: &str) -> String {
    let value =
        env::var(name).unwrap_or_else(|error| panic!("Cargo did not provide {name}: {error}"));
    sanitize_provenance(name, &value)
}

fn sanitize_provenance(name: &str, value: &str) -> String {
    if value.is_empty() || value.chars().any(char::is_control) {
        panic!("{name} is empty or contains a forbidden control character");
    }
    value.to_owned()
}

fn command_version(program: &std::ffi::OsStr, arguments: &[&str], description: &str) -> String {
    let output = Command::new(program)
        .args(arguments)
        .output()
        .unwrap_or_else(|error| panic!("could not query {description} version: {error}"));
    if !output.status.success() {
        panic!("could not query {description} version: {}", output.status);
    }
    let bytes = if output.stdout.is_empty() {
        &output.stderr
    } else {
        &output.stdout
    };
    let text = String::from_utf8(bytes.clone())
        .unwrap_or_else(|error| panic!("{description} version is not valid UTF-8: {error}"));
    let version = text.lines().next().unwrap_or_default().trim();
    sanitize_provenance(description, version)
}

fn compile_android_helper(compiler: &Path, linker: &Path, source: &Path, output: &Path) {
    if !compiler.is_file() {
        panic!(
            "Android NDK helper compiler is missing: {}",
            compiler.display()
        );
    }
    run_compiler(
        Command::new(compiler)
            .arg(format!("--ld-path={}", linker.display()))
            .arg("-std=c11")
            .arg("-O2")
            .arg("-Wall")
            .arg("-Wextra")
            .arg("-Werror")
            .arg(source)
            .arg("-o")
            .arg(output),
        "Android selected-root helper",
    );
}

fn compile_android_helper_with_host_tools(
    ndk_toolchain: &Path,
    source: &Path,
    output: &Path,
    target: &str,
    sysroot_triple: &str,
    architecture: &str,
) -> HelperToolchain {
    let host = env::var("HOST").expect("Cargo sets HOST for build scripts");
    let clang = if cfg!(windows) {
        ndk_toolchain.join("bin/clang.exe").into_os_string()
    } else {
        env::var_os("CC").unwrap_or_else(|| "clang".into())
    };
    if cfg!(windows) && !PathBuf::from(&clang).is_file() {
        panic!(
            "Android NDK host Clang is missing: {}",
            PathBuf::from(&clang).display()
        );
    }
    let sysroot = ndk_toolchain.join("sysroot");
    let resource_root = ndk_toolchain.join("lib/clang");
    let resource_version = fs::read_dir(&resource_root)
        .unwrap_or_else(|error| {
            panic!(
                "could not inspect Android NDK Clang resources at {}: {error}",
                resource_root.display()
            )
        })
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .max()
        .unwrap_or_else(|| {
            panic!(
                "Android NDK Clang resources are missing under {}",
                resource_root.display()
            )
        });
    let rust_lld = find_rust_lld(&host).unwrap_or_else(|| {
        panic!(
            "host Clang fallback requires native rust-lld for Cargo host {host}; checked Cargo RUSTC and the active rustup toolchain"
        )
    });
    let compiler = PathBuf::from(&clang);
    let linker = rust_lld.clone();
    #[cfg(windows)]
    let linker_version_args = vec!["--version"];
    #[cfg(not(windows))]
    let linker_version_args = vec!["-flavor", "gnu", "--version"];
    #[cfg(unix)]
    let lld_path = {
        let lld_alias = output.with_file_name(format!(
            "{}-ld.lld",
            output.file_name().unwrap().to_string_lossy()
        ));
        if lld_alias.exists() {
            fs::remove_file(&lld_alias).unwrap_or_else(|error| {
                panic!(
                    "could not replace linker alias {}: {error}",
                    lld_alias.display()
                )
            });
        }
        std::os::unix::fs::symlink(&rust_lld, &lld_alias).unwrap_or_else(|error| {
            panic!(
                "could not create Rust LLD alias {}: {error}",
                lld_alias.display()
            )
        });
        lld_alias
    };
    #[cfg(windows)]
    let lld_path = rust_lld;
    #[cfg(not(any(unix, windows)))]
    let lld_path = {
        let _ = rust_lld;
        panic!("Android helper linking is unsupported on this host");
    };

    let sysroot_library = sysroot.join("usr/lib").join(sysroot_triple).join("24");
    let compiler_runtime = resource_version.join("lib/linux").join(architecture);
    run_compiler(
        Command::new(clang)
            .arg(format!("--target={target}"))
            .arg(format!("--sysroot={}", sysroot.display()))
            .arg(format!("-resource-dir={}", resource_version.display()))
            .arg(format!("--ld-path={}", lld_path.display()))
            .arg("-rtlib=compiler-rt")
            .arg("-unwindlib=none")
            .arg(format!("-L{}", compiler_runtime.display()))
            .arg(format!("-L{}", sysroot_library.display()))
            .arg("-std=c11")
            .arg("-O2")
            .arg("-Wall")
            .arg("-Wextra")
            .arg("-Werror")
            .arg(source)
            .arg("-o")
            .arg(output),
        "Android selected-root helper through host Clang and Rust LLD",
    );
    HelperToolchain {
        compiler,
        additional_compilers: Vec::new(),
        linker,
        linker_version_args,
    }
}

fn find_rust_lld(host: &str) -> Option<PathBuf> {
    let mut rustc_candidates = Vec::new();
    if let Some(rustc) = env::var_os("RUSTC") {
        rustc_candidates.push(rustc);
    }
    if let Ok(output) = Command::new("rustup").args(["which", "rustc"]).output() {
        if output.status.success() {
            rustc_candidates.push(
                String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .to_string()
                    .into(),
            );
        }
    }

    for rustc in rustc_candidates {
        let Ok(output) = Command::new(rustc).args(["--print", "sysroot"]).output() else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let sysroot = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
        let linker_directory = sysroot.join("lib/rustlib").join(host).join("bin");
        // Clang invokes its linker in GNU mode. The Windows Rust toolchain
        // provides a wrapper that selects that mode for rust-lld.exe.
        let rust_lld = if cfg!(windows) {
            linker_directory.join("gcc-ld/ld.lld.exe")
        } else {
            linker_directory.join("rust-lld")
        };
        if rust_lld.is_file() {
            return Some(rust_lld);
        }
    }
    None
}

fn run_compiler(command: &mut Command, description: &str) {
    let status = command
        .status()
        .unwrap_or_else(|error| panic!("could not start {description} compiler: {error}"));
    if !status.success() {
        panic!("{description} compilation failed with {status}");
    }
}
