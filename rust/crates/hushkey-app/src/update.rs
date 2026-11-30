//! Updates from GitHub releases. Never silent: a newer release is offered in
//! the tray, and installed when the user picks it; a start that fails
//! offers it with its error instead (the app's `could_not_start`).
//!
//! A release qualifies when its tag is a version (`v0.11.0`,
//! `v0.11.0-rc.2`) and it carries this system's asset and `SHA256SUMS`:
//! the program, or for an install from the Linux .deb the .deb, which
//! apt installs after asking for the password.
//! Pre-releases count only when the user opts in, including on preview builds.
//!
//! Where a release also carries the program compressed (`<asset>.xz`),
//! that is downloaded instead: the Windows and Linux programs are mostly
//! Vulkan shaders, which xz shrinks to a fifth or less. The hash
//! checked is the compressed file's, as `SHA256SUMS` lists it; should
//! unpacking fail anyway, the plain program is downloaded after all.

use std::cmp::Ordering;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config;
use crate::platform::setup;

const RELEASES: &str = "https://api.github.com/repos/aignermax/hushkey/releases?per_page=30";
const SUMS: &str = "SHA256SUMS";
/// The largest asset accepted (the Windows Vulkan build is ~60 MB), also
/// once unpacked. The release workflow packs in 8 MiB xz blocks, and the
/// decoder holds a block in memory at a time, so unpacking costs tens of
/// MB, not the program's size (the archive is the one SHA256SUMS lists).
pub(crate) const MAX_ASSET: u64 = 512 * 1024 * 1024;
/// The suffix of a compressed asset.
const XZ: &str = ".xz";

/// A semantic version: numbers, then an optional pre-release (`rc.2`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    numbers: [u64; 3],
    pre: Vec<String>,
}

impl Version {
    /// `0.11.0`, `v0.11.0-rc.2`; build metadata (`+…`) is ignored.
    pub fn parse(text: &str) -> Option<Version> {
        let text = text.trim().trim_start_matches('v');
        let text = text.split('+').next()?;
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, pre.split('.').map(str::to_string).collect()),
            None => (text, Vec::new()),
        };
        let mut numbers = [0u64; 3];
        let mut parts = core.split('.');
        for n in &mut numbers {
            *n = parts.next()?.parse().ok()?;
        }
        if parts.next().is_some() {
            return None;
        }
        Some(Version { numbers, pre })
    }

    pub fn is_pre(&self) -> bool {
        !self.pre.is_empty()
    }

    /// The running program's version.
    pub fn current() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).expect("the crate version is a version")
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.numbers.cmp(&other.numbers).then_with(|| {
            // A release outranks its pre-releases; pre-release parts compare
            // numerically where both are numbers.
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(&other.pre) {
                        let order = match (a.parse::<u64>(), b.parse::<u64>()) {
                            (Ok(a), Ok(b)) => a.cmp(&b),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => a.cmp(b),
                        };
                        if order != Ordering::Equal {
                            return order;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [a, b, c] = self.numbers;
        write!(f, "{a}.{b}.{c}")?;
        if self.is_pre() {
            write!(f, "-{}", self.pre.join("."))?;
        }
        Ok(())
    }
}

/// A release that can be installed here.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: Version,
    pub preview: bool,
    /// The asset's file name.
    asset: String,
    asset_url: String,
    sums_url: String,
    /// The uncompressed asset (name, URL) when `asset` is its `.xz`.
    plain: Option<(String, String)>,
}

fn agent() -> ureq::Agent {
    agent_within(None)
}

/// The agent, with `limit` for each request as a whole where given.
fn agent_within(limit: Option<Duration>) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(limit)
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .user_agent(concat!("hushkey/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

/// What the settings window can display, without URLs or installer state.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Status {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available {
        version: String,
        preview: bool,
    },
    Installing {
        version: String,
    },
    Failed(String),
    Cancelled,
    Managed,
}

/// The newest release newer than this program, if any.
pub fn check(include_pre: bool) -> Result<Option<Release>, String> {
    check_with(&agent(), include_pre)
}

/// [`check`], given up after `limit`: for a start that failed, whose error
/// waits on it.
pub fn check_within(include_pre: bool, limit: Duration) -> Result<Option<Release>, String> {
    check_with(&agent_within(Some(limit)), include_pre)
}

fn check_with(agent: &ureq::Agent, include_pre: bool) -> Result<Option<Release>, String> {
    let body = agent
        .get(RELEASES)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("releases: {e}"))?
        .into_body()
        .read_to_string()
        .map_err(|e| format!("releases: {e}"))?;
    let releases: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("releases: {e}"))?;
    if !releases.is_array() {
        return Err("unexpected release listing".into());
    }
    Ok(newest(&releases, setup::update_asset, include_pre)
        .filter(|r| r.version > Version::current()))
}

