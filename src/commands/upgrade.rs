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
use std::path::{Path, PathBuf};
use tokio::process::Command;

use crate::github::gh_cli_command;
use crate::version_check::{
    fetch_latest_release_tag, is_newer, strip_v, CURRENT_VERSION, RELEASE_REPO,
};

/// Target triple this binary was built for (set in build.rs).
const BUILD_TARGET: &str = env!("GRU_BUILD_TARGET");

/// Targets published as prebuilt release assets (must match release.yml).
const PREBUILT_TARGETS: &[&str] = &[
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-gnu",
];

#[derive(Debug, PartialEq, Eq)]
enum InstallMethod {
    Cargo,
    Prebuilt,
}

/// Handles `gru upgrade`.
///
/// - `check`: only report whether an upgrade is available.
/// - `force`: reinstall even if already on the latest version.
pub(crate) async fn handle_upgrade(check: bool, force: bool) -> Result<i32> {
    let tag = fetch_latest_release_tag()
        .await
        .context("Could not determine the latest Gru release")?;
    let latest = strip_v(&tag);

    if !is_newer(latest, CURRENT_VERSION) && !force {
        println!("gru is already up to date (v{})", CURRENT_VERSION);
        return Ok(0);
    }

    if check {
        if is_newer(latest, CURRENT_VERSION) {
            println!(
                "gru v{} available (current: v{}) — run `gru upgrade` to update",
                latest, CURRENT_VERSION
            );
        } else {
            println!("gru is already up to date (v{})", CURRENT_VERSION);
        }
        return Ok(0);
    }

    let exe = std::env::current_exe()
        .context("Failed to locate the running gru binary")?
        .canonicalize()
        .context("Failed to resolve the path of the running gru binary")?;

    let method = detect_install_method(&exe, cargo_bin_dir().as_deref());
    match method {
        InstallMethod::Cargo => {
            println!(
                "Upgrading gru v{} → v{} via cargo install...",
                CURRENT_VERSION, latest
            );
            install_with_cargo(&tag).await?;
        }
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
            println!(
                "Upgrading gru v{} → v{} ({})...",
                CURRENT_VERSION, latest, BUILD_TARGET
            );
            install_prebuilt(&tag, &exe).await?;
        }
    }

    println!("✓ Upgraded gru v{} → v{}", CURRENT_VERSION, latest);
    Ok(0)
}

/// Returns `$CARGO_HOME/bin` (default `~/.cargo/bin`), canonicalized when it exists.
fn cargo_bin_dir() -> Option<PathBuf> {
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".cargo")))?;
    let bin = home.join("bin");
    Some(bin.canonicalize().unwrap_or(bin))
}

/// Binaries living in cargo's bin dir were installed by `cargo install`.
fn detect_install_method(exe: &Path, cargo_bin: Option<&Path>) -> InstallMethod {
    match cargo_bin {
        Some(bin) if exe.parent() == Some(bin) => InstallMethod::Cargo,
        _ => InstallMethod::Prebuilt,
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

async fn install_prebuilt(tag: &str, exe: &Path) -> Result<()> {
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

    replace_binary(&new_bin, exe)
}

/// Atomically replaces `exe` with `new_bin`: copy into the same directory as
/// `exe` (so the rename stays on one filesystem), then rename over it.
fn replace_binary(new_bin: &Path, exe: &Path) -> Result<()> {
    let dir = exe
        .parent()
        .with_context(|| format!("{} has no parent directory", exe.display()))?;
    let staged = dir.join(format!(".gru-upgrade-{}", std::process::id()));

    let result = (|| -> std::io::Result<()> {
        std::fs::copy(new_bin, &staged)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&staged, exe)
    })();

    if let Err(e) = result {
        let _ = std::fs::remove_file(&staged);
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            bail!(
                "Permission denied replacing {}. Re-run with sudo (`sudo gru upgrade`) \
                 or reinstall manually. Your existing gru installation is unchanged.",
                exe.display()
            );
        }
        return Err(e).with_context(|| format!("Failed to replace {}", exe.display()));
    }
    Ok(())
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
    bail!("Could not compute SHA-256 checksum: neither `sha256sum` nor `shasum` is available")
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
    }
}
