//! Download-only side of self-update. Never execute an asset or unpack paths from it.
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use reqwest::{blocking::Client, redirect::Policy};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const REPO: &str = "MorseWayne/aisub2api";
const MAX_METADATA: u64 = 512 * 1024;
const MAX_CHECKSUMS: u64 = 64 * 1024;
const MAX_ARCHIVE: u64 = 128 * 1024 * 1024;
const MAX_BINARY: u64 = 256 * 1024 * 1024;

fn client(timeout: Duration) -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("aisub2api-updater/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(5))
        .timeout(timeout)
        .https_only(true)
        .referer(false)
        .redirect(Policy::custom(|attempt| {
            let url = attempt.url();
            if attempt.previous().len() < 5
                && url.scheme() == "https"
                && url.port_or_known_default() == Some(443)
                && url.username().is_empty()
                && url.password().is_none()
                && matches!(
                    url.host_str(),
                    Some(
                        "github.com"
                            | "api.github.com"
                            | "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                    )
                )
            {
                attempt.follow()
            } else {
                attempt.error("unexpected GitHub release redirect")
            }
        }))
        .build()?)
}

fn download(client: &Client, url: &str, limit: u64, mut out: impl Write) -> Result<()> {
    let response = client
        .get(url)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|e| e.without_url())
        .context("GitHub release request failed")?;
    ensure!(
        response.status().is_success(),
        "unexpected GitHub release status"
    );
    ensure!(
        response.content_length().is_none_or(|n| n <= limit),
        "release download exceeds size limit"
    );
    let n = io::copy(&mut response.take(limit + 1), &mut out)?;
    ensure!(n > 0 && n <= limit, "empty or oversized release download");
    Ok(())
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

fn stable_version(metadata: &[u8]) -> Result<Version> {
    let release: Release = serde_json::from_slice(metadata)?;
    ensure!(
        !release.draft && !release.prerelease,
        "not a stable release"
    );
    let tag = release
        .tag_name
        .strip_prefix('v')
        .context("expected version tag vX.Y.Z")?;
    ensure!(tag.len() <= 128, "release tag is too long");
    let version = Version::parse(tag).map_err(|_| anyhow!("invalid release version"))?;
    ensure!(version.pre.is_empty(), "not a stable release version");
    Ok(version)
}

pub(super) fn latest() -> Result<Version> {
    let client = client(Duration::from_secs(12))?;
    let mut body = Vec::new();
    download(
        &client,
        &format!("https://api.github.com/repos/{REPO}/releases/latest"),
        MAX_METADATA,
        &mut body,
    )?;
    stable_version(&body)
}

#[derive(Copy, Clone)]
struct Asset {
    target: &'static str,
    zip: bool,
}

impl Asset {
    fn for_platform(os: &str, arch: &str, abi: &str) -> Result<Self> {
        let target = match (os, arch, abi) {
            ("linux", "x86_64", "gnu") => "x86_64-unknown-linux-gnu",
            ("linux", "x86_64", "musl") => "x86_64-unknown-linux-musl",
            ("macos", "x86_64", _) => "x86_64-apple-darwin",
            ("macos", "aarch64", _) => "aarch64-apple-darwin",
            ("windows", "x86_64", "msvc") => "x86_64-pc-windows-msvc",
            _ => anyhow::bail!("no official release for {os}/{arch} ({abi})"),
        };
        Ok(Self {
            target,
            zip: os == "windows",
        })
    }

    fn current() -> Result<Self> {
        let abi = if cfg!(target_env = "musl") {
            "musl"
        } else if cfg!(target_env = "gnu") {
            "gnu"
        } else if cfg!(target_env = "msvc") {
            "msvc"
        } else {
            ""
        };
        Self::for_platform(std::env::consts::OS, std::env::consts::ARCH, abi)
    }

    fn name(self) -> String {
        format!(
            "aisub2api-{}.{}",
            self.target,
            if self.zip { "zip" } else { "tar.gz" }
        )
    }

    fn checksum(self, manifest: &[u8]) -> Result<String> {
        // actions/download-artifact places each archive in its artifact directory;
        // release.yml runs sha256sum on ./aisub2api-<target>/<asset-name>.
        let path = format!("./aisub2api-{}/{}", self.target, self.name());
        let mut found = None;
        for line in std::str::from_utf8(manifest)?.lines() {
            let Some((hash, file)) = line.split_once(' ') else {
                continue;
            };
            if file.strip_prefix([' ', '*']) != Some(&path) {
                continue;
            }
            ensure!(
                hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid release checksum"
            );
            ensure!(found.is_none(), "duplicate release checksum");
            found = Some(hash.to_ascii_lowercase());
        }
        found.context("missing checksum for the platform archive")
    }
}

