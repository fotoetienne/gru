//! `gru upgrade`: install the latest GitHub release of Gru.
//!
//! Two install methods are supported, chosen from where the running binary lives:
//! - **Cargo**: the binary is under `$CARGO_HOME/bin` (installed from source via
//!   `cargo install`). Rebuilds with `cargo install --git <repo> --tag <tag>`,
//!   verifying the build before it touches the running install.
//! - **Prebuilt**: anything else (installed from a release tarball). Downloads the
//!   release asset for this target, verifies its SHA-256 checksum, and atomically
//!   replaces the running binary.
//!
//! The existing binary is only touched after the new one is fully built or
//! downloaded and verified, so a failed upgrade leaves the current install intact.

use anyhow::{bail, Context, Result};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

use crate::version_check::{
    fetch_latest_release_tag, strip_v, SemVer, CURRENT_VERSION, RELEASE_REPO,
};

/// Target triple this binary was built for (set in build.rs).
const BUILD_TARGET: &str = env!("GRU_BUILD_TARGET");

/// Targets published as prebuilt release assets (must match release.yml).
const PREBUILT_TARGETS: &[&str] = &[
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-gnu",
];

/// Exit code from `gru upgrade --check` when a newer release is available.
pub(crate) const UPDATE_AVAILABLE_EXIT_CODE: i32 = 10;

/// How long `gru upgrade` waits for the GitHub API (longer than the startup check).
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq)]
enum InstallMethod {
    /// Installed by `cargo install` into `root` (as configured, not
    /// canonicalized, so it names the directory holding cargo's tracking records).
    Cargo {
        root: PathBuf,
    },
    Prebuilt,
    /// A binary inside a cargo `target/` directory (local `cargo build`).
    LocalBuild,
}

/// What `gru upgrade` should do given the current and latest versions.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// Latest release is newer: install it.
    Upgrade,
    /// Same version and `--force` given: reinstall it.
    Reinstall,
    /// Same version, no `--force`.
    UpToDate,
    /// Running version is newer than the latest release (e.g. a dev build).
    AheadOfRelease,
}

fn decide(latest: &str, current: &str, force: bool) -> Result<Action> {
    let l = SemVer::parse(latest)
        .with_context(|| format!("Cannot parse latest release version '{}'", latest))?;
    let c = SemVer::parse(current)
        .with_context(|| format!("Cannot parse current version '{}'", current))?;
    Ok(match l.cmp(&c) {
        Ordering::Greater => Action::Upgrade,
        Ordering::Equal if force => Action::Reinstall,
        Ordering::Equal => Action::UpToDate,
        Ordering::Less => Action::AheadOfRelease,
    })
}

/// Handles `gru upgrade`.
///
/// - `check`: only report whether an upgrade is available; exits with
///   [`UPDATE_AVAILABLE_EXIT_CODE`] when one is.
/// - `force`: reinstall even if already on the latest version.
pub(crate) async fn handle_upgrade(check: bool, force: bool) -> Result<i32> {
    let tag = fetch_latest_release_tag(FETCH_TIMEOUT)
        .await
        .context("Could not determine the latest Gru release")?;
    let latest = strip_v(&tag);

    // `--check` never reinstalls, so ignore `--force` there.
    let action = decide(latest, CURRENT_VERSION, force && !check)?;
    match action {
        Action::UpToDate => {
            println!("gru is already up to date (v{})", CURRENT_VERSION);
            return Ok(0);
        }
        Action::AheadOfRelease => {
            println!(
                "gru v{} is newer than the latest release (v{}); nothing to do",
                CURRENT_VERSION, latest
            );
            return Ok(0);
        }
        Action::Upgrade if check => {
            println!(
                "gru v{} available (current: v{}) — run `gru upgrade` to update",
                latest, CURRENT_VERSION
            );
            return Ok(UPDATE_AVAILABLE_EXIT_CODE);
        }
        Action::Upgrade | Action::Reinstall => {}
    }

    if cfg!(not(unix)) {
        bail!(
            "`gru upgrade` only supports macOS and Linux. Download v{} manually from \
             https://github.com/{}/releases/tag/{}",
            latest,
            RELEASE_REPO,
            tag
        );
    }

    let exe = std::env::current_exe()
        .context("Failed to locate the running gru binary")?
        .canonicalize()
        .context("Failed to resolve the path of the running gru binary")?;

    // Resolve the install method (and refuse unsupported setups) before
    // announcing anything, so the user never sees "Installing..." then a refusal.
    let method = detect_install_method(&exe, &cargo_roots());
    match method {
        InstallMethod::LocalBuild => bail!(
            "{} looks like a local cargo build. Update your checkout and rebuild instead:\n  \
             git pull && cargo install --path .",
            exe.display()
        ),
        InstallMethod::Prebuilt if !PREBUILT_TARGETS.contains(&BUILD_TARGET) => bail!(
            "No prebuilt release is published for target '{}'.\n\
             Upgrade from source instead:\n  \
             cargo install --git https://github.com/{} --tag {} --locked --force",
            BUILD_TARGET,
            RELEASE_REPO,
            tag
        ),
        InstallMethod::Cargo { .. } | InstallMethod::Prebuilt => {}
    }

    println!(
        "Installing gru v{} (current: v{})...",
        latest, CURRENT_VERSION
    );
    match &method {
        InstallMethod::Cargo { root } => {
            install_with_cargo(Path::new("cargo"), &tag, latest, &exe, root).await?
        }
        InstallMethod::Prebuilt => install_prebuilt(Path::new("gh"), &tag, latest, &exe).await?,
        InstallMethod::LocalBuild => unreachable!("rejected above"),
    }

    if action == Action::Reinstall {
        println!("✓ Reinstalled gru v{}", latest);
    } else {
        println!("✓ Upgraded gru v{} → v{}", CURRENT_VERSION, latest);
    }
    Ok(0)
}

