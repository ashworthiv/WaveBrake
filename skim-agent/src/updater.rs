//! Lightweight self-updater — checks GitHub Releases for a newer WaveBrake,
//! downloads it, and swaps it into `/Applications` in place.
//!
//! Deliberately NOT Sparkle: Sparkle requires Developer ID signing + notarization
//! to work cleanly (its library-validation / hardened-runtime checks reject an
//! ad-hoc-signed host app). This app is ad-hoc signed for now, so instead we
//! shell out to `curl`/`ditto` (both always present on macOS — no new crate
//! dependencies, consistent with this workspace's minimal-dependency stance) and
//! do the version-check + download + swap ourselves.
//!
//! Honest limitation: this checks the downloaded bundle's identifier as a sanity
//! check, not a cryptographic signature (unlike Sparkle's EdDSA-signed appcast).
//! TLS to github.com prevents ordinary MITM; a compromised release asset on
//! GitHub itself would not be caught. Fine for a test-stage app; revisit if/when
//! this ships broadly with a Developer ID.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

/// The GitHub repo that hosts release builds (binaries only — not the source).
const RELEASES_REPO: &str = "ashworthiv/WaveBrake-releases";

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub version: String,
    pub download_url: String,
}

/// Compare two `X.Y.Z` version strings numerically (not lexically, so "0.10.0"
/// correctly beats "0.9.0"). Malformed/missing components are treated as 0.
fn version_gt(a: &str, b: &str) -> bool {
    let parts = |s: &str| -> Vec<u64> {
        s.trim_start_matches('v')
            .split('.')
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    let (pa, pb) = (parts(a), parts(b));
    for i in 0..pa.len().max(pb.len()) {
        let (x, y) = (pa.get(i).copied().unwrap_or(0), pb.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

/// Pull a `"key":"value"` string field out of a small, trusted JSON blob (our
/// own repo's release API response). Not a general JSON parser — deliberately
/// simple to avoid a serde dependency for two fields. Tolerant of the
/// `"key": "value"` spacing GitHub's API actually uses (pretty-printed, space
/// after the colon) as well as the compact `"key":"value"` form.
fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":");
    let after_key = &json[json.find(&pat)? + pat.len()..];
    let quote = after_key.find('"')?;
    // Only whitespace may sit between the colon and the opening quote.
    if !after_key[..quote].trim().is_empty() {
        return None;
    }
    let rest = &after_key[quote + 1..];
    let end = rest.find('"')?;
    Some(rest[..end].replace("\\/", "/"))
}

/// Synchronous network check — call from a background thread. `curl` is always
/// present on macOS, so this needs no new crate dependency. Returns `None` on
/// any failure (offline, rate-limited, no releases yet) — a failed check is
/// silent, never an error dialog.
pub(crate) fn fetch_latest() -> Option<UpdateInfo> {
    let url = format!("https://api.github.com/repos/{RELEASES_REPO}/releases/latest");
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", "6", &url])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let body = String::from_utf8_lossy(&out.stdout);
    let tag = extract_json_string(&body, "tag_name")?;
    // Find the .zip asset's download URL (skip the .dmg, if both are attached).
    // Split on the key + colon only (not the opening quote — GitHub's API
    // pretty-prints with a space after the colon, e.g. `"key": "value"`), then
    // find the first `"..."` in each chunk.
    let download_url = body
        .split("\"browser_download_url\":")
        .skip(1)
        .find_map(|chunk| {
            let start = chunk.find('"')? + 1;
            let rest = &chunk[start..];
            let end = rest.find('"')?;
            let url = rest[..end].replace("\\/", "/");
            url.ends_with(".zip").then_some(url)
        })?;
    Some(UpdateInfo {
        version: tag.trim_start_matches('v').to_string(),
        download_url,
    })
}

/// Check for an update in the background; `on_result` fires on... actually
/// called back via the returned receiver (poll it from the main-thread timer,
/// same pattern as `Player::poll_decode`). `None` on the channel means no
/// update is available (or the check failed) — never surfaced as an error.
pub fn check_in_background(current_version: String) -> mpsc::Receiver<Option<UpdateInfo>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = fetch_latest().filter(|u| version_gt(&u.version, &current_version));
        let _ = tx.send(result);
    });
    rx
}