/// `destination` must not exist; its parent is the caller's private staging directory.
pub(super) fn stage(version: &Version, destination: &Path) -> Result<()> {
    ensure!(version.pre.is_empty(), "refusing to stage a prerelease");
    let asset = Asset::current()?;
    let base = format!("https://github.com/{REPO}/releases/download/v{version}");
    let client = client(Duration::from_secs(180))?;
    let mut manifest = Vec::new();
    download(
        &client,
        &format!("{base}/checksums.txt"),
        MAX_CHECKSUMS,
        &mut manifest,
    )?;
    let checksum = asset.checksum(&manifest)?;
    let mut downloaded = tempfile::tempfile()?;
    download(
        &client,
        &format!("{base}/{}", asset.name()),
        MAX_ARCHIVE,
        &mut downloaded,
    )?;
    downloaded.rewind()?;
    verify_and_extract(downloaded, asset, &checksum, destination)
}

fn verify_and_extract(
    mut archive: File,
    asset: Asset,
    checksum: &str,
    destination: &Path,
) -> Result<()> {
    let mut hasher = Sha256::new();
    io::copy(&mut archive, &mut hasher)?;
    ensure!(
        format!("{:x}", hasher.finalize()) == checksum,
        "release archive SHA-256 mismatch"
    );
    archive.rewind()?;
    let mut out =
        tempfile::NamedTempFile::new_in(destination.parent().context("invalid staging path")?)?;
    if asset.zip {
        let mut zip = zip::ZipArchive::new(archive)?;
        ensure!(zip.len() == 1, "expected one binary in release ZIP");
        let mut entry = zip.by_index(0)?;
        ensure!(
            entry.name_raw() == b"aisub2api.exe" && entry.is_file() && !entry.is_symlink(),
            "unexpected release ZIP entry"
        );
        let size = entry.size();
        copy_binary(&mut entry, size, &mut out)?;
    } else {
        let gzip = flate2::read::GzDecoder::new(archive);
        let mut tar = tar::Archive::new(gzip.take(MAX_BINARY + 1024 * 1024));
        let mut entries = tar.entries()?;
        let mut entry = entries.next().context("empty release TAR")??;
        ensure!(
            entry.path_bytes().as_ref() == b"aisub2api" && entry.header().entry_type().is_file(),
            "unexpected release TAR entry"
        );
        let size = entry.size();
        copy_binary(&mut entry, size, &mut out)?;
        ensure!(
            entries.next().is_none(),
            "unexpected extra release TAR entry"
        );
    }
    out.flush()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        out.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o755))?;
    }
    out.as_file().sync_all()?;
    out.persist_noclobber(destination)
        .map_err(|e| anyhow!(e.error))
        .context("cannot stage verified binary")?;
    Ok(())
}

