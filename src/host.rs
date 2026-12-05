//! Host process identity shared by every engine consumer.
//!
//! The engine stamps a version into persisted state (index metadata, the
//! `last_indexed_version` marker, server registrations, dirty sentinels) and
//! derives the update channel (stable or beta) from it. Before the extraction
//! these values came from the CLI's own `CARGO_PKG_VERSION`; the host now
//! reports its version once at startup with [`set_version`].
//!
//! `tokensave-core` has its own version ([`CORE_VERSION`]), independent of
//! the `tokensave` CLI. Persisted state is read by the CLI, whose reindex
//! policy ([`bump_kind`]) compares CLI versions, so a host that never calls
//! [`set_version`] (for example library tests or embedders) stamps
//! [`DEFAULT_HOST_VERSION`], the CLI release whose state format this engine
//! writes, never the core's own version.
use std::path::PathBuf;
use std::sync::OnceLock;

/// Version of this `tokensave-core` build.
pub const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Version stamped into persisted state when the host never calls
/// [`set_version`]: the `tokensave` CLI release whose persisted-state format
/// this engine writes. Update it when the engine is synchronized with a newer
/// CLI release.
pub const DEFAULT_HOST_VERSION: &str = "7.18.1";

/// Environment variable holding the home directory on Unix.
const HOME_ENV: &str = "HOME";
/// Environment variable holding the home directory on Windows.
const USERPROFILE_ENV: &str = "USERPROFILE";

static HOST_VERSION: OnceLock<&'static str> = OnceLock::new();

/// Records the version of the host application (the `tokensave` binary or a
/// plugin that ships in lockstep with it).
///
/// Returns `false` when a different version was already recorded; the first
/// value wins so persisted state never mixes versions within one process.
pub fn set_version(version: &'static str) -> bool {
    HOST_VERSION.set(version).is_ok() || HOST_VERSION.get() == Some(&version)
}

/// Version stamped into persisted state: the host version when set, otherwise
/// [`DEFAULT_HOST_VERSION`].
pub fn version() -> &'static str {
    HOST_VERSION.get().copied().unwrap_or(DEFAULT_HOST_VERSION)
}

/// Returns true if the running build is a beta/prerelease version.
pub fn is_beta() -> bool {
    version().contains('-')
}

/// Home directory: `HOME`, then `USERPROFILE`, then the platform default.
/// Empty values are ignored so a blank `HOME` falls through.
pub fn home_dir() -> Option<PathBuf> {
    [HOME_ENV, USERPROFILE_ENV]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
}

/// Parses a version string into `(major, minor, patch, pre-release)`.
///
/// Handles optional pre-release suffixes (e.g. `"2.5.0-beta.1"`) by splitting
/// on the first `-`. Returns `None` when the base version is malformed.
pub fn parse_version(v: &str) -> Option<(u64, u64, u64, Option<&str>)> {
    let (base, pre) = match v.split_once('-') {
        Some((b, p)) => (b, Some(p)),
        None => (v, None),
    };
    let mut parts = base.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch, pre))
}

/// Classification of an upgrade between two tokensave versions.
///
/// The variant drives the automatic maintenance tokensave performs on upgrade:
///
/// - [`BumpKind::Patch`] (`x.y.Z`): bug fixes only — no reinstall, no reindex.
/// - [`BumpKind::Minor`] (`x.Y.0`): new MCPs/tools — global agent reinstall, no reindex.
/// - [`BumpKind::Major`] (`X.0.0`): DB/schema changes — global reinstall **and** a
///   per-project forced reindex (`sync -f` equivalent).
/// - [`BumpKind::None`]: equal versions, downgrades, or cross-channel transitions —
///   no action beyond advancing the recorded version marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BumpKind {
    /// No actionable change (equal, downgrade, or cross-channel).
    None,
    /// Patch bump (`x.y.Z`): bug fixes only.
    Patch,
    /// Minor bump (`x.Y.0`): new MCPs/tools, warrants a global reinstall.
    Minor,
    /// Major bump (`X.0.0`): DB changes, warrants reinstall + forced reindex.
    Major,
}