/// Single-quote `s` for embedding in the `/bin/sh -c` script below, escaping any
/// embedded single quotes (audio filenames can legitimately contain them, e.g.
/// "Charlie's Beat.mp3") via the standard `'...'\''...'` POSIX trick.
fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Download `download_url`'s zip, verify it's really WaveBrake, then swap it
/// into `/Applications` and relaunch. Runs the swap via a detached shell script
/// (started before this process exits) since a running app can't safely replace
/// its own bundle out from under itself. `resume_path`, if given, is the file
/// that was loaded when the update started — passed through so the relaunched
/// instance reopens the SAME track (which also resumes its remembered
/// position/volume/speed, via the existing per-recent-track memory).
pub fn download_and_install(info: &UpdateInfo, resume_path: Option<&Path>) -> Result<(), String> {
    let tmp = std::env::temp_dir().join(format!("wavebrake-update-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let zip_path = tmp.join("WaveBrake.zip");

    let status = Command::new("curl")
        .args(["-fsSL", "--max-time", "60", "-o"])
        .arg(&zip_path)
        .arg(&info.download_url)
        .status()
        .map_err(|e| format!("download failed: {e}"))?;
    if !status.success() {
        return Err("download failed (curl exited non-zero)".into());
    }

    let extract_dir = tmp.join("extracted");
    let status = Command::new("ditto")
        .args(["-x", "-k"])
        .arg(&zip_path)
        .arg(&extract_dir)
        .status()
        .map_err(|e| format!("unzip failed: {e}"))?;
    if !status.success() {
        return Err("unzip failed (ditto exited non-zero)".into());
    }

    let new_app = extract_dir.join("WaveBrake.app");
    if !is_wavebrake_bundle(&new_app) {
        return Err("downloaded bundle failed sanity check (not WaveBrake)".into());
    }

    let dest = PathBuf::from("/Applications/WaveBrake.app");
    let running = std::env::current_exe()
        .ok()
        .and_then(|p| p.ancestors().nth(3).map(|a| a.to_path_buf())) // .app/Contents/MacOS/bin -> .app
        .unwrap_or(dest.clone());

    // A detached shell script: wait for THIS process to exit, then swap the
    // bundle and relaunch. Spawned before we quit; survives our exit because
    // it's a separate process, not a child we wait on. `--args --just-updated
    // <version>` forwards a flag through `open` so the relaunched instance
    // knows to announce itself — otherwise the new process starts with no file
    // loaded, its window stays hidden (by design — see build_panel), and the
    // whole update looks like the app just quit and vanished. `--resume <path>`
    // (when there was something playing) reopens the same track.
    let pid = std::process::id();
    let mut open_args = format!("--just-updated {}", info.version);
    if let Some(p) = resume_path {
        open_args.push_str(&format!(" --resume {}", shq(&p.to_string_lossy())));
    }
    let script = format!(
        "while kill -0 {pid} 2>/dev/null; do sleep 0.2; done; \
         rm -rf {dest}; \
         mv {new} {dest}; \
         open {dest} --args {open_args}",
        dest = shq(&dest.to_string_lossy()),
        new = shq(&new_app.to_string_lossy()),
    );
    Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .spawn()
        .map_err(|e| format!("couldn't start the updater helper: {e}"))?;

    let _ = running; // the swap always targets /Applications/WaveBrake.app
    Ok(())
}

/// Cheap sanity check on a downloaded bundle: right name, right bundle
/// identifier. NOT a cryptographic signature check (see module docs).
fn is_wavebrake_bundle(app: &Path) -> bool {
    let plist = app.join("Contents/Info.plist");
    let Ok(bytes) = std::fs::read(&plist) else {
        return false;
    };
    let s = String::from_utf8_lossy(&bytes);
    s.contains("com.wavebrake.agent")
}
