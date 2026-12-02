//! `humprint update`: replaces this binary with the latest GitHub release for this platform.
//! The download is checked against the SHA256SUMS.txt published with the release.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const REPO: &str = "GPTmadeit/humprint";
const MAX_BINARY: u64 = 128 * 1024 * 1024;

pub fn target_triple() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-gnu"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

pub fn asset_name() -> Option<String> {
    let triple = target_triple()?;
    Some(if cfg!(windows) { format!("humprint-{triple}.exe") } else { format!("humprint-{triple}") })
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

pub struct Available {
    pub version: String,
    binary_url: String,
    sums_url: String,
    asset: String,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(300)))
        .user_agent(concat!("humprint/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (semver::Version::parse(candidate.trim_start_matches('v')), semver::Version::parse(current.trim_start_matches('v'))) {
        (Ok(a), Ok(b)) => a > b,
        _ => false,
    }
}

fn pick(release: Release, asset: &str, current: &str) -> Option<Available> {
    if release.draft || release.prerelease || !is_newer(&release.tag_name, current) {
        return None;
    }
    let url_of = |name: &str| release.assets.iter().find(|a| a.name == name).map(|a| a.browser_download_url.clone());
    Some(Available { version: release.tag_name.trim_start_matches('v').to_string(), binary_url: url_of(asset)?, sums_url: url_of("SHA256SUMS.txt")?, asset: asset.to_string() })
}

/// The latest release, if it's newer than this binary and has a build for this platform.
pub fn check() -> Result<Option<Available>> {
    let Some(asset) = asset_name() else { return Ok(None) };
    let release: Release = agent()
        .get(format!("https://api.github.com/repos/{REPO}/releases/latest"))
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| anyhow::anyhow!("{e}"))
        .context("GitHub releases")?
        .body_mut()
        .read_json()?;
    Ok(pick(release, &asset, env!("CARGO_PKG_VERSION")))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Accepts the usual `sha256sum` format, with or without the binary-mode asterisk.
pub fn sums_match(sums: &str, asset: &str, data: &[u8]) -> bool {
    let want = hex(&Sha256::digest(data));
    sums.lines().any(|l| {
        let mut it = l.split_whitespace();
        it.next() == Some(want.as_str()) && it.next().map(|n| n.trim_start_matches('*')) == Some(asset)
    })
}

/// Downloads, verifies and swaps in the new binary.
pub fn install(update: &Available) -> Result<()> {
    let http = agent();
    let sums = http.get(&update.sums_url).call().map_err(|e| anyhow::anyhow!("{e}"))?.body_mut().read_to_string()?;
    let binary = http.get(&update.binary_url).call().map_err(|e| anyhow::anyhow!("{e}"))?.body_mut().with_config().limit(MAX_BINARY).read_to_vec()?;
    if !sums_match(&sums, &update.asset, &binary) {
        bail!("checksum mismatch: refusing to install");
    }
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("executable has no directory")?;
    let mut tmp = tempfile::Builder::new().prefix(".humprint-update").tempfile_in(dir).with_context(|| format!("can't write to {}", dir.display()))?;
    std::io::Write::write_all(&mut tmp, &binary)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755))?;
    }
    self_replace::self_replace(tmp.path()).context("replacing the binary")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, draft: bool, prerelease: bool, names: &[&str]) -> Release {
        Release { tag_name: tag.into(), draft, prerelease, assets: names.iter().map(|n| Asset { name: n.to_string(), browser_download_url: format!("https://x/{n}") }).collect() }
    }

    const NAME: &str = "humprint-x86_64-unknown-linux-gnu";

    #[test]
    fn version_comparison_follows_semver() {
        assert!(is_newer("v0.2.0", "0.1.9"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("garbage", "0.1.0"));
    }

    #[test]
    fn only_a_newer_published_release_with_both_files_is_offered() {
        let both = [NAME, "SHA256SUMS.txt"];
        assert_eq!(pick(release("v0.2.0", false, false, &both), NAME, "0.1.0").unwrap().version, "0.2.0");
        assert!(pick(release("v0.1.0", false, false, &both), NAME, "0.1.0").is_none());
        assert!(pick(release("v0.2.0", true, false, &both), NAME, "0.1.0").is_none());
        assert!(pick(release("v0.2.0", false, true, &both), NAME, "0.1.0").is_none());
        assert!(pick(release("v0.2.0", false, false, &[NAME]), NAME, "0.1.0").is_none());
    }

    #[test]
    fn a_tampered_download_fails_the_checksum() {
        let data = b"the real binary";
        let good = format!("{}  {NAME}\n", hex(&Sha256::digest(data)));
        assert!(sums_match(&good, NAME, data));
        assert!(!sums_match(&good, NAME, b"something else"));
        assert!(sums_match(&format!("{} *{NAME}\n", hex(&Sha256::digest(data))), NAME, data));
        assert!(!sums_match(&format!("{}  other\n", hex(&Sha256::digest(data))), NAME, data));
    }
}