/// A cargo install root and its `bin/` dir.
#[derive(Debug)]
struct CargoRoot {
    /// The root as configured (e.g. `~/.cargo`). Cargo keeps its tracking
    /// records (`.crates.toml`, `.crates2.json`) here, so promotion must use
    /// this path even if `bin/` is a symlink elsewhere.
    root: PathBuf,
    /// `root/bin`, canonicalized when it exists, for matching against the
    /// canonicalized running binary.
    bin: PathBuf,
}

impl CargoRoot {
    fn new(root: PathBuf) -> Self {
        let bin = root.join("bin");
        let bin = bin.canonicalize().unwrap_or(bin);
        Self { root, bin }
    }
}

/// Roots `cargo install` may have written gru to: `$CARGO_INSTALL_ROOT`,
/// `$CARGO_HOME`, and the default `~/.cargo`. Each is checked, since the
/// binary may predate a later change to either variable.
fn cargo_roots() -> Vec<CargoRoot> {
    let mut roots: Vec<PathBuf> = ["CARGO_INSTALL_ROOT", "CARGO_HOME"]
        .iter()
        .filter_map(|var| std::env::var_os(var).map(PathBuf::from))
        .collect();
    roots.extend(dirs::home_dir().map(|h| h.join(".cargo")));
    let mut out: Vec<CargoRoot> = Vec::new();
    for root in roots {
        let candidate = CargoRoot::new(root);
        if !out.iter().any(|r| r.bin == candidate.bin) {
            out.push(candidate);
        }
    }
    out
}

/// Binaries in a cargo bin dir were installed by `cargo install`; binaries in
/// a cargo profile dir (`target/<profile>/` or `target/<triple>/<profile>/`)
/// are local builds; everything else is prebuilt. A `bin/` dir is never a
/// profile dir, so e.g. `/opt/target/bin/gru` counts as prebuilt.
fn detect_install_method(exe: &Path, cargo_roots: &[CargoRoot]) -> InstallMethod {
    if let Some(r) = cargo_roots
        .iter()
        .find(|r| exe.parent() == Some(r.bin.as_path()))
    {
        return InstallMethod::Cargo {
            root: r.root.clone(),
        };
    }
    let in_bin_dir = exe
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|n| n == "bin");
    let in_target_dir = !in_bin_dir
        && exe
            .ancestors()
            .skip(1)
            .take(3)
            .any(|dir| dir.file_name().is_some_and(|n| n == "target"));
    if in_target_dir {
        InstallMethod::LocalBuild
    } else {
        InstallMethod::Prebuilt
    }
}

/// Installs the release with cargo without risking the working binary:
///
/// 1. Build into a temporary root and verify the result runs and reports `version`.
/// 2. Promote it with a second `cargo install --force` into the running binary's
///    root, sharing the first build's target dir so nothing recompiles. This lets
///    cargo update its tracking records (`.crates.toml`, `.crates2.json`) under
///    its own lock, so `cargo install --list` reports the new version.
/// 3. Re-verify the running path. If promotion failed or produced a bad binary,
///    fall back to swapping in the binary verified in step 1.
///
/// `cargo` is the cargo executable (injectable for tests). `root` is the
/// configured cargo root that `exe` was found under.
async fn install_with_cargo(
    cargo: &Path,
    tag: &str,
    version: &str,
    exe: &Path,
    root: &Path,
) -> Result<()> {
    let tmp = tempfile::tempdir().context("Failed to create a temporary directory")?;
    let target_dir = tmp.path().join("target");
    let staged_root = tmp.path().join("staged");

    // Throwaway root, so skip cargo's install-tracking metadata.
    let status = cargo_install(cargo, tag, &staged_root, &target_dir, &["--no-track"]).await?;
    if !status.success() {
        bail!(
            "cargo install failed ({}). Your existing gru installation is unchanged.",
            status
        );
    }
    let new_bin = staged_root.join("bin").join("gru");
    if !new_bin.is_file() {
        bail!(
            "cargo install did not produce {}. Your existing gru installation is unchanged.",
            new_bin.display()
        );
    }
    verify_binary(&new_bin, version).await?;

    // Only promote if `root/bin/gru` really is the running binary (it may be
    // reached through a symlinked `bin/`); otherwise cargo would update some
    // other install and its records.
    let root_bin = root.join("bin").join("gru");
    let same_file = matches!(
        (root_bin.canonicalize(), exe.canonicalize()),
        (Ok(a), Ok(b)) if a == b
    );
    if same_file {
        let promoted = cargo_install(cargo, tag, root, &target_dir, &["--force"])
            .await
            .is_ok_and(|s| s.success());
        if promoted && reports_version(&binary_version(exe).await.unwrap_or_default(), version) {
            return Ok(());
        }
        eprintln!(
            "warning: cargo could not update {} in place; installing the verified binary \
             directly. `cargo install --list` may still show the old version.",
            exe.display()
        );
    } else {
        eprintln!(
            "warning: {} is not the binary cargo tracks under {}; skipping cargo's \
             install tracking and installing the verified binary directly.",
            exe.display(),
            root.display()
        );
    }
    replace_verified(tmp, &new_bin, version, exe)
}

