//! Free space on the disk that holds `~/.gru`. While it is below
//! `daemon.min_free_disk_gb`, `gru lab` starts no Minions.
//!
//! `gru status` measures the space itself instead of reading a state file,
//! which might not get written when the disk is full.

use anyhow::{Context, Result};

use crate::workspace::Workspace;

const BYTES_PER_GB: u64 = 1024 * 1024 * 1024;

/// The disk has less free space than the configured minimum.
#[derive(Debug, PartialEq)]
pub(crate) struct Shortage {
    free_bytes: u64,
    min_gb: u64,
}

impl std::fmt::Display for Shortage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Rounded down, so it never shows as much as the minimum.
        let tenths = u128::from(self.free_bytes) * 10 / u128::from(BYTES_PER_GB);
        write!(
            f,
            "{}.{} GB free on the disk with ~/.gru, minimum {} GB",
            tenths / 10,
            tenths % 10,
            self.min_gb
        )
    }
}

fn compare(free_bytes: u64, min_gb: u64) -> Option<Shortage> {
    (free_bytes < min_gb.saturating_mul(BYTES_PER_GB)).then_some(Shortage { free_bytes, min_gb })
}

/// Checks the free space against `min_gb`; 0 turns the check off.
pub(crate) fn shortage(min_gb: u64) -> Result<Option<Shortage>> {
    if min_gb == 0 {
        return Ok(None);
    }
    let workspace = Workspace::global().context("Failed to open the Gru workspace")?;
    let root = workspace.root();
    let free_bytes = available_space(root)
        .with_context(|| format!("Failed to read the free space of {}", root.display()))?;
    Ok(compare(free_bytes, min_gb))
}

fn available_space(path: &std::path::Path) -> std::io::Result<u64> {
    // Lets a test change the free space while the Lab works.
    #[cfg(test)]
    if let Some(file) = std::env::var_os("GRU_TEST_FREE_BYTES") {
        let bytes = std::fs::read_to_string(file)?;
        return bytes
            .trim()
            .parse()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e));
    }
    fs2::available_space(path)
}

/// Whether space is short, or can't be measured: that isn't a reason to start
/// something on a disk that may be full.
pub(crate) fn is_low(min_gb: u64) -> bool {
    !matches!(shortage(min_gb), Ok(None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compare() {
        assert_eq!(compare(10 * BYTES_PER_GB, 10), None);
        let short = compare(10 * BYTES_PER_GB - 1, 10).unwrap();
        assert_eq!(
            short.to_string(),
            "9.9 GB free on the disk with ~/.gru, minimum 10 GB"
        );
        assert!(compare(0, 1).is_some());
        assert!(compare(u64::MAX - 1, u64::MAX).is_some(), "no overflow");
    }

    #[test]
    fn test_shortage() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = crate::workspace::set_test_workspace(tmp.path().to_path_buf()).unwrap();
        assert_eq!(shortage(0).unwrap(), None);
        assert!(shortage(u64::MAX).unwrap().is_some());
        assert!(is_low(u64::MAX));
    }
}
