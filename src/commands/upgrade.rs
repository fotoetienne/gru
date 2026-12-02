//! `gru upgrade`: install the latest GitHub release of Gru.
//!
//! Two install methods are supported, chosen from where the running binary lives:
//! - **Cargo**: the binary is under `$CARGO_HOME/bin` (installed from source via
//!   `cargo install`). Rebuilds with `cargo install --git <repo> --tag <tag>`.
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

use crate::github::gh_cli_command;
use crate::version_check::{
    fetch_latest_release_tag, parse_version, strip_v, CURRENT_VERSION, RELEASE_REPO,
};

/// Target triple this binary was built for (set in build.rs).
const BUILD_TARGET: &str = env!("GRU_BUILD_TARGET");

/// Targets published as prebuilt release assets (must match release.yml).
const PREBUILT_TARGETS: &[&str] = &[
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-gnu",
];

/// How long `gru upgrade` waits for the GitHub API (longer than the startup check).
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq)]
enum InstallMethod {
    Cargo,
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
    let l = parse_version(latest)
        .with_context(|| format!("Cannot parse latest release version '{}'", latest))?;
    let c = parse_version(current)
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
/// - `check`: only report whether an upgrade is available.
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
            return Ok(0);
        }
        Action::Upgrade | Action::Reinstall => {}
    }

    let exe = std::env::current_exe()
        .context("Failed to locate the running gru binary")?
        .canonicalize()
        .context("Failed to resolve the path of the running gru binary")?;

    println!(
        "Installing gru v{} (current: v{})...",
        latest, CURRENT_VERSION
    );
    match detect_install_method(&exe, cargo_bin_dir().as_deref()) {
        InstallMethod::LocalBuild => bail!(
            "{} looks like a local cargo build. Update your checkout and rebuild instead:\n  \
             git pull && cargo install --path .",
            exe.display()
        ),
        InstallMethod::Cargo => install_with_cargo(&tag).await?,
        InstallMethod::Prebuilt => {
            if !PREBUILT_TARGETS.contains(&BUILD_TARGET) {
                bail!(
                    "No prebuilt release is published for target '{}'.\n\
                     Upgrade from source instead:\n  \
                     cargo install --git https://github.com/{} --tag {} --locked --force",
                    BUILD_TARGET,
                    RELEASE_REPO,
                    tag
                );
            }
            install_prebuilt(&tag, latest, &exe).await?;
        }
    }

    if action == Action::Reinstall {
        println!("✓ Reinstalled gru v{}", latest);
    } else {
        println!("✓ Upgraded gru v{} → v{}", CURRENT_VERSION, latest);
    }
    Ok(0)
}

/// Directory `cargo install` writes binaries to: `$CARGO_INSTALL_ROOT/bin`,
/// else `$CARGO_HOME/bin` (default `~/.cargo/bin`). Canonicalized when it exists.
fn cargo_bin_dir() -> Option<PathBuf> {
    let root = std::env::var_os("CARGO_INSTALL_ROOT")
        .or_else(|| std::env::var_os("CARGO_HOME"))
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".cargo")))?;
    let bin = root.join("bin");
    Some(bin.canonicalize().unwrap_or(bin))
}

