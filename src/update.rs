//! `atom update`: compare the running binary with the latest GitHub release and
//! install it in place.
//!
//! Releases come from the same GitHub repository, asset names and `SHA256SUMS`
//! manifest that `install.sh` and `install.ps1` use, and the downloaded binary
//! must report the new version before it replaces the running one.

use crate::Res;
use ring::digest::{SHA256, digest};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

const CURRENT: &str = env!("CARGO_PKG_VERSION");
const API: &str = "https://api.github.com/repos/riz3y0/atom/releases/latest";
const ASSETS: &str = "https://github.com/riz3y0/atom/releases/download";

pub fn run() -> Res<()> {
    let latest = latest_tag()?;
    println!("current: {CURRENT}");
    println!("latest:  {latest}");
    if !is_newer(&latest, CURRENT)? {
        println!("atom is already up to date");
        return Ok(());
    }
    let asset = asset()?;
    println!("downloading {asset} ({latest})");

    let exe = std::env::current_exe().map_err(|e| format!("cannot locate the running binary: {e}"))?;
    let exe = fs::canonicalize(&exe).unwrap_or(exe);
    let tmp = exe.with_file_name(format!(".atom-update-{}", std::process::id()));
    let _guard = Guard(tmp.clone());

    download(&format!("{ASSETS}/{latest}/{asset}"), &tmp)?;
    let sums = fetch(&format!("{ASSETS}/{latest}/SHA256SUMS"))?;
    verify(&tmp, &sums, asset)?;
    check_runs(&tmp, &latest)?;
    swap(&tmp, &exe)?;
    println!("atom {CURRENT} -> {} installed at {}", tag_version(&latest), exe.display());
    Ok(())
}

/// The published tag for the newest release, e.g. `v0.2.5`.
fn latest_tag() -> Res<String> {
    let body = fetch(API)?;
    let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| format!("unreadable GitHub response: {e}"))?;
    v["tag_name"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "GitHub response has no tag_name".to_string())
}

fn fetch(url: &str) -> Res<String> {
    let resp = http()
        .get(url)
        .set("accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(60))
        .call()
        .map_err(|e| format!("cannot reach {url}: {e}"))?;
    if resp.status() != 200 {
        return Err(format!("{url} returned HTTP {}", resp.status()));
    }
    resp.into_string().map_err(|e| format!("cannot read {url}: {e}"))
}

fn download(url: &str, dest: &Path) -> Res<()> {
    let resp = http()
        .get(url)
        .timeout(Duration::from_secs(600))
        .call()
        .map_err(|e| format!("cannot download {url}: {e}"))?;
    if resp.status() != 200 {
        return Err(format!("{url} returned HTTP {}", resp.status()));
    }
    let mut reader = resp.into_reader();
    let mut out = fs::File::create(dest).map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
    std::io::copy(&mut reader, &mut out).map_err(|e| format!("cannot download {url}: {e}"))?;
    Ok(())
}

fn verify(path: &Path, sums: &str, asset: &str) -> Res<()> {
    let bytes = fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let want = expected_digest(sums, asset).ok_or_else(|| format!("SHA256SUMS has no entry for {asset}"))?;
    let got = sha256_hex(&bytes);
    if got != want {
        return Err(format!("checksum mismatch for {asset}: expected {want}, got {got}"));
    }
    println!("verified sha256 {got}");
    Ok(())
}

/// The downloaded binary refuses to run if it doesn't report the release we asked for.
fn check_runs(path: &Path, tag: &str) -> Res<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("cannot make {} executable: {e}", path.display()))?;
    }
    let out = std::process::Command::new(path)
        .arg("--version")
        .output()
        .map_err(|e| format!("the new binary does not run here: {e}"))?;
    let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let want = format!("atom {}", tag_version(tag));
    if !out.status.success() || got != want {
        return Err(format!("the new binary reported `{got}`, expected `{want}`"));
    }
    Ok(())
}

