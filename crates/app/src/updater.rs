use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_GITHUB_REPO: &str = "nnocte/quasar";

pub fn github_repo() -> String {
    std::env::var("QUASAR_UPDATE_REPO")
        .ok()
        .map(|s| s.trim().trim_matches('/').to_string())
        .filter(|s| s.contains('/'))
        .unwrap_or_else(|| DEFAULT_GITHUB_REPO.to_string())
}

pub fn github_repo_url() -> String {
    format!("https://github.com/{}", github_repo())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub download_url: String,
    pub api_url: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub html_url: String,
    pub notes: String,
    pub asset: Option<ReleaseAsset>,
    pub sha256_asset: Option<ReleaseAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(Box<ReleaseInfo>),
    Downloading {
        version: String,
        downloaded: u64,
        total: Option<u64>,
    },
    Installing {
        version: String,
    },
    Error(String),
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let without_build = stripped.split('+').next().unwrap_or(stripped);
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) => (c, Some(p.to_string())),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer {
        major,
        minor,
        patch,
        pre,
    })
}

pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let (Some(cur), Some(cand)) = (parse_semver(current), parse_semver(candidate)) else {
        return false;
    };
    let cur_tuple = (cur.major, cur.minor, cur.patch);
    let cand_tuple = (cand.major, cand.minor, cand.patch);
    if cand_tuple != cur_tuple {
        return cand_tuple > cur_tuple;
    }
    match (&cur.pre, &cand.pre) {
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (Some(a), Some(b)) => b > a,
        (None, None) => false,
    }
}

fn current_arch() -> &'static str {
    std::env::consts::ARCH
}

fn is_checksum_file(name_lc: &str) -> bool {
    name_lc.ends_with(".sha256")
        || name_lc.ends_with(".sha256sum")
        || name_lc.contains("sha256sums")
        || name_lc.contains("checksums")
}

pub fn select_macos_asset(assets: &[ReleaseAsset], arch: &str) -> Option<ReleaseAsset> {
    let want_arm = arch == "aarch64" || arch == "arm64";
    let mut best: Option<(i32, &ReleaseAsset)> = None;

    for asset in assets {
        let lc = asset.name.to_ascii_lowercase();
        if is_checksum_file(&lc) || lc.ends_with(".sig") || lc.ends_with(".asc") || lc.ends_with(".dmg") {
            continue;
        }
        let is_zip = lc.ends_with(".zip");
        let is_targz = lc.ends_with(".tar.gz") || lc.ends_with(".tgz");
        if !is_zip && !is_targz {
            continue;
        }
        let mentions_other_os = lc.contains("linux") || lc.contains("windows") || lc.contains("win64") || lc.contains(".exe");
        if mentions_other_os {
            continue;
        }
        let has_arm = lc.contains("arm64") || lc.contains("aarch64") || lc.contains("apple-silicon");
        let has_x64 = lc.contains("x86_64") || lc.contains("x64") || lc.contains("amd64") || lc.contains("intel");
        let has_universal = lc.contains("universal");
        if want_arm && has_x64 && !has_universal && !has_arm {
            continue;
        }
        if !want_arm && has_arm && !has_universal && !has_x64 {
            continue;
        }

        let mut score = 0;
        if is_zip {
            score += 40;
        } else {
            score += 20;
        }
        if lc.contains("macos") || lc.contains("darwin") || lc.contains("apple") || lc.contains("osx") {
            score += 30;
        }
        if (want_arm && has_arm) || (!want_arm && has_x64) {
            score += 25;
        } else if has_universal {
            score += 18;
        }
        if lc.contains("quasar") {
            score += 10;
        }

        if best.map(|(s, _)| score > s).unwrap_or(true) {
            best = Some((score, asset));
        }
    }
    best.map(|(_, a)| a.clone())
}

pub fn select_checksum_asset(assets: &[ReleaseAsset], target_asset_name: &str) -> Option<ReleaseAsset> {
    let exact = format!("{}.sha256", target_asset_name.to_ascii_lowercase());
    assets
        .iter()
        .find(|a| a.name.to_ascii_lowercase() == exact)
        .or_else(|| {
            assets
                .iter()
                .find(|a| is_checksum_file(&a.name.to_ascii_lowercase()))
        })
        .cloned()
}

pub fn parse_sha256_for_file(text: &str, filename: &str) -> Option<String> {
    let target_lc = filename.to_ascii_lowercase();
    let mut single_hash: Option<String> = None;
    let mut non_empty_lines = 0usize;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        non_empty_lines += 1;
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let is_hex64 = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit());
        if !is_hex64 {
            continue;
        }
        if let Some(rest) = parts.next() {
            let clean = rest.trim_start_matches('*');
            let base = Path::new(clean)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(clean);
            if base.to_ascii_lowercase() == target_lc {
                return Some(hash.to_ascii_lowercase());
            }
        } else {
            single_hash = Some(hash.to_ascii_lowercase());
        }
    }
    if non_empty_lines == 1 {
        single_hash
    } else {
        None
    }
}