/// The highest qualifying release in a GitHub releases listing, with the
/// first asset `wanted` takes.
pub(crate) fn newest(
    releases: &serde_json::Value,
    wanted: impl Fn(&str) -> bool,
    include_pre: bool,
) -> Option<Release> {
    // (name, download URL) of the first asset whose name passes `pick`.
    let asset_of = |release: &serde_json::Value, pick: &dyn Fn(&str) -> bool| {
        release["assets"].as_array()?.iter().find_map(|a| {
            let name = a["name"].as_str().filter(|n| pick(n))?;
            let url = a["browser_download_url"].as_str()?;
            Some((name.to_string(), url.to_string()))
        })
    };
    // The program compressed, where the release has it (packages are
    // compressed already and installed by root from what was checked).
    let compressed = |n: &str| {
        n.strip_suffix(XZ)
            .is_some_and(|plain| !plain.ends_with(".deb") && wanted(plain))
    };
    releases
        .as_array()?
        .iter()
        .filter(|r| r["draft"] != true)
        .filter_map(|r| {
            let version = Version::parse(r["tag_name"].as_str()?)?;
            let preview = version.is_pre() || r["prerelease"] == true;
            if preview && !include_pre {
                return None;
            }
            let plain = asset_of(r, &wanted);
            let (asset, asset_url) = asset_of(r, &compressed).or_else(|| plain.clone())?;
            let (_, sums_url) = asset_of(r, &|n| n == SUMS)?;
            let plain = plain.filter(|(name, _)| *name != asset);
            Some(Release {
                version,
                preview,
                asset,
                asset_url,
                sums_url,
                plain,
            })
        })
        .max_by(|a, b| a.version.cmp(&b.version))
}

/// The hash `SHA256SUMS` lists for `asset`. GitHub renames a `~` in an
/// uploaded file's name to `.` (`hushkey_0.12.0~rc.1_amd64.deb`), the
/// list keeps the name it was made with: compared as GitHub would name it.
fn listed_hash(sums: &str, asset: &str) -> Option<String> {
    let as_github = |name: &str| name.replace('~', ".");
    sums.lines().find_map(|line| {
        let (hash, name) = line.split_once(char::is_whitespace)?;
        // sha256sum marks binary mode with '*'.
        let name = name.trim().trim_start_matches('*');
        (as_github(name) == as_github(asset)).then(|| hash.to_ascii_lowercase())
    })
}

