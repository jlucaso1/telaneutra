//! The pinned LGPL FFmpeg build offered when the system build
//! cannot be used, and the HTTPS fetcher that downloads it.
//!
//! The manifest table below is the one place naming a download
//! source, like the account endpoints table: a monthly upstream
//! LGPL shared build (retained for years, unlike daily builds),
//! pinned by the SHA-256 the release publishes. Nothing is
//! downloaded without the user's explicit consent in the UI; the
//! provision machinery (verify, extract, probe, cache) lives in
//! telaneutra-decode. Updating the pin is a deliberate table edit
//! with the new release's published digest, never a floating
//! "latest".

use std::io::{self, Read};

use telaneutra_decode::{
    ArchiveEntry, ArchiveFormat, ArchiveManifest, Consent, ProvisionOutcome, cache_root,
    provision_archive,
};

/// One pinned build per supported platform. `None` where no
/// pinned build exists (the UI then explains the manual remedy
/// instead of offering a download that cannot work).
#[must_use]
pub fn pinned_manifest() -> Option<ArchiveManifest> {
    // Monthly autobuild tag, FFmpeg 9.1 LGPL shared. Digests are
    // the release assets' published SHA-256 values.
    let (id, url, sha256, format, archive_bytes) = match (
        std::env::consts::OS,
        std::env::consts::ARCH,
    ) {
        ("linux", "x86_64") => (
            "ffmpeg-9.1-lgpl-linux-x86_64",
            "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45/ffmpeg-n9.1-7-gb19b76de55-linux64-lgpl-shared-9.1.tar.xz",
            "aa4a7da5ba80ffa819dd4eed785a40a5b3e28b513d72e48670208ec8f2afbbfc",
            ArchiveFormat::TarXz,
            50_197_924,
        ),
        ("linux", "aarch64") => (
            "ffmpeg-9.1-lgpl-linux-aarch64",
            "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45/ffmpeg-n9.1-7-gb19b76de55-linuxarm64-lgpl-shared-9.1.tar.xz",
            "db3966c106193787308e1fcbdd3d5357f837c1fc51c3d48c2275fcc912ea9f59",
            ArchiveFormat::TarXz,
            43_490_556,
        ),
        ("windows", "x86_64") => (
            "ffmpeg-9.1-lgpl-windows-x86_64",
            "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45/ffmpeg-n9.1-7-gb19b76de55-win64-lgpl-shared-9.1.zip",
            "6a8af335105d39a89a4314b03d913e5e2d37a54301ba3c88e9d4a02b04fdced7",
            ArchiveFormat::Zip,
            82_792_900,
        ),
        ("windows", "aarch64") => (
            "ffmpeg-9.1-lgpl-windows-aarch64",
            "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45/ffmpeg-n9.1-7-gb19b76de55-winarm64-lgpl-shared-9.1.zip",
            "91171f33f07b04caa67289f8b84f95f67f33ced6a508def30188d635eb081a8e",
            ArchiveFormat::Zip,
            59_335_387,
        ),
        _ => return None,
    };
    let entries = match format {
        ArchiveFormat::TarXz => vec![
            ArchiveEntry {
                install_name: "libavcodec.so.63".to_owned(),
            },
            ArchiveEntry {
                install_name: "libavutil.so.61".to_owned(),
            },
            ArchiveEntry {
                install_name: "libswresample.so.7".to_owned(),
            },
            ArchiveEntry {
                install_name: "LICENSE.txt".to_owned(),
            },
        ],
        ArchiveFormat::Zip => vec![
            ArchiveEntry {
                install_name: "avcodec-63.dll".to_owned(),
            },
            ArchiveEntry {
                install_name: "avutil-61.dll".to_owned(),
            },
            ArchiveEntry {
                install_name: "swresample-7.dll".to_owned(),
            },
            ArchiveEntry {
                install_name: "LICENSE.txt".to_owned(),
            },
        ],
    };
    ArchiveManifest::from_hex(id, url, sha256, format, entries, archive_bytes)
}

/// Download and install the pinned build into the local cache,
/// reporting downloaded bytes through `progress`. The caller has
/// already collected the user's consent; this is the granted path
/// only. Errors are plain-language and secret-free (the URL is a
/// public release asset, never a credential).
pub fn download_pinned_ffmpeg(
    progress: &mut dyn FnMut(u64, u64),
) -> Result<ProvisionOutcome, String> {
    let manifest =
        pinned_manifest().ok_or_else(|| "no pinned FFmpeg build for this platform".to_owned())?;
    let root =
        cache_root().ok_or_else(|| "no cache directory is known on this system".to_owned())?;
    let total = manifest.archive_bytes;
    let mut downloaded: u64 = 0;
    let mut fetcher = |url: &str, sink: &mut dyn FnMut(&[u8]) -> io::Result<()>| {
        fetch_https(url, &mut |chunk| {
            downloaded = downloaded.saturating_add(chunk.len() as u64);
            progress(downloaded, total);
            sink(chunk)
        })
    };
    provision_archive(&manifest, &root, Consent::Granted, &mut fetcher)
        .map_err(|error| error.to_string())
}

/// Stream an HTTPS body into `sink`. Redirects are followed (the
/// release host redirects to signed storage) but only over HTTPS,
/// and no credential or cookie is ever sent. Bounded by the
/// provision size cap on the receiving side.
fn fetch_https(url: &str, sink: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("refusing a non-HTTPS download URL".to_owned());
    }
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .max_redirects(5)
            .timeout_global(Some(std::time::Duration::from_secs(600)))
            .build(),
    );
    let mut response = agent
        .get(url)
        .call()
        .map_err(|error| format!("download failed: {error}"))?;
    let mut reader = response.body_mut().as_reader();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buf)
            .map_err(|error| format!("download failed: {error}"))?;
        if read == 0 {
            return Ok(());
        }
        sink(&buf[..read]).map_err(|error| error.to_string())?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_manifest_is_https_and_complete_on_supported_platforms() {
        if let Some(manifest) = pinned_manifest() {
            assert!(manifest.url.starts_with("https://"));
            assert!(manifest.archive_bytes > 0);
            assert_eq!(manifest.entries.len(), 4);
        }
    }
}
