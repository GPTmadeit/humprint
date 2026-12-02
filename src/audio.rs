//! Decoding any audio or video file to mono 1 kHz samples with ffmpeg.

use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::{Command, Stdio};

pub fn ffmpeg_available() -> bool {
    Command::new("ffmpeg").arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// Mono f32 samples at `crate::enf::SAMPLE_RATE`. Multi-channel audio is mixed down.
pub fn decode(path: &Path) -> Result<Vec<f32>> {
    if !path.exists() {
        bail!("{} doesn't exist", path.display());
    }
    if !ffmpeg_available() {
        bail!("ffmpeg is needed to read recordings; install it (e.g. `sudo pacman -S ffmpeg`, `brew install ffmpeg`, `winget install ffmpeg`)");
    }
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-vn", "-ac", "1", "-ar", &crate::enf::SAMPLE_RATE.to_string(), "-f", "f32le", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("running ffmpeg")?;
    if !out.status.success() {
        bail!("ffmpeg couldn't read {}: {}", path.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    let samples: Vec<f32> = out.stdout.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
    if samples.is_empty() {
        bail!("{} has no audio track", path.display());
    }
    Ok(samples)
}

/// Best-effort recording start time from container metadata (creation_time), for comparison only.
pub fn metadata_creation_time(path: &Path) -> Option<String> {
    let out = Command::new("ffprobe").args(["-v", "error", "-show_entries", "format_tags=creation_time", "-of", "default=nw=1:nk=1"]).arg(path).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}