pub(crate) fn sha256_file(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Download `release`, check its hash, and put it in place of the
/// installed program. Returns the installed executable, to be started;
/// `None` when the user dismissed the password dialog (the .deb).
pub fn install(release: &Release) -> Result<Option<PathBuf>, String> {
    let agent = agent();
    let sums = agent
        .get(&release.sums_url)
        .call()
        .map_err(|e| format!("{SUMS}: {e}"))?
        .into_body()
        .read_to_string()
        .map_err(|e| format!("{SUMS}: {e}"))?;
    let dir = config::state_dir().join("update");
    // A download an earlier failed update left for installing by hand.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let checked = fetch(&agent, &sums, &dir, &release.asset, &release.asset_url)?;
    // (file to install, its hash, whether that hash is SHA256SUMS' own)
    let (file, expected, listed) = match release.asset.strip_suffix(XZ) {
        None => (checked.0, checked.1, true),
        Some(inner) => {
            let unpacked = dir.join(inner);
            let result = decompress(&checked.0, &unpacked);
            let _ = std::fs::remove_file(&checked.0);
            match (result, &release.plain) {
                (Ok(hash), _) => (unpacked, hash, false),
                (Err(e), Some((name, url))) => {
                    crate::log::line(&format!(
                        "{}: {e}; downloading {name} instead",
                        release.asset
                    ));
                    let (file, hash) = fetch(&agent, &sums, &dir, name, url)?;
                    (file, hash, true)
                }
                (Err(e), None) => return Err(format!("{}: {e}", release.asset)),
            }
        }
    };
    let installed = setup::install_update(&file, &expected);
    // Kept for installing by hand after a failure — only while it is
    // still what was checked (or unpacked from it).
    let still_checked = sha256_file(&file).is_ok_and(|hash| hash == expected);
    if installed.is_err() && still_checked {
        let how = if listed {
            "checked download"
        } else {
            "program unpacked from the checked download"
        };
        crate::log::line(&format!("the {how} stays at {}", file.display()));
    } else {
        let _ = std::fs::remove_file(&file);
    }
    installed
}

/// Download the asset `name` from `url` into `dir` and check it against
/// `sums`. Returns the file and its (listed) hash.
fn fetch(
    agent: &ureq::Agent,
    sums: &str,
    dir: &Path,
    name: &str,
    url: &str,
) -> Result<(PathBuf, String), String> {
    // The name comes from the release listing and becomes a file name.
    if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
        return Err(format!("unexpected asset name {name:?}"));
    }
    let expected = listed_hash(sums, name).ok_or(format!("{SUMS} lists no {name}"))?;
    let file = dir.join(name);
    let mut body = agent
        .get(url)
        .call()
        .map_err(|e| format!("{name}: {e}"))?
        .into_body()
        .into_reader()
        .take(MAX_ASSET);
    let mut out = std::fs::File::create(&file).map_err(|e| e.to_string())?;
    std::io::copy(&mut body, &mut out).map_err(|e| format!("{name}: {e}"))?;
    drop(out);
    let actual = sha256_file(&file)?;
    if actual != expected {
        let _ = std::fs::remove_file(&file);
        return Err(format!(
            "{name}: hash {actual} is not the listed {expected}"
        ));
    }
    Ok((file, expected))
}

/// Unpack the xz file `from` into `to`, at most [`MAX_ASSET`] bytes.
/// Returns the unpacked file's SHA-256, taken while writing it.
fn decompress(from: &Path, to: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let input = std::fs::File::open(from).map_err(|e| e.to_string())?;
    let output = std::fs::File::create(to).map_err(|e| e.to_string())?;
    let mut limited = Limited {
        inner: std::io::BufWriter::new(output),
        left: MAX_ASSET,
        hash: Sha256::new(),
    };
    let result = lzma_rs::xz_decompress(&mut std::io::BufReader::new(input), &mut limited)
        .map_err(|e| e.to_string())
        .and_then(|()| std::io::Write::flush(&mut limited.inner).map_err(|e| e.to_string()));
    match result {
        Ok(()) => Ok(format!("{:x}", limited.hash.finalize())),
        Err(e) => {
            drop(limited);
            let _ = std::fs::remove_file(to);
            Err(e)
        }
    }
}

/// A writer that refuses more than `left` bytes (an archive must not fill
/// the disk) and hashes what it writes.
struct Limited<W> {
    inner: W,
    left: u64,
    hash: sha2::Sha256,
}