fn github_token() -> Option<String> {
    std::env::var("QUASAR_GITHUB_TOKEN")
        .or_else(|_| std::env::var("GITHUB_TOKEN"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn build_http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    let mut headers = reqwest::header::HeaderMap::new();
    let ua = format!("Quasar/{CURRENT_VERSION}");
    if let Ok(v) = reqwest::header::HeaderValue::from_str(&ua) {
        headers.insert(reqwest::header::USER_AGENT, v);
    }
    headers.insert(
        "X-GitHub-Api-Version",
        reqwest::header::HeaderValue::from_static("2022-11-28"),
    );
    reqwest::Client::builder()
        .default_headers(headers)
        .timeout(timeout)
        .build()
        .map_err(|e| format!("HTTP client init failed: {e}"))
}

pub async fn check_for_updates() -> Result<Option<ReleaseInfo>, String> {
    let repo = github_repo();
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let http = build_http_client(Duration::from_secs(15))?;
    let mut req = http
        .get(&url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json");
    if let Some(tok) = github_token() {
        req = req.bearer_auth(tok);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| format!("Could not reach GitHub: {e}"))?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err("No published GitHub releases found yet.".to_string());
    }
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err("GitHub API rate limit reached. Try again shortly.".to_string());
    }
    if !status.is_success() {
        return Err(format!("GitHub returned HTTP {}", status.as_u16()));
    }

    let gh: GhRelease = resp
        .json()
        .await
        .map_err(|e| format!("Invalid GitHub release payload: {e}"))?;

    if !is_newer_version(CURRENT_VERSION, &gh.tag_name) {
        return Ok(None);
    }

    let assets: Vec<ReleaseAsset> = gh
        .assets
        .into_iter()
        .map(|a| ReleaseAsset {
            name: a.name,
            download_url: a.browser_download_url,
            api_url: a.url,
            size: a.size,
        })
        .collect();
    let chosen = select_macos_asset(&assets, current_arch());
    let sha256_asset = chosen
        .as_ref()
        .and_then(|a| select_checksum_asset(&assets, &a.name));
    let clean_ver = gh
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();

    Ok(Some(ReleaseInfo {
        version: clean_ver,
        tag_name: gh.tag_name,
        html_url: gh.html_url,
        notes: gh.body.unwrap_or_default(),
        asset: chosen,
        sha256_asset,
    }))
}

pub fn find_current_app_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let canon = std::fs::canonicalize(&exe).unwrap_or(exe);
    let macos_dir = canon.parent()?;
    if macos_dir.file_name().and_then(|s| s.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|s| s.to_str()) != Some("Contents") {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    if app_dir.extension().and_then(|s| s.to_str()) == Some("app") {
        Some(app_dir.to_path_buf())
    } else {
        None
    }
}

fn ensure_parent_writable(target_app: &Path) -> Result<(), String> {
    let parent = target_app
        .parent()
        .ok_or_else(|| "Invalid application bundle path.".to_string())?;
    let probe = parent.join(format!(".quasar-update-probe-{}", std::process::id()));
    std::fs::write(&probe, b"ok").map_err(|_| {
        format!(
            "Cannot write to {}. Move Quasar.app to /Applications and retry.",
            parent.display()
        )
    })?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

fn find_extracted_app_bundle(dir: &Path, depth: usize) -> Option<PathBuf> {
    if depth > 2 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name.starts_with("__MACOSX") || name.starts_with('.') {
                continue;
            }
            if p.extension().and_then(|s| s.to_str()) == Some("app") {
                return Some(p);
            }
            subdirs.push(p);
        }
    }
    for sub in subdirs {
        if let Some(found) = find_extracted_app_bundle(&sub, depth + 1) {
            return Some(found);
        }
    }
    None
}

