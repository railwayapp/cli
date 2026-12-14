//! Tools the engine fetches for itself when the machine lacks them (a plain sandbox has no `railpack`). `stack.rs` calls [`ensure_railpack`]
//! when neither `RAILWAY_DEV_RAILPACK` nor `railpack` on PATH answers.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::base::hash::sha256_hex;

/// The Railpack release the engine builds with (the same as `stack::RAILPACK_VERSION`).
pub const RAILPACK_VERSION: &str = "0.44.0";

/// Railpack's release archives for v[`RAILPACK_VERSION`] and their sha256, from the release's `checksums.txt`
/// (read 2026-12-09). The engine pins them rather than reading `checksums.txt` at download time, so a release that
/// changed under the same tag is refused.
pub const RAILPACK_ASSETS: [(&str, &str, &str); 4] = [
    (
        "linux-x86_64",
        "railpack-v0.44.0-x86_64-unknown-linux-musl.tar.gz",
        "50b55b6762321c4eb2a2b8850ea0ffcb70b3250f1a2b15519b4901b17ce09411",
    ),
    (
        "linux-aarch64",
        "railpack-v0.44.0-arm64-unknown-linux-musl.tar.gz",
        "8f0d88077cf903faeaa463db192221900609f5d7c89d9430d9c3a0800479d18f",
    ),
    (
        "macos-aarch64",
        "railpack-v0.44.0-arm64-apple-darwin.tar.gz",
        "0673d8b2c533414c0eaec29291319594b29fc49536e9efdbf779d5f0c626e910",
    ),
    (
        "macos-x86_64",
        "railpack-v0.44.0-x86_64-apple-darwin.tar.gz",
        "f8bcf104cb38e2c8be253f16f2bf9d94124fa1de9f7a08e94bea5c1c01784d26",
    ),
];

/// Where a downloaded Railpack is kept (`~/.cache/railway/bin/v<version>`). `None`: HOME is not set, and nothing is
/// kept anywhere else.
pub fn railpack_cache_dir() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").filter(|h| !h.is_empty())?);
    Some(
        home.join(".cache")
            .join("railway")
            .join("bin")
            .join(format!("v{RAILPACK_VERSION}")),
    )
}

/// The pinned asset for this machine.
pub fn railpack_asset() -> Option<(&'static str, &'static str)> {
    let target = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    RAILPACK_ASSETS
        .iter()
        .find(|(t, _, _)| *t == target)
        .map(|(_, asset, sha)| (*asset, *sha))
}