impl<W: std::io::Write> std::io::Write for Limited<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        if buf.len() as u64 > self.left {
            return Err(std::io::Error::other("larger than any hushkey release"));
        }
        let n = self.inner.write(buf)?;
        self.hash.update(&buf[..n]);
        self.left -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn versions_order_like_semver() {
        assert!(v("0.11.0") > v("0.10.8"));
        assert!(v("0.11.0") > v("0.11.0-rc.2"));
        assert!(v("0.11.0-rc.10") > v("0.11.0-rc.2"));
        assert!(v("0.11.0-rc.1") > v("0.10.8"));
        assert!(v("1.0.0") > v("0.99.99"));
        assert_eq!(v("v0.11.0"), v("0.11.0+build.5"));
        assert_eq!(v("0.11.0-rc.2").to_string(), "0.11.0-rc.2");
        assert!(Version::parse("0.11").is_none());
        assert!(Version::parse("rust-v0.1.0").is_none());
        assert!(Version::parse("0.1.2.3").is_none());
    }

    fn listing() -> serde_json::Value {
        let release = |tag: &str, pre: bool, assets: &[&str]| {
            serde_json::json!({
                "tag_name": tag,
                "prerelease": pre,
                "draft": false,
                "assets": assets.iter().map(|name| serde_json::json!({
                    "name": name,
                    "browser_download_url": format!("https://example.invalid/{tag}/{name}"),
                })).collect::<Vec<_>>(),
            })
        };
        serde_json::json!([
            release("v0.12.0-rc.1", true, &["app.exe", "SHA256SUMS"]),
            release("v0.11.1", false, &["app.exe"]),
            release("v0.11.0", false, &["app.exe", "SHA256SUMS"]),
            release("v0.10.8", false, &["hushkey-setup.exe"]),
        ])
    }

    #[test]
    fn the_newest_release_with_this_systems_asset_and_sums_wins() {
        let app = |n: &str| n == "app.exe";
        let stable = newest(&listing(), app, false).unwrap();
        assert_eq!(stable.version, v("0.11.0")); // 0.11.1 has no SHA256SUMS
        assert_eq!(stable.asset, "app.exe");
        assert_eq!(stable.asset_url, "https://example.invalid/v0.11.0/app.exe");
        let pre = newest(&listing(), app, true).unwrap();
        assert_eq!(pre.version, v("0.12.0-rc.1"));
        assert!(newest(&listing(), |n| n == "other.zip", true).is_none());
    }

    #[test]
    fn either_github_or_the_tag_can_mark_a_preview() {
        let mut releases = listing();
        let pick = |n: &str| n == "app.exe";
        for (tag, marked) in [("v0.14.0", true), ("v0.14.0-alpha.1", false)] {
            releases[0]["tag_name"] = tag.into();
            releases[0]["prerelease"] = marked.into();
            let stable = newest(&releases, pick, false).unwrap();
            assert_eq!(stable.version, v("0.11.0"));
            assert!(!stable.preview);
            let preview = newest(&releases, pick, true).unwrap();
            assert_eq!(preview.version, v(tag));
            assert!(preview.preview);
        }
        releases[0]["draft"] = true.into();
        assert_eq!(newest(&releases, pick, true).unwrap().version, v("0.11.0"));
    }

    #[test]
    fn the_compressed_asset_is_preferred_where_there_is_one() {
        let release = |assets: &[&str]| {
            serde_json::json!([{
                "tag_name": "v0.12.0",
                "draft": false,
                "assets": assets.iter().map(|name| serde_json::json!({
                    "name": name,
                    "browser_download_url": format!("https://example.invalid/{name}"),
                })).collect::<Vec<_>>(),
            }])
        };
        let app = |n: &str| n == "app.exe";
        // Listed before the plain file or after it: the .xz wins.
        for assets in [
            &["app.exe", "app.exe.xz", "SHA256SUMS"][..],
            &["SHA256SUMS", "app.exe.xz", "app.exe"][..],
        ] {
            assert_eq!(
                newest(&release(assets), app, false).unwrap().asset,
                "app.exe.xz"
            );
        }
        let picked = newest(
            &release(&["app.exe", "app.exe.xz", "SHA256SUMS"]),
            app,
            false,
        )
        .unwrap();
        assert_eq!(
            picked.plain,
            Some(("app.exe".into(), "https://example.invalid/app.exe".into()))
        );
        // Older releases have the plain file only.
        let plain = newest(&release(&["app.exe", "SHA256SUMS"]), app, false).unwrap();
        assert_eq!(plain.asset, "app.exe");
        assert_eq!(plain.plain, None);
        // A package is never taken compressed.
        let deb = |n: &str| n == "hushkey_0.12.0_amd64.deb";
        let picked = newest(
            &release(&[
                "hushkey_0.12.0_amd64.deb",
                "hushkey_0.12.0_amd64.deb.xz",
                "SHA256SUMS",
            ]),
            deb,
            false,
        )
        .unwrap();
        assert_eq!(picked.asset, "hushkey_0.12.0_amd64.deb");
        // Another program's archive does not count.
        assert!(newest(&release(&["other.exe.xz", "SHA256SUMS"]), app, false).is_none());
    }

    #[test]
    fn what_xz_compressed_is_unpacked() {
        let dir = std::env::temp_dir().join(format!("hk-xz-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Made by `xz -9e`, as the release workflow makes the assets.
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/fixture.txt");
        let out = dir.join("fixture.txt");
        let hash = decompress(&fixture.with_extension("txt.xz"), &out).unwrap();
        assert_eq!(hash, sha256_file(&fixture).unwrap());
        assert_eq!(
            std::fs::read(&out).unwrap(),
            std::fs::read(&fixture).unwrap()
        );

        // A damaged archive fails and leaves nothing behind.
        let mut damaged = std::fs::read(fixture.with_extension("txt.xz")).unwrap();
        let middle = damaged.len() / 2;
        damaged[middle] ^= 0xff;
        let bad = dir.join("bad.xz");
        std::fs::write(&bad, damaged).unwrap();
        assert!(decompress(&bad, &dir.join("bad")).is_err());
        assert!(!dir.join("bad").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A release-sized archive unpacks intact with this decoder (not only
    /// with the xz tool), and fast enough: `HUSHKEY_XZ_SAMPLE=<program>`
    /// with `<program>.xz` beside it, `cargo test -p hushkey-app
    /// a_release_sized -- --ignored`. The release workflow runs it on the
    /// archives it publishes.
    #[test]
    #[ignore]
    fn a_release_sized_archive_unpacks() {
        let program = std::path::PathBuf::from(std::env::var("HUSHKEY_XZ_SAMPLE").unwrap());
        let mut archive = program.clone().into_os_string();
        archive.push(XZ);
        let out = std::env::temp_dir().join(format!("hk-xz-big-{}", std::process::id()));
        let started = std::time::Instant::now();
        let hash = decompress(Path::new(&archive), &out).unwrap();
        let took = started.elapsed();
        assert_eq!(hash, sha256_file(&program).unwrap());
        assert_eq!(sha256_file(&out).unwrap(), hash);
        std::fs::remove_file(&out).ok();
        eprintln!("unpacked in {took:?}");
        assert!(took < std::time::Duration::from_secs(30), "{took:?}");
    }

    #[test]
    fn unpacking_stops_at_the_size_limit() {
        let mut limited = Limited {
            inner: Vec::new(),
            left: 4,
            hash: <sha2::Sha256 as sha2::Digest>::new(),
        };
        assert!(std::io::Write::write_all(&mut limited, b"1234").is_ok());
        assert!(std::io::Write::write_all(&mut limited, b"5").is_err());
    }

    #[test]
    fn the_hash_is_read_from_sha256sum_output() {
        let sums = "aa11  hushkey-linux-x86_64\nBB22 *hushkey-windows-x86_64.exe\n";
        assert_eq!(
            listed_hash(sums, "hushkey-windows-x86_64.exe").as_deref(),
            Some("bb22")
        );
        assert_eq!(
            listed_hash(sums, "hushkey-linux-x86_64").as_deref(),
            Some("aa11")
        );
        assert!(listed_hash(sums, "hushkey-macos-arm64.zip").is_none());
        // A pre-release .deb: listed with dpkg's '~', served with '.'.
        let sums = "cc33  hushkey_0.11.0~rc.3_amd64.deb\n";
        assert_eq!(
            listed_hash(sums, "hushkey_0.11.0.rc.3_amd64.deb").as_deref(),
            Some("cc33")
        );
        assert!(listed_hash(sums, "hushkey_0.11.0.rc.3_arm64.deb").is_none());
    }
}