/// Binaries in cargo's bin dir were installed by `cargo install`; binaries
/// under a `target/` directory are local builds; everything else is prebuilt.
fn detect_install_method(exe: &Path, cargo_bin: Option<&Path>) -> InstallMethod {
    if cargo_bin.is_some_and(|bin| exe.parent() == Some(bin)) {
        return InstallMethod::Cargo;
    }
    let in_target_dir = exe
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

async fn install_with_cargo(tag: &str) -> Result<()> {
    let repo_url = format!("https://github.com/{}", RELEASE_REPO);
    // Inherit stdio so the user sees cargo's build progress.
    let status = Command::new("cargo")
        .args([
            "install", "--git", &repo_url, "--tag", tag, "--locked", "--force", "gru",
        ])
        .status()
        .await
        .context("Failed to run `cargo` (is the Rust toolchain installed?)")?;

    if !status.success() {
        bail!(
            "cargo install failed ({}). Your existing gru installation is unchanged.",
            status
        );
    }
    Ok(())
}

async fn install_prebuilt(tag: &str, version: &str, exe: &Path) -> Result<()> {
    let asset = format!("gru-{}.tar.gz", BUILD_TARGET);
    let checksum_asset = format!("{}.sha256", asset);

    let tmp = tempfile::tempdir().context("Failed to create a temporary directory")?;
    let tmp_path = tmp.path();

    let output = gh_cli_command("github.com")
        .args(["release", "download", tag, "--repo", RELEASE_REPO])
        .args(["--pattern", &asset, "--pattern", &checksum_asset])
        .arg("--dir")
        .arg(tmp_path)
        .output()
        .await
        .context("Failed to run `gh` (is the GitHub CLI installed?)")?;
    if !output.status.success() {
        bail!(
            "Failed to download {} from release {}: {}",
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
            "Checksum mismatch for {} (expected {}, got {}). Aborting upgrade.",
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

    // Sanity check: make sure the new binary actually runs on this machine.
    let output = Command::new(&new_bin)
        .arg("--version")
        .output()
        .await
        .context("Failed to execute the downloaded gru binary")?;
    if !output.status.success() {
        bail!("The downloaded gru binary failed to run `--version`. Aborting upgrade.");
    }
    let reported = String::from_utf8_lossy(&output.stdout);
    if !reports_version(&reported, version) {
        bail!(
            "The downloaded binary reports '{}', expected v{}. Aborting upgrade.",
            reported.trim(),
            version
        );
    }

    if let Err(e) = replace_binary(&new_bin, exe) {
        if e.kind() != std::io::ErrorKind::PermissionDenied {
            return Err(e).with_context(|| format!("Failed to replace {}", exe.display()));
        }
        // Keep the verified binary around so the user can finish with sudo.
        // (Re-running `gru upgrade` under sudo usually lacks `gh` auth.)
        let kept = tmp.keep();
        bail!(
            "Permission denied replacing {exe}. Your existing gru installation is unchanged.\n\
             The verified v{version} binary was saved to {new}. To finish, run:\n  \
             sudo install -m 755 {new} {exe}",
            exe = exe.display(),
            new = kept.join("gru").display(),
        );
    }
    Ok(())
}

/// Checks `gru --version` output (`gru 0.2.0 (abc1234)`) names `version`.
fn reports_version(output: &str, version: &str) -> bool {
    output.split_whitespace().nth(1) == Some(version)
}

/// Atomically replaces `exe` with `new_bin`: copy into the same directory as
/// `exe` (so the rename stays on one filesystem), then rename over it.
fn replace_binary(new_bin: &Path, exe: &Path) -> std::io::Result<()> {
    let dir = exe.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "binary has no parent dir")
    })?;
    let staged = dir.join(format!(".gru-upgrade-{}", std::process::id()));

    let result = (|| {
        std::fs::copy(new_bin, &staged)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&staged, exe)
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    result
}

/// Extracts the hex digest from `sha256sum`/`shasum` output (`<hash>  <file>`).
fn parse_sha256_file(text: &str) -> Option<String> {
    let hash = text.split_whitespace().next()?;
    (hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit())).then(|| hash.to_string())
}

/// Computes the SHA-256 of `path` using `sha256sum`, falling back to `shasum -a 256`.
async fn sha256_of(path: &Path) -> Result<String> {
    let attempts: [(&str, &[&str]); 2] = [("sha256sum", &[]), ("shasum", &["-a", "256"])];
    for (program, args) in attempts {
        let Ok(output) = Command::new(program).args(args).arg(path).output().await else {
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

    #[test]
    fn detects_cargo_install() {
        let bin = Path::new("/home/u/.cargo/bin");
        assert_eq!(
            detect_install_method(Path::new("/home/u/.cargo/bin/gru"), Some(bin)),
            InstallMethod::Cargo
        );
    }

    #[test]
    fn detects_prebuilt_install() {
        let bin = Path::new("/home/u/.cargo/bin");
        assert_eq!(
            detect_install_method(Path::new("/usr/local/bin/gru"), Some(bin)),
            InstallMethod::Prebuilt
        );
        assert_eq!(
            detect_install_method(Path::new("/usr/local/bin/gru"), None),
            InstallMethod::Prebuilt
        );
    }

    #[test]
    fn nested_dir_under_cargo_bin_is_not_cargo() {
        let bin = Path::new("/home/u/.cargo/bin");
        assert_eq!(
            detect_install_method(Path::new("/home/u/.cargo/bin/sub/gru"), Some(bin)),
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
                detect_install_method(Path::new(exe), None),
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
    fn decide_errors_on_unparseable_versions() {
        assert!(decide("1.0", "0.1.0", false).is_err());
        assert!(decide("0.1.0", "nightly", false).is_err());
    }

    #[test]
    fn reports_version_matches() {
        assert!(reports_version("gru 0.2.0 (abc1234)\n", "0.2.0"));
        assert!(!reports_version("gru 0.1.0 (abc1234)\n", "0.2.0"));
        assert!(!reports_version("", "0.2.0"));
    }
}