/// Railpack's download: a cached railpack that checks out against the pinned release ([`cached`]), else the pinned archive fetched, checked and unpacked in the cache. Every failure
/// is said; nothing half-unpacked is left behind.
pub async fn ensure_railpack() -> Result<PathBuf, String> {
    let Some(directory) = railpack_cache_dir() else {
        return Err("HOME is not set, so there is nowhere to keep railpack".into());
    };
    let Some((asset, pinned)) = railpack_asset() else {
        return Err(format!(
            "railpack {RAILPACK_VERSION} has no build for {}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    };
    let kept = directory.clone();
    let checked = tokio::task::spawn_blocking(move || cached(&kept, pinned)).await;
    if let Ok(Some(binary)) = checked {
        return Ok(binary);
    }
    let url = format!(
        "https://github.com/railwayapp/railpack/releases/download/v{RAILPACK_VERSION}/{asset}"
    );
    let archive = download(&url, asset, DOWNLOAD_LIMIT, DOWNLOAD_MOST).await?;
    unpack_railpack(&archive, asset, pinned, &directory)
}

/// The railpack kept in `directory`, if it is the pinned release's: the archive kept beside it has the pinned sha256,
/// and the binary is byte for byte the one in that archive. A binary that is only there is not run.
pub fn cached(directory: &Path, pinned: &str) -> Option<PathBuf> {
    let binary = directory.join("railpack");
    let archive = std::fs::read(directory.join(KEPT_ARCHIVE)).ok()?;
    if sha256_hex(&archive) != pinned {
        return None;
    }
    let packed = binary_in(&archive)?;
    let have = std::fs::read(&binary).ok()?;
    (sha256_hex(&packed) == sha256_hex(&have)).then_some(binary)
}

/// The `railpack` file inside a release archive, read out through `tar`.
fn binary_in(archive: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write as _;
    let mut tar = super::base::launch::std_command("tar", &[], &[])
        .args(["-xzOf", "-", "railpack"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = tar.stdin.take()?;
    let archive = archive.to_vec();
    // Written from its own thread while the output is read, so neither pipe fills and stalls the other.
    let writer = std::thread::spawn(move || stdin.write_all(&archive));
    let out = tar.wait_with_output().ok()?;
    let _ = writer.join();
    (out.status.success() && !out.stdout.is_empty()).then_some(out.stdout)
}

/// The release archive kept beside the binary it was unpacked from, so the binary can be checked before each use.
const KEPT_ARCHIVE: &str = "railpack.tar.gz";

/// The most a Railpack archive may be: the release is about 20 MB.
const DOWNLOAD_MOST: usize = 200 * 1024 * 1024;

/// The longest the Railpack download may take, all of it: about 20 MB, so ten minutes is a very slow link.
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(600);
/// The longest a connection to the download's host may take to open.
const CONNECT_LIMIT: Duration = Duration::from_secs(30);

/// `url`'s whole body, or why not. Ends with an error at `limit` (and at [`CONNECT_LIMIT`] for the connection), never
/// hangs on a host that stops answering, and stops at `most` bytes rather than hold whatever is sent.
async fn download(url: &str, asset: &str, limit: Duration, most: usize) -> Result<Vec<u8>, String> {
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_LIMIT.min(limit))
        .timeout(limit)
        .build()
        .map_err(|e| format!("download {asset}: {e}"))?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("download {asset}: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "download {asset}: HTTP {}",
            response.status().as_u16()
        ));
    }
    let mut response = response;
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("download {asset}: {e}"))?
    {
        if body.len() + chunk.len() > most {
            return Err(format!("download {asset}: larger than {most} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Checks `archive` against `pinned` and unpacks it into `directory` (a temporary directory renamed into place).
pub fn unpack_railpack(
    archive: &[u8],
    asset: &str,
    pinned: &str,
    directory: &Path,
) -> Result<PathBuf, String> {
    let actual = sha256_hex(archive);
    if actual != pinned {
        return Err(format!(
            "railpack {asset}: checksum mismatch (got {actual})"
        ));
    }
    let parent = directory.parent().ok_or("no cache directory")?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    let unpack = parent.join(format!(".unpack-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&unpack);
    std::fs::create_dir_all(&unpack).map_err(|e| e.to_string())?;
    let result = (|| {
        let mut tar = super::base::launch::std_command("tar", &[], &[])
            .args(["-xzf", "-", "-C"])
            .arg(&unpack)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("tar: {e}"))?;
        {
            use std::io::Write as _;
            let mut stdin = tar.stdin.take().ok_or("tar: no stdin")?;
            stdin.write_all(archive).map_err(|e| format!("tar: {e}"))?;
        }
        let status = tar.wait().map_err(|e| format!("tar: {e}"))?;
        if !status.success() || !unpack.join("railpack").is_file() {
            return Err(format!("could not unpack {asset}"));
        }
        // The archive stays beside the binary: [`cached`] checks the binary against it before each use.
        std::fs::write(unpack.join(KEPT_ARCHIVE), archive)
            .map_err(|e| format!("could not keep {asset}: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(
                unpack.join("railpack"),
                std::fs::Permissions::from_mode(0o755),
            );
        }
        let _ = std::fs::remove_dir_all(directory);
        std::fs::rename(&unpack, directory).map_err(|e| format!("could not keep railpack: {e}"))?;
        Ok(directory.join("railpack"))
    })();
    let _ = std::fs::remove_dir_all(&unpack);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn railpack_archive_checked_against_the_pin_and_unpacked_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("railpack"), "#!/bin/sh\necho railpack\n").unwrap();
        let out = std::process::Command::new("tar")
            .args(["-czf", "-", "-C"])
            .arg(&src)
            .arg("railpack")
            .output()
            .unwrap();
        assert!(out.status.success());
        let archive = out.stdout;
        let sha: String = Sha256::digest(&archive)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let target = dir.path().join("cache").join("v0.44.0");
        let wrong = unpack_railpack(&archive, "a.tar.gz", &"0".repeat(64), &target).unwrap_err();
        assert!(wrong.contains("checksum mismatch"), "{wrong}");
        assert!(!target.exists());
        let binary = unpack_railpack(&archive, "a.tar.gz", &sha, &target).unwrap();
        assert_eq!(binary, target.join("railpack"));
        assert!(binary.is_file());
        assert!(railpack_asset().is_some());
        // Kept with its archive, it checks out; changed afterwards, it is not run.
        assert_eq!(cached(&target, &sha), Some(target.join("railpack")));
        std::fs::write(target.join("railpack"), "#!/bin/sh\necho planted\n").unwrap();
        assert_eq!(cached(&target, &sha), None);
        assert_eq!(cached(&dir.path().join("nothing"), &sha), None);
    }

    /// A host that accepts the connection and never answers: the download ends with an error at its bound, and
    /// never hangs the build that waits on it.
    #[tokio::test]
    async fn a_download_from_a_host_that_never_answers_ends_with_an_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let held = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(60)).await;
            drop(socket);
        });
        let url = format!("http://127.0.0.1:{port}/railpack.tar.gz");
        let ended = tokio::time::timeout(
            Duration::from_secs(30),
            download(
                &url,
                "railpack.tar.gz",
                Duration::from_millis(300),
                DOWNLOAD_MOST,
            ),
        )
        .await
        .expect("the download ends at its own bound");
        let why = ended.unwrap_err();
        assert!(why.starts_with("download railpack.tar.gz:"), "{why}");
        held.abort();
    }
}