/// Runs `cargo install` for the release `tag` into `root`. stdio is inherited
/// so the user sees cargo's build progress.
async fn cargo_install(
    cargo: &Path,
    tag: &str,
    root: &Path,
    target_dir: &Path,
    extra: &[&str],
) -> Result<std::process::ExitStatus> {
    let repo_url = format!("https://github.com/{}", RELEASE_REPO);
    Command::new(cargo)
        .args(["install", "--git", &repo_url, "--tag", tag, "--locked"])
        // Explicit root: `install.root` config / CARGO_INSTALL_ROOT can't redirect it.
        .arg("--root")
        .arg(root)
        .arg("--target-dir")
        .arg(target_dir)
        // Pin the target to the running binary's, so a `build.target` /
        // CARGO_BUILD_TARGET cross-compile default can't produce a binary
        // that won't run here.
        .args(["--target", BUILD_TARGET])
        .args(extra)
        .arg("gru")
        .status()
        .await
        .context("Failed to run `cargo` (is the Rust toolchain installed?)")
}

/// Runs `<bin> --version` and returns its stdout.
async fn binary_version(bin: &Path) -> Result<String> {
    let output = Command::new(bin)
        .arg("--version")
        .output()
        .await
        .with_context(|| format!("Failed to execute {}", bin.display()))?;
    if !output.status.success() {
        bail!("{} --version failed ({})", bin.display(), output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `gh` is the GitHub CLI executable (injectable for tests).
async fn install_prebuilt(gh: &Path, tag: &str, version: &str, exe: &Path) -> Result<()> {
    let asset = format!("gru-{}.tar.gz", BUILD_TARGET);
    let checksum_asset = format!("{}.sha256", asset);

    let tmp = tempfile::tempdir().context("Failed to create a temporary directory")?;
    let tmp_path = tmp.path();

    // Same as `github::gh_cli_command`, but with an injectable executable.
    let output = Command::new(gh)
        .env("GH_HOST", "github.com")
        .args(["release", "download", tag, "--repo", RELEASE_REPO])
        .args(["--pattern", &asset, "--pattern", &checksum_asset])
        .arg("--dir")
        .arg(tmp_path)
        .output()
        .await
        .context("Failed to run `gh` (is the GitHub CLI installed?)")?;
    if !output.status.success() {
        bail!(
            "Failed to download {} from release {}: {}. Your existing gru installation \
             is unchanged.",
            asset,
            tag,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let tarball = tmp_path.join(&asset);
    let checksum_text = tokio::fs::read_to_string(tmp_path.join(&checksum_asset))
        .await
        .with_context(|| format!("Failed to read {}", checksum_asset))?;
    let expected = parse_sha256_file(&checksum_text)
        .with_context(|| format!("Malformed checksum file {}", checksum_asset))?;
    let actual = sha256_of(&tarball).await?;
    if !actual.eq_ignore_ascii_case(&expected) {
        bail!(
            "Checksum mismatch for {} (expected {}, got {}). Aborting upgrade; \
             your existing gru is unchanged.",
            asset,
            expected,
            actual
        );
    }

    let status = Command::new("tar")
        .arg("xzf")
        .arg(&tarball)
        .arg("-C")
        .arg(tmp_path)
        .status()
        .await
        .context("Failed to run `tar`")?;
    if !status.success() {
        bail!("Failed to extract {} ({})", asset, status);
    }

    let new_bin = tmp_path.join("gru");
    if !new_bin.is_file() {
        bail!("Release archive {} did not contain a `gru` binary", asset);
    }

    verify_and_replace(tmp, &new_bin, version, exe).await
}

/// Checks that `new_bin` runs and reports `version`, then atomically swaps it
/// over `exe`.
async fn verify_and_replace(
    tmp: tempfile::TempDir,
    new_bin: &Path,
    version: &str,
    exe: &Path,
) -> Result<()> {
    verify_binary(new_bin, version).await?;
    replace_verified(tmp, new_bin, version, exe)
}

/// Makes sure `new_bin` actually runs on this machine and reports `version`.
async fn verify_binary(new_bin: &Path, version: &str) -> Result<()> {
    let reported = binary_version(new_bin).await.context(
        "The new gru binary failed to run. Aborting upgrade; your existing gru is unchanged.",
    )?;
    if !reports_version(&reported, version) {
        bail!(
            "The new binary reports '{}', expected v{}. Aborting upgrade; \
             your existing gru is unchanged.",
            reported.trim(),
            version
        );
    }
    Ok(())
}

/// Atomically swaps the already-verified `new_bin` over `exe`. On permission
/// denied, saves just `new_bin` to a fresh `gru-upgrade-*` temp dir and prints
/// the `sudo install` command to finish. `tmp` (which may hold cargo build
/// artifacts) is always deleted, so repeated attempts don't pile up disk usage.
fn replace_verified(
    tmp: tempfile::TempDir,
    new_bin: &Path,
    version: &str,
    exe: &Path,
) -> Result<()> {
    if let Err(e) = replace_binary(new_bin, exe) {
        if e.kind() != std::io::ErrorKind::PermissionDenied {
            return Err(e).with_context(|| format!("Failed to replace {}", exe.display()));
        }
        // Keep the verified binary around so the user can finish with sudo.
        // (Re-running `gru upgrade` under sudo usually lacks `gh` auth.)
        let saved = save_verified_binary(new_bin).with_context(|| {
            format!(
                "Permission denied replacing {}, and saving the verified binary failed. \
                 Your existing gru installation is unchanged.",
                exe.display()
            )
        })?;
        drop(tmp);
        bail!(
            "Permission denied replacing {exe}. Your existing gru installation is unchanged.\n\
             The verified v{version} binary was saved to {new}. To finish, run:\n  \
             sudo install -m 755 {new} {exe}",
            exe = shell_quote(&exe.to_string_lossy()),
            new = shell_quote(&saved.to_string_lossy()),
        );
    }
    Ok(())
}

/// Copies `new_bin` alone into a new persistent `gru-upgrade-*` temp dir and
/// returns the saved path. Only the binary is kept, never build artifacts.
fn save_verified_binary(new_bin: &Path) -> std::io::Result<PathBuf> {
    let dir = tempfile::Builder::new().prefix("gru-upgrade-").tempdir()?;
    let saved = dir.path().join("gru");
    std::fs::copy(new_bin, &saved)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o755))?;
    }
    let dir = dir.keep();
    Ok(dir.join("gru"))
}

/// Checks `gru --version` output (`gru 0.2.0 (abc1234)`) names `version`.
/// Compared as SemVer, so build metadata (`1.0.0+build.1`) is ignored.
fn reports_version(output: &str, version: &str) -> bool {
    match (
        output.split_whitespace().nth(1).and_then(SemVer::parse),
        SemVer::parse(version),
    ) {
        (Some(reported), Some(expected)) => reported == expected,
        _ => false,
    }
}

/// Quotes `s` for a POSIX shell: wraps in single quotes, escaping embedded ones.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Atomically replaces `exe` with `new_bin`.
///
/// Stages into a randomly named file created exclusively (`O_EXCL`) in `exe`'s
/// directory, so a pre-planted symlink can't redirect the write, and the
/// rename stays on one filesystem. The staged file is removed on any error.
fn replace_binary(new_bin: &Path, exe: &Path) -> std::io::Result<()> {
    let dir = exe.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "binary has no parent dir")
    })?;
    let mut staged = tempfile::Builder::new()
        .prefix(".gru-upgrade-")
        .tempfile_in(dir)?;
    std::io::copy(&mut std::fs::File::open(new_bin)?, staged.as_file_mut())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staged
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o755))?;
    }
    staged.as_file().sync_all()?;
    staged.persist(exe).map_err(|e| e.error)?;
    Ok(())
}