/// Atomically move the downloaded binary over the running one. Windows can't
/// replace a running executable, but it can rename it out of the way first.
fn swap(tmp: &Path, exe: &Path) -> Res<()> {
    #[cfg(windows)]
    {
        // Old copies still running elsewhere can't be deleted, so each update
        // parks the running binary under its own name and sweeps what it can.
        if let (Some(dir), Some(stem)) = (exe.parent(), exe.file_stem().and_then(|s| s.to_str())) {
            let prefix = format!("{stem}.old");
            for e in fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.file_name().to_str().is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".exe")) {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        let old = exe.with_extension(format!("old-{}-{}.exe", std::process::id(), crate::config::now_ms()));
        fs::rename(exe, &old).map_err(|e| format!("cannot replace {}: {e}", exe.display()))?;
        if let Err(e) = fs::rename(tmp, exe) {
            let _ = fs::rename(&old, exe);
            return Err(format!("cannot replace {}: {e}", exe.display()));
        }
        let _ = fs::remove_file(&old);
    }
    #[cfg(not(windows))]
    fs::rename(tmp, exe).map_err(|e| format!("cannot replace {}: {e}", exe.display()))?;
    Ok(())
}

fn http() -> &'static crate::http::Client {
    static A: OnceLock<crate::http::Client> = OnceLock::new();
    A.get_or_init(|| {
        crate::http::Client::new(
            ureq::Agent::config_builder()
                .proxy(None)
                .http_status_as_error(false)
                .timeout_connect(Some(Duration::from_secs(15)))
                .timeout_global(Some(Duration::from_secs(600)))
                .user_agent(concat!("atom/", env!("CARGO_PKG_VERSION")))
                .max_redirects(5)
                .build(),
        )
    })
}

/// Deletes the partial download however the update ends.
struct Guard(PathBuf);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn asset() -> Res<&'static str> {
    asset_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// The release asset `install.sh` and `install.ps1` pick for a platform. Linux
/// builds are static musl; Android (Termux) has its own, because static musl
/// can't resolve DNS there. A 32-bit ARM build is ARMv7 hard-float; on older
/// cores `check_runs` rejects it before anything is replaced.
fn asset_for(os: &str, arch: &str) -> Res<&'static str> {
    Ok(match (os, arch) {
        ("linux", "x86_64") => "atom-linux-x86_64",
        ("linux", "aarch64") => "atom-linux-arm64",
        ("linux", "arm") => "atom-linux-armv7",
        ("linux", "riscv64") => "atom-linux-riscv64",
        ("android", "aarch64") => "atom-android-arm64",
        ("macos", "aarch64") => "atom-macos-arm64",
        ("macos", "x86_64") => "atom-macos-x86_64",
        ("windows", "x86_64") => "atom-windows-x86_64.exe",
        ("windows", "aarch64") => "atom-windows-arm64.exe",
        ("freebsd", "x86_64") => "atom-freebsd-x86_64",
        (os, arch) => {
            return Err(format!(
                "no prebuilt atom for {os}-{arch}; build from source with cargo install --locked --path ."
            ));
        }
    })
}

fn tag_version(tag: &str) -> &str {
    tag.trim().trim_start_matches(['v', 'V'])
}

/// `-1` when `tag` is older than `current`, `1` when newer, `0` when equal.
/// A pre-release sorts below the matching release (`v1.0.0-rc1` never replaces
/// `1.0.0`); two pre-releases of one version compare by their labels.
fn compare(tag: &str, current: &str) -> Res<i8> {
    let a = parse_version(tag).ok_or_else(|| format!("cannot parse version `{tag}`"))?;
    let b = parse_version(current).ok_or_else(|| format!("cannot parse version `{current}`"))?;
    let pre = match (&a.3, &b.3) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(x), Some(y)) => x.cmp(y),
    };
    let ord = a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)).then(pre);
    Ok(match ord {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    })
}

fn is_newer(tag: &str, current: &str) -> Res<bool> {
    Ok(compare(tag, current)? > 0)
}

/// Numeric version plus the pre-release label: `None` for a final release.
fn parse_version(raw: &str) -> Option<(u64, u64, u64, Option<String>)> {
    let s = tag_version(raw);
    let (core, pre) = match s.split_once('-') {
        Some((core, pre)) => (core, Some(pre.to_string())),
        None => (s, None),
    };
    let core = core.split('+').next()?;
    let mut parts = core.split('.');
    let mut nums = [0u64; 3];
    let mut n = 0;
    for part in &mut parts {
        if n == 3 {
            return None;
        }
        nums[n] = part.parse().ok()?;
        n += 1;
    }
    (n > 0).then_some((nums[0], nums[1], nums[2], pre))
}