fn verify_app_bundle_valid(app: &Path) -> Result<(), String> {
    let plist = app.join("Contents/Info.plist");
    let macos = app.join("Contents/MacOS");
    if !plist.is_file() || !macos.is_dir() {
        return Err("Downloaded archive does not contain a valid macOS .app bundle.".into());
    }
    let has_bin = std::fs::read_dir(&macos)
        .map_err(|e| format!("Could not inspect bundle executables: {e}"))?
        .flatten()
        .any(|e| e.path().is_file());
    if !has_bin {
        return Err("Downloaded .app bundle is missing its executable.".into());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn verify_sha256_file(archive: &Path, expected_hex: &str) -> Result<(), String> {
    let out = std::process::Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .arg(archive)
        .output()
        .map_err(|e| format!("Failed to run shasum: {e}"))?;
    if !out.status.success() {
        return Err("SHA-256 verification tool failed.".into());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let actual = stdout
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if actual != expected_hex.to_ascii_lowercase() {
        return Err(format!(
            "SHA-256 checksum mismatch (expected {}, got {}).",
            &expected_hex[..expected_hex.len().min(12)],
            &actual[..actual.len().min(12)]
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn verify_sha256_file(_archive: &Path, _expected_hex: &str) -> Result<(), String> {
    Ok(())
}

pub async fn download_and_stage_update<F>(release: &ReleaseInfo, mut on_progress: F) -> Result<(), String>
where
    F: FnMut(u64, Option<u64>) + Send,
{
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (release, &mut on_progress);
        return Err("Automatic bundle relaunch is only supported on macOS.".into());
    }

    #[cfg(target_os = "macos")]
    {
        use std::io::Write;
        use std::os::unix::process::CommandExt;

        let asset = release
            .asset
            .as_ref()
            .ok_or_else(|| "No compatible macOS archive found on this GitHub release.".to_string())?;
        let target_app = find_current_app_bundle()
            .ok_or_else(|| "Self-update requires launching Quasar from Quasar.app.".to_string())?;
        ensure_parent_writable(&target_app)?;

        let staging_root = std::env::temp_dir().join(format!("quasar-update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&staging_root);
        std::fs::create_dir_all(&staging_root)
            .map_err(|e| format!("Could not create update staging directory: {e}"))?;

        let archive_path = staging_root.join(&asset.name);
        let extract_dir = staging_root.join("extracted");
        std::fs::create_dir_all(&extract_dir)
            .map_err(|e| format!("Could not create extract directory: {e}"))?;

        let http = build_http_client(Duration::from_secs(300))?;
        let token = github_token();

        // WHY: private repo assets require the GitHub API URL with octet-stream Accept when using a token.
        let mut req = if token.is_some() && !asset.api_url.is_empty() {
            http.get(&asset.api_url)
                .header(reqwest::header::ACCEPT, "application/octet-stream")
        } else {
            http.get(&asset.download_url)
        };
        if let Some(ref tok) = token {
            req = req.bearer_auth(tok);
        }

        let mut resp = req
            .send()
            .await
            .map_err(|e| format!("Update download failed: {e}"))?;
        if !resp.status().is_success() {
            let _ = std::fs::remove_dir_all(&staging_root);
            return Err(format!("Download returned HTTP {}", resp.status().as_u16()));
        }

        let total = resp.content_length().or(if asset.size > 0 { Some(asset.size) } else { None });
        let mut file = std::fs::File::create(&archive_path)
            .map_err(|e| format!("Could not write archive: {e}"))?;
        let mut downloaded: u64 = 0;
        let mut last_reported: u64 = 0;
        on_progress(0, total);

        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("Download interrupted: {e}"))?
        {
            file.write_all(&chunk)
                .map_err(|e| format!("Disk write error: {e}"))?;
            downloaded = downloaded.saturating_add(chunk.len() as u64);
            if downloaded.saturating_sub(last_reported) >= 128 * 1024 || total == Some(downloaded) {
                last_reported = downloaded;
                on_progress(downloaded, total);
            }
        }
        file.flush().map_err(|e| format!("Disk flush error: {e}"))?;
        drop(file);
        on_progress(downloaded, total);

        if let Some(sha_asset) = &release.sha256_asset {
            let mut sreq = if token.is_some() && !sha_asset.api_url.is_empty() {
                http.get(&sha_asset.api_url)
                    .header(reqwest::header::ACCEPT, "application/octet-stream")
            } else {
                http.get(&sha_asset.download_url)
            };
            if let Some(ref tok) = token {
                sreq = sreq.bearer_auth(tok);
            }
            if let Ok(sresp) = sreq.send().await {
                if sresp.status().is_success() {
                    if let Ok(text) = sresp.text().await {
                        if let Some(expected) = parse_sha256_for_file(&text, &asset.name) {
                            let ap = archive_path.clone();
                            let ver_res = tokio::task::spawn_blocking(move || verify_sha256_file(&ap, &expected))
                                .await
                                .map_err(|e| format!("Checksum task failed: {e}"))?;
                            if let Err(err) = ver_res {
                                let _ = std::fs::remove_dir_all(&staging_root);
                                return Err(err);
                            }
                        }
                    }
                }
            }
        }

        let archive_lc = asset.name.to_ascii_lowercase();
        let ap_clone = archive_path.clone();
        let ex_clone = extract_dir.clone();
        let extract_res = tokio::task::spawn_blocking(move || -> Result<PathBuf, String> {
            let status = if archive_lc.ends_with(".zip") {
                std::process::Command::new("/usr/bin/ditto")
                    .args(["-xk"])
                    .arg(&ap_clone)
                    .arg(&ex_clone)
                    .status()
                    .map_err(|e| format!("Failed to run ditto: {e}"))?
            } else {
                std::process::Command::new("/usr/bin/tar")
                    .args(["-xzf"])
                    .arg(&ap_clone)
                    .arg("-C")
                    .arg(&ex_clone)
                    .status()
                    .map_err(|e| format!("Failed to run tar: {e}"))?
            };
            if !status.success() {
                return Err("Failed to extract update archive.".into());
            }
            let staged_app = find_extracted_app_bundle(&ex_clone, 0)
                .ok_or_else(|| "No .app bundle found inside update archive.".to_string())?;
            verify_app_bundle_valid(&staged_app)?;
            let _ = std::process::Command::new("/usr/bin/xattr")
                .args(["-dr", "com.apple.quarantine"])
                .arg(&staged_app)
                .status();
            Ok(staged_app)
        })
        .await
        .map_err(|e| format!("Extraction task failed: {e}"))?;

        let staged_app = match extract_res {
            Ok(p) => p,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staging_root);
                return Err(e);
            }
        };

        // WHY: wait for current PID exit so instance.lock and AWDL are released before atomic swap & relaunch.
        let script = r#"
PID="$1"
TARGET="$2"
STAGED="$3"
STAGING="$4"
BACKUP="${TARGET}.old-update"

i=0
while kill -0 "$PID" 2>/dev/null; do
    sleep 0.1
    i=$((i + 1))
    if [ "$i" -ge 150 ]; then
        break
    fi
done

rm -rf "$BACKUP"
if ! mv "$TARGET" "$BACKUP"; then
    rm -rf "$STAGING"
    exit 1
fi

if mv "$STAGED" "$TARGET"; then
    rm -rf "$BACKUP"
    /usr/bin/open -n "$TARGET"
else
    mv "$BACKUP" "$TARGET"
fi
rm -rf "$STAGING"
"#;

        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(script)
            .arg("quasar-updater")
            .arg(std::process::id().to_string())
            .arg(&target_app)
            .arg(&staged_app)
            .arg(&staging_root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        cmd.spawn()
            .map_err(|e| format!("Failed to launch update helper: {e}"))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_tags_and_prereleases() {
        assert!(is_newer_version("0.2.0", "v0.2.1"));
        assert!(is_newer_version("0.2.0", "0.3.0"));
        assert!(is_newer_version("0.2.0", "1.0.0"));
        assert!(is_newer_version("0.2.0-beta.1", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "v0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("0.2.0", "0.2.0-rc.1"));
        assert!(!is_newer_version("0.2.0", "not-a-version"));
    }

    #[test]
    fn asset_selection_picks_matching_arch_zip_and_checksum() {
        let assets = vec![
            ReleaseAsset {
                name: "Quasar-0.3.0-macos-x86_64.zip".into(),
                download_url: "https://example.invalid/x64.zip".into(),
                api_url: String::new(),
                size: 100,
            },
            ReleaseAsset {
                name: "Quasar-0.3.0-macos-arm64.tar.gz".into(),
                download_url: "https://example.invalid/arm.tgz".into(),
                api_url: String::new(),
                size: 100,
            },
            ReleaseAsset {
                name: "Quasar-0.3.0-macos-arm64.zip".into(),
                download_url: "https://example.invalid/arm.zip".into(),
                api_url: String::new(),
                size: 100,
            },
            ReleaseAsset {
                name: "Quasar-0.3.0-macos-arm64.zip.sha256".into(),
                download_url: "https://example.invalid/arm.zip.sha256".into(),
                api_url: String::new(),
                size: 64,
            },
        ];

        let arm = select_macos_asset(&assets, "aarch64").expect("arm64 asset");
        assert_eq!(arm.name, "Quasar-0.3.0-macos-arm64.zip");
        let sha = select_checksum_asset(&assets, &arm.name).expect("sha256 asset");
        assert_eq!(sha.name, "Quasar-0.3.0-macos-arm64.zip.sha256");

        let x64 = select_macos_asset(&assets, "x86_64").expect("x64 asset");
        assert_eq!(x64.name, "Quasar-0.3.0-macos-x86_64.zip");
    }

    #[test]
    fn sha256_parser_extracts_matching_entry_or_single_hash() {
        let h1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let h2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let multi = format!("{h1}  Quasar-0.3.0-macos-x86_64.zip\n{h2}  *Quasar-0.3.0-macos-arm64.zip\n");
        assert_eq!(
            parse_sha256_for_file(&multi, "Quasar-0.3.0-macos-arm64.zip").as_deref(),
            Some(h2)
        );
        assert_eq!(parse_sha256_for_file(h1, "anything.zip").as_deref(), Some(h1));
        assert!(parse_sha256_for_file("not-a-hash", "anything.zip").is_none());
    }
}