/// Extracts the hex digest from `sha256sum`/`shasum` output (`<hash>  <file>`).
///
/// GNU coreutils prefixes the line with `\` when the file name needed
/// escaping (e.g. it contains a backslash or newline); that prefix is ignored.
fn parse_sha256_file(text: &str) -> Option<String> {
    let hash = text.split_whitespace().next()?;
    let hash = hash.strip_prefix('\\').unwrap_or(hash);
    (hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit())).then(|| hash.to_string())
}

/// Computes the SHA-256 of `path` using `sha256sum`, falling back to `shasum -a 256`.
///
/// The file is fed on stdin, so the tool never prints (or escapes) the path:
/// a `TMPDIR` containing backslashes or newlines can't corrupt the output.
async fn sha256_of(path: &Path) -> Result<String> {
    let attempts: [(&str, &[&str]); 2] = [("sha256sum", &[]), ("shasum", &["-a", "256"])];
    for (program, args) in attempts {
        let file = std::fs::File::open(path)
            .with_context(|| format!("Failed to open {} for checksumming", path.display()))?;
        let Ok(output) = Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::from(file))
            .output()
            .await
        else {
            continue;
        };
        if output.status.success() {
            if let Some(hash) = parse_sha256_file(&String::from_utf8_lossy(&output.stdout)) {
                return Ok(hash);
            }
        }
    }
    bail!("Could not compute SHA-256 checksum with `sha256sum` or `shasum -a 256`")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixtures for exercising `install_with_cargo` against a stub `cargo`.
    #[cfg(unix)]
    mod cargo_promotion {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        const VERSION: &str = "9.9.9";

        /// A fake `gru` that reports `version`.
        fn fake_gru(version: &str) -> String {
            format!("#!/bin/sh\necho 'gru {version} (stub)'\n")
        }

        fn write_executable(path: &Path, contents: &str) {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// Writes a stub `cargo` that installs `staged` into `--root` when
        /// staging (`--no-track`), and runs `promote` (a shell snippet with
        /// `$root` set) when promoting (`--force`).
        fn stub_cargo(dir: &Path, staged: &str, promote: &str) -> PathBuf {
            let script = format!(
                r#"#!/bin/sh
root=""; mode=""; tdir=""
while [ $# -gt 0 ]; do
  case "$1" in
    --root) root="$2"; shift ;;
    --target-dir) tdir="$2"; shift ;;
    --no-track) mode=stage ;;
    --force) mode=promote ;;
  esac
  shift
done
# Fake build artifacts, to check they're never retained.
mkdir -p "$tdir/release" && echo artifacts > "$tdir/release/big"
mkdir -p "$root/bin" 2>/dev/null
if [ "$mode" = stage ]; then
cat > "$root/bin/gru" <<'GRU'
{staged}GRU
chmod 755 "$root/bin/gru"
exit 0
fi
{promote}
"#
            );
            let cargo = dir.join("cargo");
            write_executable(&cargo, &script);
            cargo
        }

        /// A cargo-style install root holding the old gru: `<root>/bin/gru`.
        fn old_install(dir: &Path) -> PathBuf {
            let exe = dir.join("root").join("bin").join("gru");
            write_executable(&exe, &fake_gru("0.0.1"));
            exe
        }

        #[tokio::test]
        async fn successful_promotion_updates_binary_and_tracking() {
            let dir = tempfile::tempdir().unwrap();
            let exe = old_install(dir.path());
            let good = fake_gru(VERSION);
            let promote = format!(
                "cat > \"$root/bin/gru\" <<'GRU'\n{good}GRU\nchmod 755 \"$root/bin/gru\"\n\
                 touch \"$root/.crates.toml\"\nexit 0"
            );
            let cargo = stub_cargo(dir.path(), &good, &promote);

            install_with_cargo(&cargo, "v9.9.9", VERSION, &exe, &dir.path().join("root"))
                .await
                .unwrap();

            assert_eq!(std::fs::read_to_string(&exe).unwrap(), good);
            assert!(dir.path().join("root/.crates.toml").exists());
        }

        /// Real-cargo smoke test: builds the `v0.1.0` tag from GitHub, then
        /// promotes it into a throwaway root over a fake old binary. Slow and
        /// needs network, so run on demand:
        /// `cargo nextest run --run-ignored ignored-only real_cargo_upgrade_smoke`.
        #[tokio::test]
        #[ignore = "builds gru from GitHub with the real cargo; slow, needs network"]
        async fn real_cargo_upgrade_smoke() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("root");
            let exe = old_install(dir.path());

            install_with_cargo(Path::new("cargo"), "v0.1.0", "0.1.0", &exe, &root)
                .await
                .unwrap();

            let reported = binary_version(&exe).await.unwrap();
            assert!(reports_version(&reported, "0.1.0"), "{reported}");
            // Promotion went through cargo, so its tracking records exist.
            let crates = std::fs::read_to_string(root.join(".crates.toml")).unwrap();
            assert!(crates.contains("gru 0.1.0"), "{crates}");
        }

        #[tokio::test]
        async fn symlinked_bin_dir_promotes_into_configured_root() {
            // ~/.cargo/bin -> /data/cargo-bin: the canonical exe lives under
            // /data, but cargo's records live in the configured root.
            let dir = tempfile::tempdir().unwrap();
            let real_bin = dir.path().join("data").join("cargo-bin");
            write_executable(&real_bin.join("gru"), &fake_gru("0.0.1"));
            let root = dir.path().join("root");
            std::fs::create_dir_all(&root).unwrap();
            std::os::unix::fs::symlink(&real_bin, root.join("bin")).unwrap();

            let found = cargo_roots_for_test(&root);
            let exe = real_bin.join("gru").canonicalize().unwrap();
            let InstallMethod::Cargo { root: detected } = detect_install_method(&exe, &found)
            else {
                panic!("expected a cargo install");
            };
            assert_eq!(detected, root);

            let good = fake_gru(VERSION);
            let promote = format!(
                "cat > \"$root/bin/gru\" <<'GRU'\n{good}GRU\nchmod 755 \"$root/bin/gru\"\n\
                 touch \"$root/.crates.toml\"\nexit 0"
            );
            let cargo = stub_cargo(dir.path(), &good, &promote);

            install_with_cargo(&cargo, "v9.9.9", VERSION, &exe, &detected)
                .await
                .unwrap();

            assert_eq!(std::fs::read_to_string(&exe).unwrap(), good);
            assert!(root.join(".crates.toml").exists());
            assert!(!dir.path().join("data").join(".crates.toml").exists());
        }

        #[tokio::test]
        async fn root_not_owning_exe_skips_promotion() {
            // If `root/bin/gru` isn't the running binary, promotion must not
            // touch that other install or its records.
            let dir = tempfile::tempdir().unwrap();
            let exe = old_install(dir.path());
            let other_root = dir.path().join("other");
            std::fs::create_dir_all(&other_root).unwrap();
            let good = fake_gru(VERSION);
            let cargo = stub_cargo(dir.path(), &good, "touch \"$root/promoted\"\nexit 0");

            install_with_cargo(&cargo, "v9.9.9", VERSION, &exe, &other_root)
                .await
                .unwrap();

            assert_eq!(std::fs::read_to_string(&exe).unwrap(), good);
            assert!(!other_root.join("promoted").exists());
        }

        fn cargo_roots_for_test(root: &Path) -> Vec<CargoRoot> {
            vec![CargoRoot::new(root.to_path_buf())]
        }

        #[tokio::test]
        async fn failed_promotion_falls_back_to_verified_binary() {
            let dir = tempfile::tempdir().unwrap();
            let exe = old_install(dir.path());
            let good = fake_gru(VERSION);
            let cargo = stub_cargo(dir.path(), &good, "exit 1");

            install_with_cargo(&cargo, "v9.9.9", VERSION, &exe, &dir.path().join("root"))
                .await
                .unwrap();

            assert_eq!(std::fs::read_to_string(&exe).unwrap(), good);
        }

        #[tokio::test]
        async fn wrong_version_promotion_is_replaced_by_verified_binary() {
            let dir = tempfile::tempdir().unwrap();
            let exe = old_install(dir.path());
            let good = fake_gru(VERSION);
            let bad = fake_gru("6.6.6");
            let promote = format!(
                "cat > \"$root/bin/gru\" <<'GRU'\n{bad}GRU\nchmod 755 \"$root/bin/gru\"\nexit 0"
            );
            let cargo = stub_cargo(dir.path(), &good, &promote);

            install_with_cargo(&cargo, "v9.9.9", VERSION, &exe, &dir.path().join("root"))
                .await
                .unwrap();

            assert_eq!(std::fs::read_to_string(&exe).unwrap(), good);
        }

        #[tokio::test]
        async fn wrong_version_staged_build_leaves_install_untouched() {
            let dir = tempfile::tempdir().unwrap();
            let exe = old_install(dir.path());
            let old = std::fs::read_to_string(&exe).unwrap();
            // Promotion would write a marker; it must never run.
            let cargo = stub_cargo(
                dir.path(),
                &fake_gru("6.6.6"),
                "touch \"$root/promoted\"\nexit 0",
            );

            let err = install_with_cargo(&cargo, "v9.9.9", VERSION, &exe, &dir.path().join("root"))
                .await
                .unwrap_err();

            assert!(format!("{err:#}").contains("unchanged"), "{err:#}");
            assert_eq!(std::fs::read_to_string(&exe).unwrap(), old);
            assert!(!dir.path().join("root/promoted").exists());
        }

        #[tokio::test]
        async fn permission_denied_saves_only_the_verified_binary() {
            // Root bypasses directory permissions, so the scenario can't occur.
            if unsafe { libc::geteuid() } == 0 {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let exe = old_install(dir.path());
            let old = std::fs::read_to_string(&exe).unwrap();
            let good = fake_gru(VERSION);
            let cargo = stub_cargo(dir.path(), &good, "exit 1");
            let bin_dir = exe.parent().unwrap().to_path_buf();
            std::fs::set_permissions(&bin_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

            let result =
                install_with_cargo(&cargo, "v9.9.9", VERSION, &exe, &dir.path().join("root")).await;
            std::fs::set_permissions(&bin_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            let msg = format!("{:#}", result.unwrap_err());

            assert_eq!(std::fs::read_to_string(&exe).unwrap(), old);
            let saved = PathBuf::from(
                msg.split("sudo install -m 755 '")
                    .nth(1)
                    .and_then(|rest| rest.split('\'').next())
                    .expect("sudo install command in message"),
            );
            assert_eq!(std::fs::read_to_string(&saved).unwrap(), good);
            // Only the binary is kept: no cargo build artifacts alongside it.
            let saved_dir = saved.parent().unwrap();
            let entries: Vec<_> = std::fs::read_dir(saved_dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(entries, vec![std::ffi::OsString::from("gru")]);
            let _ = std::fs::remove_dir_all(saved_dir);
        }

        #[tokio::test]
        async fn failed_staged_build_leaves_install_untouched() {
            let dir = tempfile::tempdir().unwrap();
            let exe = old_install(dir.path());
            let old = std::fs::read_to_string(&exe).unwrap();
            let cargo = dir.path().join("cargo");
            write_executable(&cargo, "#!/bin/sh\nexit 101\n");

            let err = install_with_cargo(&cargo, "v9.9.9", VERSION, &exe, &dir.path().join("root"))
                .await
                .unwrap_err();

            assert!(
                format!("{err:#}").contains("cargo install failed"),
                "{err:#}"
            );
            assert_eq!(std::fs::read_to_string(&exe).unwrap(), old);
        }
    }

    /// Exercises `install_prebuilt` against a stub `gh` serving a local release.
    #[cfg(unix)]
    mod prebuilt_install {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        const VERSION: &str = "9.9.9";

        fn fake_gru(version: &str) -> String {
            format!("#!/bin/sh\necho 'gru {version} (stub)'\n")
        }

        fn write_executable(path: &Path, contents: &str) {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// Builds release assets for `gru_contents` in `<dir>/release` (with the
        /// real checksum, or `bad_checksum` if set) and a stub `gh` that copies
        /// them into `--dir`. Returns the stub's path.
        async fn stub_release(dir: &Path, gru_contents: &str, bad_checksum: bool) -> PathBuf {
            let build = dir.join("build");
            write_executable(&build.join("gru"), gru_contents);
            let release = dir.join("release");
            std::fs::create_dir_all(&release).unwrap();
            let asset = format!("gru-{}.tar.gz", BUILD_TARGET);
            let tarball = release.join(&asset);
            let status = Command::new("tar")
                .arg("czf")
                .arg(&tarball)
                .arg("-C")
                .arg(&build)
                .arg("gru")
                .status()
                .await
                .unwrap();
            assert!(status.success());
            let hash = if bad_checksum {
                "0".repeat(64)
            } else {
                sha256_of(&tarball).await.unwrap()
            };
            std::fs::write(
                release.join(format!("{asset}.sha256")),
                format!("{hash}  {asset}\n"),
            )
            .unwrap();

            let gh = dir.join("gh");
            let script = format!(
                r#"#!/bin/sh
out=""
while [ $# -gt 0 ]; do
  case "$1" in --dir) out="$2"; shift ;; esac
  shift
done
cp {release}/* "$out"/
"#,
                release = shell_quote(&release.to_string_lossy())
            );
            write_executable(&gh, &script);
            gh
        }

        fn old_install(dir: &Path) -> PathBuf {
            let exe = dir.join("install").join("gru");
            write_executable(&exe, &fake_gru("0.0.1"));
            exe
        }

        #[tokio::test]
        async fn installs_verified_release() {
            let dir = tempfile::tempdir().unwrap();
            let exe = old_install(dir.path());
            let good = fake_gru(VERSION);
            let gh = stub_release(dir.path(), &good, false).await;

            install_prebuilt(&gh, "v9.9.9", VERSION, &exe)
                .await
                .unwrap();

            assert_eq!(std::fs::read_to_string(&exe).unwrap(), good);
            let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }

        #[tokio::test]
        async fn checksum_mismatch_leaves_install_untouched() {
            let dir = tempfile::tempdir().unwrap();
            let exe = old_install(dir.path());
            let old = std::fs::read_to_string(&exe).unwrap();
            let gh = stub_release(dir.path(), &fake_gru(VERSION), true).await;

            let err = install_prebuilt(&gh, "v9.9.9", VERSION, &exe)
                .await
                .unwrap_err();

            assert!(format!("{err:#}").contains("Checksum mismatch"), "{err:#}");
            assert_eq!(std::fs::read_to_string(&exe).unwrap(), old);
        }

        #[tokio::test]
        async fn wrong_version_binary_leaves_install_untouched() {
            let dir = tempfile::tempdir().unwrap();
            let exe = old_install(dir.path());
            let old = std::fs::read_to_string(&exe).unwrap();
            let gh = stub_release(dir.path(), &fake_gru("6.6.6"), false).await;

            let err = install_prebuilt(&gh, "v9.9.9", VERSION, &exe)
                .await
                .unwrap_err();

            assert!(format!("{err:#}").contains("unchanged"), "{err:#}");
            assert_eq!(std::fs::read_to_string(&exe).unwrap(), old);
        }

        #[tokio::test]
        async fn permission_denied_keeps_verified_binary_for_sudo() {
            // Root bypasses directory permissions, so the scenario can't occur.
            if unsafe { libc::geteuid() } == 0 {
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let exe = old_install(dir.path());
            let old = std::fs::read_to_string(&exe).unwrap();
            let good = fake_gru(VERSION);
            let gh = stub_release(dir.path(), &good, false).await;
            let install_dir = exe.parent().unwrap().to_path_buf();
            std::fs::set_permissions(&install_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

            let result = install_prebuilt(&gh, "v9.9.9", VERSION, &exe).await;
            std::fs::set_permissions(&install_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            let msg = format!("{:#}", result.unwrap_err());

            assert_eq!(std::fs::read_to_string(&exe).unwrap(), old);
            assert!(msg.contains("Permission denied"), "{msg}");
            // The message's `sudo install -m 755 '<saved>' '<exe>'` names a kept,
            // verified copy of the new binary.
            let saved = msg
                .split("sudo install -m 755 '")
                .nth(1)
                .and_then(|rest| rest.split('\'').next())
                .expect("sudo install command in message");
            assert_eq!(std::fs::read_to_string(saved).unwrap(), good);
            let _ = std::fs::remove_dir_all(Path::new(saved).parent().unwrap());
        }
    }

    #[test]
    fn detects_cargo_install() {
        let bins = roots(&["/home/u/.cargo"]);
        assert_eq!(
            detect_install_method(Path::new("/home/u/.cargo/bin/gru"), &bins),
            InstallMethod::Cargo {
                root: PathBuf::from("/home/u/.cargo")
            }
        );
    }

    fn roots(paths: &[&str]) -> Vec<CargoRoot> {
        paths
            .iter()
            .map(|p| CargoRoot::new(PathBuf::from(p)))
            .collect()
    }

    #[test]
    fn detects_prebuilt_install() {
        let bins = roots(&["/home/u/.cargo"]);
        assert_eq!(
            detect_install_method(Path::new("/usr/local/bin/gru"), &bins),
            InstallMethod::Prebuilt
        );
        assert_eq!(
            detect_install_method(Path::new("/usr/local/bin/gru"), &[]),
            InstallMethod::Prebuilt
        );
    }

    #[test]
    fn nested_dir_under_cargo_bin_is_not_cargo() {
        let bins = roots(&["/home/u/.cargo"]);
        assert_eq!(
            detect_install_method(Path::new("/home/u/.cargo/bin/sub/gru"), &bins),
            InstallMethod::Prebuilt
        );
    }

    #[test]
    fn parses_sha256_file() {
        let hash = "a".repeat(64);
        assert_eq!(
            parse_sha256_file(&format!("{}  gru-x86_64-unknown-linux-gnu.tar.gz\n", hash)),
            Some(hash.clone())
        );
        assert_eq!(parse_sha256_file(&hash), Some(hash));
    }

    #[test]
    fn parses_escaped_sha256_line() {
        // GNU sha256sum output for a file name containing a backslash.
        let hash = "b".repeat(64);
        assert_eq!(
            parse_sha256_file(&format!("\\{hash}  dir\\\\name/gru.tar.gz\n")),
            Some(hash)
        );
    }

    #[tokio::test]
    async fn sha256_of_handles_backslashes_in_path() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("tmp\\dir");
        std::fs::create_dir_all(&sub).unwrap();
        let file = sub.join("asset.tar.gz");
        std::fs::write(&file, b"abc").unwrap();
        // Well-known SHA-256 of "abc".
        assert_eq!(
            sha256_of(&file).await.unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn rejects_malformed_sha256_file() {
        assert_eq!(parse_sha256_file(""), None);
        assert_eq!(parse_sha256_file("deadbeef  file"), None);
        assert_eq!(
            parse_sha256_file(&format!("{}  file", "z".repeat(64))),
            None
        );
    }

    #[test]
    fn replace_binary_swaps_contents() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("gru");
        let new_bin = dir.path().join("new-gru");
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(&new_bin, b"new").unwrap();

        replace_binary(&new_bin, &exe).unwrap();

        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".gru-upgrade-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn build_target_is_set() {
        assert!(!BUILD_TARGET.is_empty());
        assert_ne!(BUILD_TARGET, "unknown");
    }

    #[test]
    fn detects_local_build() {
        for exe in [
            "/src/gru/target/debug/gru",
            "/src/gru/target/release/gru",
            "/src/gru/target/aarch64-apple-darwin/release/gru",
        ] {
            assert_eq!(
                detect_install_method(Path::new(exe), &[]),
                InstallMethod::LocalBuild,
                "{exe}"
            );
        }
    }

    #[test]
    fn decide_actions() {
        assert_eq!(decide("0.2.0", "0.1.0", false).unwrap(), Action::Upgrade);
        assert_eq!(decide("0.2.0", "0.1.0", true).unwrap(), Action::Upgrade);
        assert_eq!(decide("0.1.0", "0.1.0", false).unwrap(), Action::UpToDate);
        assert_eq!(decide("0.1.0", "0.1.0", true).unwrap(), Action::Reinstall);
        assert_eq!(
            decide("0.1.0", "0.2.0", true).unwrap(),
            Action::AheadOfRelease
        );
    }

    #[test]
    fn decide_uses_semver_prerelease_precedence() {
        // Final release supersedes its pre-release.
        assert_eq!(
            decide("1.0.0", "1.0.0-rc.1", false).unwrap(),
            Action::Upgrade
        );
        assert_eq!(
            decide("1.0.0-rc.2", "1.0.0-rc.1", false).unwrap(),
            Action::Upgrade
        );
        // `--force` must not downgrade a release to its own pre-release.
        assert_eq!(
            decide("1.0.0-rc.1", "1.0.0", true).unwrap(),
            Action::AheadOfRelease
        );
        assert_eq!(
            decide("1.0.0-rc.1", "1.0.0-rc.1", true).unwrap(),
            Action::Reinstall
        );
    }

    #[test]
    fn semver_precedence_matches_spec_example() {
        // Example ordering from semver.org §11.
        let ordered = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ];
        for pair in ordered.windows(2) {
            let (a, b) = (
                SemVer::parse(pair[0]).unwrap(),
                SemVer::parse(pair[1]).unwrap(),
            );
            assert!(a < b, "{} < {}", pair[0], pair[1]);
        }
        assert_eq!(
            SemVer::parse("1.0.0+build.5").unwrap(),
            SemVer::parse("1.0.0").unwrap()
        );
        assert!(SemVer::parse("1.0.0-").is_none());
        assert!(SemVer::parse("1.0.0.0").is_none());
    }

    #[test]
    fn target_named_parent_of_bin_is_not_local_build() {
        assert_eq!(
            detect_install_method(Path::new("/opt/target/bin/gru"), &[]),
            InstallMethod::Prebuilt
        );
    }

    #[test]
    fn detects_cargo_install_in_any_cargo_bin_dir() {
        // e.g. CARGO_INSTALL_ROOT=/opt/tools set after installing to ~/.cargo/bin.
        let bins = roots(&["/opt/tools", "/home/u/.cargo"]);
        assert_eq!(
            detect_install_method(Path::new("/home/u/.cargo/bin/gru"), &bins),
            InstallMethod::Cargo {
                root: PathBuf::from("/home/u/.cargo")
            }
        );
        assert_eq!(
            detect_install_method(Path::new("/opt/tools/bin/gru"), &bins),
            InstallMethod::Cargo {
                root: PathBuf::from("/opt/tools")
            }
        );
    }

    #[test]
    fn semver_rejects_invalid_strings() {
        for v in [
            "1.0.0+",
            "1.0.0+build..1",
            "1.0.0+bad_meta",
            "1.0.0-rc_1",
            "1.0.0-01",
            "1.0.0-rc..1",
            "01.0.0",
            "1.00.0",
            "1.0.0-",
            "1.0.0.0",
            "1.0",
            "",
        ] {
            assert!(SemVer::parse(v).is_none(), "{v} should be rejected");
        }
        for v in [
            "0.0.0",
            "1.0.0-0",
            "1.0.0-0a",
            "1.0.0-x-y.1",
            "1.0.0+001",
            "1.0.0-rc.1+build.5",
        ] {
            assert!(SemVer::parse(v).is_some(), "{v} should be accepted");
        }
    }

    #[test]
    fn shell_quote_handles_spaces_and_quotes() {
        assert_eq!(shell_quote("/opt/Gru Tools/gru"), "'/opt/Gru Tools/gru'");
        assert_eq!(shell_quote("/tmp/it's"), r"'/tmp/it'\''s'");
    }

    #[cfg(unix)]
    #[test]
    fn replace_binary_sets_executable_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("gru");
        let new_bin = dir.path().join("new-gru");
        std::fs::write(&exe, b"old").unwrap();
        std::fs::write(&new_bin, b"new").unwrap();
        replace_binary(&new_bin, &exe).unwrap();
        let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    #[test]
    fn prebuilt_targets_match_release_workflow() {
        let workflow = include_str!("../../.github/workflows/release.yml");
        let mut workflow_targets: Vec<&str> = workflow
            .lines()
            .filter_map(|l| l.trim().strip_prefix("- target:"))
            .map(str::trim)
            .collect();
        workflow_targets.sort_unstable();
        let mut ours = PREBUILT_TARGETS.to_vec();
        ours.sort_unstable();
        assert_eq!(
            workflow_targets, ours,
            "PREBUILT_TARGETS must match the target matrix in .github/workflows/release.yml"
        );
    }

    #[test]
    fn decide_errors_on_unparseable_versions() {
        assert!(decide("1.0", "0.1.0", false).is_err());
        assert!(decide("0.1.0", "nightly", false).is_err());
    }

    #[test]
    fn reports_version_matches() {
        assert!(reports_version("gru 0.2.0 (abc1234)\n", "0.2.0"));
        assert!(!reports_version("gru 0.1.0 (abc1234)\n", "0.2.0"));
        assert!(!reports_version("", "0.2.0"));
        // Build metadata in the tag is ignored.
        assert!(reports_version("gru 1.0.0 (abc1234)\n", "1.0.0+build.1"));
        assert!(!reports_version("gru 1.0.0-rc.1 (abc1234)\n", "1.0.0"));
    }
}