/// Classifies the upgrade from `old` to `new` as patch, minor, major, or none.
///
/// Uses the same semver rules and channel handling as [`is_newer_version`]:
/// beta and stable are separate channels and never cross. A `new` version that
/// is not strictly newer than `old` (equal or a downgrade) yields
/// [`BumpKind::None`]. An empty or unparseable `old` version is treated as a
/// [`BumpKind::Major`] bump so pre-versioned projects backfill on first use.
///
/// # Examples
///
/// ```
/// use tokensave_core::host::{bump_kind, BumpKind};
/// assert_eq!(bump_kind("6.4.4", "7.0.0"), BumpKind::Major);
/// assert_eq!(bump_kind("6.4.4", "6.5.0"), BumpKind::Minor);
/// assert_eq!(bump_kind("6.4.4", "6.4.5"), BumpKind::Patch);
/// assert_eq!(bump_kind("6.4.4", "6.4.4"), BumpKind::None);
/// ```
pub fn bump_kind(old: &str, new: &str) -> BumpKind {
    // Empty/unparseable old version: treat as needing a full refresh, but only
    // when `new` itself parses and is on the same (stable-vs-stable) channel.
    let Some((nm, nn, np, npre)) = parse_version(new) else {
        return BumpKind::None;
    };
    let Some((om, on, op, opre)) = parse_version(old) else {
        // Cross-channel "old" can't be reasoned about; only backfill when the
        // running version is on the same channel kind we'd otherwise expect.
        return if npre.is_none() {
            BumpKind::Major
        } else {
            BumpKind::None
        };
    };

    // Beta and stable are separate channels — never cross them.
    if opre.is_some() != npre.is_some() {
        return BumpKind::None;
    }

    if !is_newer_version(old, new) {
        return BumpKind::None;
    }

    if nm != om {
        BumpKind::Major
    } else if nn != on {
        BumpKind::Minor
    } else if np != op {
        BumpKind::Patch
    } else {
        // Same base version, strictly-newer pre-release tag within the same
        // channel: classify by base (patch level), matching the channel rules.
        BumpKind::Patch
    }
}

/// Returns true if `latest` is strictly newer than `current` using semver comparison.
/// Handles pre-release suffixes (e.g. "2.5.0-beta.1") by stripping them for the
/// base version comparison, then comparing pre-release tags by semver
/// precedence (`rc.2 < rc.10`).
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let parse = parse_version;

    match (parse(current), parse(latest)) {
        (Some((cm, cn, cp, cpre)), Some((lm, ln, lp, lpre))) => {
            // Beta and stable are separate channels — never suggest cross-channel updates.
            if cpre.is_some() != lpre.is_some() {
                return false;
            }
            let c_base = (cm, cn, cp);
            let l_base = (lm, ln, lp);
            if l_base != c_base {
                return l_base > c_base;
            }
            // Same base version, same channel
            match (cpre, lpre) {
                (Some(a), Some(b)) => compare_prerelease(b, a) == std::cmp::Ordering::Greater,
                _ => false,
            }
        }
        _ => false,
    }
}

/// Compares two prerelease strings by semver precedence (§11.4): fields are
/// compared left to right, numerically when both are numeric; numeric fields
/// rank below alphanumeric ones, and a shorter prefix ranks first.
pub fn compare_prerelease(lhs: &str, rhs: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let numeric = |field: &str| {
        (!field.is_empty() && field.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| field.parse::<u128>().ok())
            .flatten()
    };
    let mut lhs_fields = lhs.split('.');
    let mut rhs_fields = rhs.split('.');
    loop {
        let (lhs_field, rhs_field) = match (lhs_fields.next(), rhs_fields.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(lhs_field), Some(rhs_field)) => (lhs_field, rhs_field),
        };
        let order = match (numeric(lhs_field), numeric(rhs_field)) {
            (Some(lhs_number), Some(rhs_number)) => lhs_number.cmp(&rhs_number),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => lhs_field.cmp(rhs_field),
        };
        if order != Ordering::Equal {
            return order;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prerelease_ordering_uses_semver_precedence() {
        assert!(is_newer_version("8.0.0-rc.2", "8.0.0-rc.10"));
        assert!(!is_newer_version("8.0.0-rc.10", "8.0.0-rc.2"));
        assert!(is_newer_version("8.0.0-alpha.9", "8.0.0-beta.1"));
        assert!(is_newer_version("8.0.0-rc.1", "8.0.0-rc.1.1"));
        assert_eq!(bump_kind("8.0.0-rc.2", "8.0.0-rc.10"), BumpKind::Patch);
    }

    #[test]
    fn default_host_version_is_a_stable_cli_release() {
        let parsed = parse_version(DEFAULT_HOST_VERSION);
        assert!(
            matches!(parsed, Some((major, _, _, None)) if major > 0),
            "DEFAULT_HOST_VERSION must be a stable CLI release, got {DEFAULT_HOST_VERSION}"
        );
    }

    #[test]
    fn core_version_is_not_stamped_by_default() {
        assert_ne!(DEFAULT_HOST_VERSION, CORE_VERSION);
    }
}