fn sha256_hex(bytes: &[u8]) -> String {
    digest(&SHA256, bytes).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn expected_digest(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut it = line.split_whitespace();
        let hash = it.next()?;
        let name = it.next()?;
        (name.strip_prefix('*').unwrap_or(name) == asset && hash.len() == 64).then(|| hash.to_ascii_lowercase())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(is_newer("v0.2.10", "0.2.9").unwrap());
        assert!(is_newer("v1.0.0", "0.99.99").unwrap());
        assert!(!is_newer("v0.2.4", "0.2.4").unwrap());
        assert!(!is_newer("v0.2.3", "0.2.4").unwrap());
        assert!(compare("v0.2.4", "0.2.4").unwrap() == 0);
    }

    #[test]
    fn pre_releases_sort_below_their_release() {
        assert!(!is_newer("v1.0.0-rc1", "1.0.0").unwrap());
        assert!(is_newer("v1.0.0", "1.0.0-rc1").unwrap());
        assert!(is_newer("v1.0.0-rc2", "1.0.0-rc1").unwrap());
    }

    #[test]
    fn parses_tags_and_rejects_junk() {
        assert_eq!(parse_version("v0.2.4"), Some((0, 2, 4, None)));
        assert_eq!(parse_version("0.2.4"), Some((0, 2, 4, None)));
        assert_eq!(parse_version("v10.20.30"), Some((10, 20, 30, None)));
        assert_eq!(parse_version("1.2"), Some((1, 2, 0, None)));
        assert_eq!(parse_version("v1.0.0-rc1"), Some((1, 0, 0, Some("rc1".into()))));
        assert_eq!(parse_version("latest"), None);
        assert_eq!(parse_version("v1.2.3.4"), None);
        assert!(is_newer("nightly", "0.2.4").is_err());
    }

    #[test]
    fn picks_the_asset_digest_out_of_sha256sums() {
        let sums = "aaaabbbbccccddddaaaabbbbccccddddaaaabbbbccccddddaaaabbbbccccdddd  atom-linux-x86_64\n\
                    eeeeffff00001111eeeeffff00001111eeeeffff00001111eeeeffff00001111 *atom-macos-arm64\n";
        assert_eq!(
            expected_digest(sums, "atom-linux-x86_64").as_deref(),
            Some("aaaabbbbccccddddaaaabbbbccccddddaaaabbbbccccddddaaaabbbbccccdddd")
        );
        assert_eq!(
            expected_digest(sums, "atom-macos-arm64").as_deref(),
            Some("eeeeffff00001111eeeeffff00001111eeeeffff00001111eeeeffff00001111")
        );
        assert_eq!(expected_digest(sums, "atom-windows-x86_64.exe"), None);
    }

    #[test]
    fn sha256_matches_a_known_vector() {
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn maps_each_platform_to_its_release_asset() {
        let cases = [
            ("linux", "x86_64", "atom-linux-x86_64"),
            ("linux", "aarch64", "atom-linux-arm64"),
            ("linux", "arm", "atom-linux-armv7"),
            ("linux", "riscv64", "atom-linux-riscv64"),
            ("android", "aarch64", "atom-android-arm64"),
            ("macos", "aarch64", "atom-macos-arm64"),
            ("macos", "x86_64", "atom-macos-x86_64"),
            ("windows", "x86_64", "atom-windows-x86_64.exe"),
            ("windows", "aarch64", "atom-windows-arm64.exe"),
            ("freebsd", "x86_64", "atom-freebsd-x86_64"),
        ];
        let release = include_str!("../.github/workflows/release.yml");
        let install = [include_str!("../install.sh"), include_str!("../install.ps1")].concat();
        for (os, arch, want) in cases {
            assert_eq!(asset_for(os, arch).unwrap(), want);
            assert!(release.contains(want), "release.yml does not publish {want}");
            assert!(install.contains(want), "no installer picks {want}");
        }
        for (os, arch) in [("linux", "x86"), ("android", "x86_64"), ("macos", "powerpc"), ("netbsd", "x86_64")] {
            assert!(asset_for(os, arch).unwrap_err().contains("build from source"));
        }
    }

    #[test]
    fn current_version_parses() {
        assert!(parse_version(CURRENT).is_some(), "Cargo.toml version `{CURRENT}` is not semver");
    }
}