fn copy_binary(input: impl Read, size: u64, mut output: impl Write) -> Result<()> {
    ensure!(
        (1..=MAX_BINARY).contains(&size),
        "invalid release binary size"
    );
    let n = io::copy(&mut input.take(size + 1), &mut output)?;
    ensure!(n == size, "release binary length mismatch");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const PAYLOAD: &[u8] = b"synthetic-binary";

    #[test]
    fn download_checks_status_and_limits_even_without_content_length() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/fixture", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for (status, headers, body) in [
                ("200 OK", "", "abc"),
                ("200 OK", "", "abcdef"),
                ("200 OK", "Content-Length: 6\r\n", "abcdef"),
                ("404 Not Found", "", "404"),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 1024];
                let n = stream.read(&mut request).unwrap();
                assert!(n > 0);
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\n{headers}Connection: close\r\n\r\n{body}"
                )
                .unwrap();
            }
        });
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let mut out = Vec::new();
        download(&client, &url, 3, &mut out).unwrap();
        assert_eq!(&out, b"abc");
        for _ in 0..3 {
            out.clear();
            assert!(download(&client, &url, 3, &mut out).is_err());
            assert!(out.len() <= 4);
        }
        server.join().unwrap();
    }

    #[test]
    fn selects_only_published_platforms_and_matching_libc() {
        for (os, arch, abi, expected) in [
            ("linux", "x86_64", "gnu", "x86_64-unknown-linux-gnu.tar.gz"),
            (
                "linux",
                "x86_64",
                "musl",
                "x86_64-unknown-linux-musl.tar.gz",
            ),
            ("macos", "x86_64", "", "x86_64-apple-darwin.tar.gz"),
            ("macos", "aarch64", "", "aarch64-apple-darwin.tar.gz"),
            ("windows", "x86_64", "msvc", "x86_64-pc-windows-msvc.zip"),
        ] {
            assert_eq!(
                Asset::for_platform(os, arch, abi).unwrap().name(),
                format!("aisub2api-{expected}")
            );
        }
        assert!(Asset::for_platform("linux", "aarch64", "gnu").is_err());
        assert!(Asset::for_platform("linux", "x86_64", "unknown").is_err());
    }

    #[test]
    fn requires_a_real_stable_version_and_release() {
        let metadata = |tag, draft, prerelease| {
            serde_json::to_vec(&serde_json::json!({
                "tag_name":tag, "draft":draft, "prerelease":prerelease
            }))
            .unwrap()
        };
        assert_eq!(
            stable_version(&metadata("v6.0.12", false, false)).unwrap(),
            Version::new(6, 0, 12)
        );
        for (tag, draft, pre) in [
            ("v6.0.12-beta.1", false, false),
            ("v6.0.12", false, true),
            ("v6.0.12", true, false),
            ("v6.0.12/evil", false, false),
            ("latest", false, false),
        ] {
            assert!(stable_version(&metadata(tag, draft, pre)).is_err());
        }
    }

    #[test]
    fn checksum_requires_unique_exact_artifact_directory_and_filename() {
        let asset = Asset::for_platform("linux", "x86_64", "musl").unwrap();
        let name = asset.name();
        let hash = "a1".repeat(32);
        let line = format!("{hash}  ./aisub2api-{}/{name}\n", asset.target);
        let other = format!("{hash}  ./other/{name}\n");
        assert_eq!(
            asset.checksum(format!("{other}{line}").as_bytes()).unwrap(),
            hash
        );
        for invalid in [
            other,
            format!("{line}{line}"),
            line.replace(&hash, "abc"),
            line.replace(&hash, &"z".repeat(64)),
            line.replace(" ./", " ./../"),
        ] {
            assert!(asset.checksum(invalid.as_bytes()).is_err());
        }
    }

    fn tar_fixture(name: &str, link: bool, extra: bool) -> Vec<u8> {
        let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut archive = tar::Builder::new(gzip);
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o755);
        h.set_size(PAYLOAD.len() as u64);
        if link {
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_link_name("other").unwrap();
        }
        archive.append_data(&mut h, name, PAYLOAD).unwrap();
        if extra {
            archive.append_data(&mut h, "second", PAYLOAD).unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap()
    }

    fn zip_fixture(name: &str) -> Vec<u8> {
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        archive
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(PAYLOAD).unwrap();
        archive.finish().unwrap().into_inner()
    }

    fn extract(bytes: &[u8], zip: bool, expected: &str, dest: &Path) -> Result<()> {
        let mut f = tempfile::tempfile()?;
        f.write_all(bytes)?;
        f.rewind()?;
        verify_and_extract(
            f,
            Asset {
                target: "test",
                zip,
            },
            expected,
            dest,
        )
    }

    #[test]
    fn stages_exactly_checked_binary_without_overwriting_or_executing() {
        for (zip, bytes) in [
            (false, tar_fixture("aisub2api", false, false)),
            (true, zip_fixture("aisub2api.exe")),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("staged");
            assert!(extract(&bytes, zip, &"0".repeat(64), &dest).is_err());
            assert!(!dest.exists());
            let hash = format!("{:x}", Sha256::digest(&bytes));
            extract(&bytes, zip, &hash, &dest).unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), PAYLOAD);
            std::fs::write(&dest, "original").unwrap();
            assert!(extract(&bytes, zip, &hash, &dest).is_err());
            assert_eq!(std::fs::read(&dest).unwrap(), b"original");
        }
    }

    #[test]
    fn rejects_wrong_paths_links_extra_entries_and_oversize_or_short_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("staged");
        for (zip, invalid) in [
            (true, zip_fixture("../aisub2api.exe")),
            (false, tar_fixture("subdir/aisub2api", false, false)),
            (false, tar_fixture("aisub2api", true, false)),
            (false, tar_fixture("aisub2api", false, true)),
        ] {
            let hash = format!("{:x}", Sha256::digest(&invalid));
            assert!(extract(&invalid, zip, &hash, &dest).is_err());
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
        for size in [
            0,
            MAX_BINARY + 1,
            PAYLOAD.len() as u64 - 1,
            PAYLOAD.len() as u64 + 1,
        ] {
            assert!(copy_binary(PAYLOAD, size, io::sink()).is_err());
        }
    }
}
