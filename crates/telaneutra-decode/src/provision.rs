//! Making playback work when the system FFmpeg cannot be used.
//!
//! Most distributions ship FFmpeg as a GPL build, and this crate
//! refuses GPL/nonfree builds (see the crate docs). Without a way
//! forward that refusal is a dead end for the user, so this module
//! owns the whole remedy, in order:
//!
//! 1. **Diagnose.** [`availability`] probes, in order, an explicit
//!    `TELANEUTRA_AVCODEC_PATH`/`TELANEUTRA_AVUTIL_PATH` pin, the local
//!    cache (below), and the system libraries. The first usable LGPL
//!    build wins; otherwise the caller gets a typed [`Problem`] with
//!    a plain-language headline and explanation to show the user —
//!    never a bare "refusing FFmpeg build".
//! 2. **Offer.** A [`Manifest`] describes one selective LGPL build
//!    (exactly `libavcodec` + `libavutil`, the only libraries this
//!    crate and telaneutra-audio load) as per-file HTTPS URLs pinned
//!    by SHA-256. The manifest is release data supplied by the
//!    caller; nothing is bundled with the application and no GPL
//!    code is ever downloaded or shipped.
//! 3. **Download only with consent.** [`provision`] fetches through
//!    a caller-supplied [`Fetcher`] (the transport — TLS included —
//!    stays with the caller, so this crate gains no dependencies),
//!    streams each file to a temporary name while hashing it, and
//!    installs it into the cache by atomic rename only when size
//!    and SHA-256 match the manifest. A checksum mismatch, a fetch
//!    failure, or a downloaded build that still probes as GPL /
//!    nonfree / unsupported-ABI leaves the cache untouched.
//! 4. **Cache locally.** The cache lives under the platform cache
//!    directory (`$XDG_CACHE_HOME/telaneutra/ffmpeg/<manifest-id>`
//!    on Linux, `%LOCALAPPDATA%\telaneutra\ffmpeg\<manifest-id>` on
//!    Windows, `~/Library/Caches/telaneutra/ffmpeg/<manifest-id>`
//!    on macOS; `TELANEUTRA_FFMPEG_CACHE` overrides the root).
//!    Nothing is installed system-wide. Later starts find the
//!    cached build before the system one, and still re-probe it:
//!    the license verdict is enforced on every load, cached or not.
//!
//! [`crate::Ffmpeg::load`] already follows the same resolution
//! order, so once a build is cached, playback works with no caller
//! changes; the caller's only job is presenting the offer and
//! wiring a fetcher when [`availability`] reports
//! [`Availability::NeedsProvision`].

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::error::{DecodeError, LicenseRejection};
use crate::probe::{self, LicenseVerdict, ProbeReport};

/// Where a usable FFmpeg was found.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FfmpegSource {
    /// `TELANEUTRA_AVCODEC_PATH`/`TELANEUTRA_AVUTIL_PATH` pin.
    EnvPin,
    /// A previously provisioned selective LGPL build in the local
    /// cache; carries the cache directory holding the libraries.
    Cache(PathBuf),
    /// The system libraries.
    System,
}

/// Why no usable FFmpeg is available yet. Carries everything the
/// caller needs to explain the situation and offer the remedy.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Problem {
    /// A build was found but is GPL or nonfree; refused before any
    /// decoder opens. This is the common case on Linux, where
    /// distributions ship FFmpeg as a GPL build.
    LicenseRejected {
        /// Which licensing problem was found.
        reason: LicenseRejection,
        /// The build's `avcodec_license()` string.
        license: String,
        /// The build's full `avcodec_configuration()` string, for
        /// diagnostics (not for the headline).
        configuration: String,
        /// Where the rejected build came from.
        source: FfmpegSource,
    },
    /// A build was found but its avcodec/avutil pair is outside the
    /// supported ABI range.
    UnsupportedVersion {
        /// libavcodec version as `(major, minor, micro)`.
        avcodec: (u32, u32, u32),
        /// libavutil version as `(major, minor, micro)`.
        avutil: (u32, u32, u32),
        /// Where the unsupported build came from.
        source: FfmpegSource,
    },
    /// No FFmpeg libraries could be loaded at all.
    NotFound {
        /// Sonames/paths attempted, for diagnostics.
        tried: Vec<String>,
    },
    /// Libraries were found but could not be loaded or probed
    /// (wrong architecture, missing symbol, ...).
    LoadFailed {
        /// Loader/probe error detail.
        message: String,
        /// Where the unloadable build came from.
        source: FfmpegSource,
    },
}

impl Problem {
    /// One-line, plain-language summary for the user. No jargon
    /// beyond the names they already see on screen.
    pub fn headline(&self) -> &'static str {
        match self {
            Self::LicenseRejected { .. } => "Your system FFmpeg can't be used for playback",
            Self::UnsupportedVersion { .. } => {
                "Your system FFmpeg is a version telaneutra doesn't support yet"
            }
            Self::NotFound { .. } => "FFmpeg isn't installed on this system",
            Self::LoadFailed { .. } => "The FFmpeg on this system couldn't be loaded",
        }
    }

    /// What happened and what the options are, in plain language.
    /// The caller appends its own call to action (download button,
    /// file picker, ...) after this text.
    pub fn explanation(&self) -> String {
        let remedy = "telaneutra can download a small LGPL FFmpeg build made \
                      for it — verified by checksum and kept in telaneutra's \
                      own cache folder, with nothing installed system-wide — \
                      or you can point telaneutra at a compatible build you \
                      already have.";
        match self {
            Self::LicenseRejected { reason, .. } => format!(
                "The FFmpeg installed on this system is a {reason}. \
                 telaneutra is MIT-licensed and only loads LGPL FFmpeg \
                 builds, so playback can't start with it. Nothing is \
                 wrong with your system: most distributions ship FFmpeg \
                 this way. {remedy}"
            ),
            Self::UnsupportedVersion {
                avcodec, avutil, ..
            } => format!(
                "The FFmpeg installed on this system (libavcodec \
                 {}.{}.{}, libavutil {}.{}.{}) is outside the range \
                 telaneutra can decode with safely. {remedy}",
                avcodec.0, avcodec.1, avcodec.2, avutil.0, avutil.1, avutil.2
            ),
            Self::NotFound { .. } => format!(
                "telaneutra decodes video with FFmpeg, and no FFmpeg \
                 libraries were found on this system. {remedy}"
            ),
            Self::LoadFailed { message, .. } => format!(
                "FFmpeg libraries were found on this system but could \
                 not be loaded ({message}). {remedy}"
            ),
        }
    }

    /// The typed decode error equivalent, for callers that only
    /// surface errors (the message stays the friendly one).
    pub fn into_decode_error(self) -> DecodeError {
        match self {
            Self::LicenseRejected {
                reason,
                license,
                configuration,
                ..
            } => DecodeError::LicenseRejected {
                reason,
                configuration,
                license,
            },
            Self::UnsupportedVersion {
                avcodec, avutil, ..
            } => DecodeError::UnsupportedVersion { avcodec, avutil },
            Self::NotFound { tried } => DecodeError::LibraryNotFound { tried },
            Self::LoadFailed { message, source } => DecodeError::LibraryLoad {
                path: match source {
                    FfmpegSource::Cache(dir) => dir,
                    _ => PathBuf::from("libavcodec"),
                },
                message,
            },
        }
    }
}

/// Whether playback can start now, and if not, why not.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Availability {
    /// A usable LGPL build exists; `report` is its probe.
    Ready {
        /// Where the build was found.
        source: FfmpegSource,
        /// Probe report of the accepted build.
        report: ProbeReport,
    },
    /// No usable build; show the problem and offer to provision
    /// one (or to use a compatible build the user already has).
    NeedsProvision {
        /// Why nothing usable was found.
        problem: Problem,
    },
}

/// Probe the pin, the cache, and the system, in that order, and
/// report the first usable build or the problem to present.
///
/// An explicit env pin is authoritative: if it is set and unusable,
/// that is the problem reported, rather than silently falling back
/// to a different build than the user pinned. A cached build that
/// no longer probes usable does fall through to the system, and
/// vice versa; when neither works, the system problem is reported
/// (it is the one the user recognises), unless only the cache was
/// present.
pub fn availability() -> Availability {
    if let (Ok(codec), Ok(util)) = (
        std::env::var("TELANEUTRA_AVCODEC_PATH"),
        std::env::var("TELANEUTRA_AVUTIL_PATH"),
    ) {
        return match assess(
            crate::probe_from(Path::new(&codec), Path::new(&util)),
            FfmpegSource::EnvPin,
        ) {
            Ok(report) => Availability::Ready {
                source: FfmpegSource::EnvPin,
                report,
            },
            Err(problem) => Availability::NeedsProvision { problem },
        };
    }
    let mut cache_problem = None;
    if let Some(dir) = cache_dir()
        && let Some((codec, util)) = cached_pair_in(&dir)
    {
        match assess(
            crate::probe_from(&codec, &util),
            FfmpegSource::Cache(dir.clone()),
        ) {
            Ok(report) => {
                return Availability::Ready {
                    source: FfmpegSource::Cache(dir),
                    report,
                };
            }
            Err(problem) => cache_problem = Some(problem),
        }
    }
    match assess(crate::probe_system(), FfmpegSource::System) {
        Ok(report) => Availability::Ready {
            source: FfmpegSource::System,
            report,
        },
        Err(problem) => Availability::NeedsProvision {
            // A missing system build with a broken cache is more
            // honestly reported as the broken cache.
            problem: match (&problem, cache_problem) {
                (Problem::NotFound { .. }, Some(cached)) => cached,
                _ => problem,
            },
        },
    }
}

/// Turn a probe outcome into an accepted report or a [`Problem`].
fn assess(
    probed: Result<ProbeReport, DecodeError>,
    source: FfmpegSource,
) -> Result<ProbeReport, Problem> {
    match probed {
        Ok(report) => match &report.verdict {
            LicenseVerdict::Rejected(reason) => Err(Problem::LicenseRejected {
                reason: *reason,
                license: report.license.clone(),
                configuration: report.configuration.clone(),
                source,
            }),
            LicenseVerdict::Lgpl if !report.abi_supported => Err(Problem::UnsupportedVersion {
                avcodec: report.avcodec_version,
                avutil: report.avutil_version,
                source,
            }),
            LicenseVerdict::Lgpl => Ok(report),
        },
        Err(DecodeError::LibraryNotFound { tried }) => Err(Problem::NotFound { tried }),
        Err(error) => Err(Problem::LoadFailed {
            message: error.to_string(),
            source,
        }),
    }
}

/// Root of the local FFmpeg cache, before the per-manifest
/// subdirectory. `TELANEUTRA_FFMPEG_CACHE` overrides it outright
/// (tests, portable installs); otherwise the platform cache
/// directory is used. `None` when no home/cache location is known.
pub fn cache_root() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("TELANEUTRA_FFMPEG_CACHE")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(|base| PathBuf::from(base).join("telaneutra").join("ffmpeg"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Caches")
                .join("telaneutra")
                .join("ffmpeg")
        })
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
            && !xdg.is_empty()
        {
            return Some(PathBuf::from(xdg).join("telaneutra").join("ffmpeg"));
        }
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join(".cache")
                .join("telaneutra")
                .join("ffmpeg")
        })
    }
}

/// The cache directory [`availability`] and [`crate::Ffmpeg::load`]
/// look in: the newest provisioned build under [`cache_root`], or
/// the root itself when no manifest subdirectory exists yet (a
/// manually placed pair of libraries there is honoured too).
pub fn cache_dir() -> Option<PathBuf> {
    let root = cache_root()?;
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() || cached_pair_in(&path).is_none() {
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if newest.as_ref().is_none_or(|(seen, _)| modified >= *seen) {
                newest = Some((modified, path));
            }
        }
    }
    Some(newest.map_or(root, |(_, path)| path))
}

/// The `(libavcodec, libavutil)` pair inside `dir`, if both files
/// are present under recognised sonames (newest first, matching the
/// system search). Presence only; the probe still gates use.
pub fn cached_pair_in(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let codec = probe::avcodec_candidates()
        .into_iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())?;
    let util = probe::avutil_candidates()
        .into_iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())?;
    Some((codec, util))
}

/// One file of a selective LGPL build, pinned by checksum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    /// Library file name as installed in the cache; must be a
    /// recognised `libavcodec`/`libavutil` soname for this
    /// platform, so the pair is found by the normal search and the
    /// loader resolves `libavcodec`'s dependency on the cached
    /// `libavutil` (loaded first, by exact path) instead of a
    /// system one.
    pub file_name: String,
    /// HTTPS URL to fetch the file from.
    pub url: String,
    /// Expected SHA-256 of the file bytes.
    pub sha256: [u8; 32],
}

impl Artifact {
    /// Build an artifact from a hex SHA-256 (the form release
    /// tooling publishes). `None` on malformed hex.
    pub fn from_hex(file_name: &str, url: &str, sha256_hex: &str) -> Option<Self> {
        Some(Self {
            file_name: file_name.to_owned(),
            url: url.to_owned(),
            sha256: parse_sha256_hex(sha256_hex)?,
        })
    }
}

/// One selective LGPL FFmpeg build that can be provisioned: an id
/// (the cache subdirectory name, e.g. `ffmpeg-7.1-lgpl-linux-x86_64`)
/// and exactly one `libavcodec` plus one `libavutil` artifact.
/// Release data, supplied by the caller; this crate ships no URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Cache subdirectory name for this build.
    pub id: String,
    /// The build's files; exactly one avcodec and one avutil.
    pub artifacts: Vec<Artifact>,
}

impl Manifest {
    /// Where this build installs under `cache_root`.
    pub fn install_dir(&self, cache_root: &Path) -> PathBuf {
        cache_root.join(&self.id)
    }

    /// Reject a manifest that could install anything other than the
    /// intended pair over HTTPS into a plain subdirectory.
    fn validate(&self) -> Result<(), ProvisionError> {
        let bad = |message: &str| ProvisionError::InvalidManifest {
            message: message.to_owned(),
        };
        if self.id.is_empty()
            || !self
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            || self.id.starts_with('.')
        {
            return Err(bad("manifest id must be a plain directory name"));
        }
        let codec_names = probe::avcodec_candidates();
        let util_names = probe::avutil_candidates();
        let (mut codec, mut util) = (0, 0);
        for artifact in &self.artifacts {
            if codec_names.contains(&artifact.file_name) {
                codec += 1;
            } else if util_names.contains(&artifact.file_name) {
                util += 1;
            } else {
                return Err(bad(
                    "artifact file name is not a libavcodec/libavutil soname for this platform",
                ));
            }
            if !artifact.url.starts_with("https://") {
                return Err(bad("artifact URL must be https://"));
            }
        }
        if codec != 1 || util != 1 {
            return Err(bad(
                "manifest must carry exactly one libavcodec and one libavutil",
            ));
        }
        Ok(())
    }
}

/// The user's answer to the download offer. Downloading happens
/// only on [`Consent::Granted`]; anything else fetches nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consent {
    /// The user accepted the download offer.
    Granted,
    /// The user declined (or has not been asked yet).
    Declined,
}

/// Transport seam for provisioning downloads. The caller owns HTTP
/// and TLS (its existing stack); this crate owns verification and
/// installation. Implementations stream the response body into
/// `sink` in chunks and return an error message on any failure
/// (non-2xx, network, TLS); partial bodies are fine to have
/// streamed, they are discarded unless the checksum matches.
pub trait Fetcher {
    /// Fetch `url`, streaming body bytes into `sink`.
    fn fetch(
        &mut self,
        url: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), String>;
}

impl<F> Fetcher for F
where
    F: FnMut(&str, &mut dyn FnMut(&[u8]) -> io::Result<()>) -> Result<(), String>,
{
    fn fetch(
        &mut self,
        url: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), String> {
        self(url, sink)
    }
}

/// What a provisioning attempt did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProvisionOutcome {
    /// Consent was not granted; nothing was fetched or written.
    Declined,
    /// The build was already cached and checksum-valid; nothing
    /// was fetched.
    AlreadyCached {
        /// Directory holding the cached libraries.
        dir: PathBuf,
    },
    /// The build was downloaded, verified, probed LGPL, and
    /// installed. Playback can start from it immediately.
    Installed {
        /// Directory holding the installed libraries.
        dir: PathBuf,
        /// Probe report of the installed build.
        report: ProbeReport,
    },
}

/// Why provisioning failed. In every case the cache is left as it
/// was before the attempt.
#[derive(Debug)]
#[non_exhaustive]
pub enum ProvisionError {
    /// The manifest itself is not installable (see [`Manifest`]).
    InvalidManifest {
        /// What is wrong with the manifest.
        message: String,
    },
    /// The fetcher failed (network, HTTP status, TLS, ...).
    Fetch {
        /// URL that failed.
        url: String,
        /// Fetcher error detail.
        message: String,
    },
    /// Downloaded bytes do not match the pinned SHA-256; the file
    /// was discarded, never installed.
    ChecksumMismatch {
        /// Artifact file name.
        file_name: String,
        /// Pinned SHA-256, hex.
        expected: String,
        /// SHA-256 of what was downloaded, hex.
        actual: String,
    },
    /// The downloaded, checksum-valid build still does not probe as
    /// a usable LGPL build (wrong license, ABI, or unloadable);
    /// it was removed again rather than left in the cache.
    BuildRejected {
        /// Why the build cannot be used.
        problem: Problem,
    },
    /// Local filesystem failure while installing into the cache.
    Io {
        /// Path being written.
        path: PathBuf,
        /// I/O error detail.
        message: String,
    },
}

impl fmt::Display for ProvisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidManifest { message } => {
                write!(f, "invalid FFmpeg build manifest: {message}")
            }
            Self::Fetch { url, message } => {
                write!(f, "downloading {url} failed: {message}")
            }
            Self::ChecksumMismatch {
                file_name,
                expected,
                actual,
            } => write!(
                f,
                "downloaded {file_name} does not match its pinned checksum \
                 (expected {expected}, got {actual}); it was discarded"
            ),
            Self::BuildRejected { problem } => write!(
                f,
                "the downloaded FFmpeg build can't be used: {}",
                problem.headline()
            ),
            Self::Io { path, message } => {
                write!(f, "writing {} failed: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for ProvisionError {}

/// Provision `manifest` into `cache_root` (see [`cache_root`] for
/// the platform location), downloading only with consent.
///
/// Already-cached, checksum-valid files are not refetched. Each
/// downloaded file is verified before it becomes visible under its
/// final name, and the installed pair is probed before success is
/// reported: a build that probes GPL/nonfree/unsupported is
/// removed again. On any failure the cache is left untouched.
pub fn provision(
    manifest: &Manifest,
    cache_root: &Path,
    consent: Consent,
    fetcher: &mut dyn Fetcher,
) -> Result<ProvisionOutcome, ProvisionError> {
    provision_with_probe(manifest, cache_root, consent, fetcher, &|codec, util| {
        crate::probe_from(codec, util)
    })
}

fn provision_with_probe(
    manifest: &Manifest,
    cache_root: &Path,
    consent: Consent,
    fetcher: &mut dyn Fetcher,
    probe: &dyn Fn(&Path, &Path) -> Result<ProbeReport, DecodeError>,
) -> Result<ProvisionOutcome, ProvisionError> {
    manifest.validate()?;
    if consent != Consent::Granted {
        return Ok(ProvisionOutcome::Declined);
    }
    let dir = manifest.install_dir(cache_root);
    let io_err = |path: &Path, error: io::Error| ProvisionError::Io {
        path: path.to_path_buf(),
        message: error.to_string(),
    };
    fs::create_dir_all(&dir).map_err(|e| io_err(&dir, e))?;

    // Files installed by this attempt, for rollback. Pre-existing
    // checksum-valid files are kept whatever happens later.
    let mut installed: Vec<PathBuf> = Vec::new();
    let mut fetched_any = false;
    let attempt = (|| -> Result<ProbeReport, ProvisionError> {
        for artifact in &manifest.artifacts {
            let target = dir.join(&artifact.file_name);
            if file_matches(&target, &artifact.sha256) {
                continue;
            }
            fetched_any = true;
            download_verified(artifact, &target, fetcher)?;
            installed.push(target);
        }
        let (codec, util) = cached_pair_in(&dir).ok_or_else(|| ProvisionError::Io {
            path: dir.clone(),
            message: "installed libraries not found after download".to_owned(),
        })?;
        assess(probe(&codec, &util), FfmpegSource::Cache(dir.clone()))
            .map_err(|problem| ProvisionError::BuildRejected { problem })
    })();
    match attempt {
        Ok(report) if fetched_any => Ok(ProvisionOutcome::Installed { dir, report }),
        Ok(_) => Ok(ProvisionOutcome::AlreadyCached { dir }),
        Err(error) => {
            for path in &installed {
                let _ = fs::remove_file(path);
            }
            Err(error)
        }
    }
}

/// Stream one artifact to a temporary sibling file, hashing as it
/// arrives, and rename it into place only on checksum match.
fn download_verified(
    artifact: &Artifact,
    target: &Path,
    fetcher: &mut dyn Fetcher,
) -> Result<(), ProvisionError> {
    let tmp = target.with_extension("part");
    let result = (|| -> Result<(), ProvisionError> {
        let mut file = fs::File::create(&tmp).map_err(|e| ProvisionError::Io {
            path: tmp.clone(),
            message: e.to_string(),
        })?;
        let mut hasher = Sha256::new();
        let mut sink = |chunk: &[u8]| -> io::Result<()> {
            hasher.update(chunk);
            file.write_all(chunk)
        };
        fetcher
            .fetch(&artifact.url, &mut sink)
            .map_err(|message| ProvisionError::Fetch {
                url: artifact.url.clone(),
                message,
            })?;
        file.sync_all().map_err(|e| ProvisionError::Io {
            path: tmp.clone(),
            message: e.to_string(),
        })?;
        drop(file);
        let actual = hasher.finish();
        if actual != artifact.sha256 {
            return Err(ProvisionError::ChecksumMismatch {
                file_name: artifact.file_name.clone(),
                expected: to_hex(&artifact.sha256),
                actual: to_hex(&actual),
            });
        }
        fs::rename(&tmp, target).map_err(|e| ProvisionError::Io {
            path: target.to_path_buf(),
            message: e.to_string(),
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Whether `path` exists and hashes to `expected`.
fn file_matches(path: &Path, expected: &[u8; 32]) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    sha256(&bytes) == *expected
}

/// SHA-256 of `bytes`, hex-encoded. Exposed for release tooling and
/// diagnostics that need to pin or compare a build.
pub fn sha256_hex(bytes: &[u8]) -> String {
    to_hex(&sha256(bytes))
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finish()
}

fn to_hex(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn parse_sha256_hex(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in hex.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let text = std::str::from_utf8(pair).ok()?;
        out[i] = u8::from_str_radix(text, 16).ok()?;
    }
    Some(out)
}

/// SHA-256 (FIPS 180-4), implemented here so provisioning needs no
/// new dependency. Streaming: feed chunks with `update`, read the
/// digest with `finish`. Verified against the standard test
/// vectors in this module's tests.
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buffer: [0; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }
        while data.len() >= 64 {
            let (block, rest) = data.split_at(64);
            let mut owned = [0u8; 64];
            owned.copy_from_slice(block);
            self.compress(&owned);
            data = rest;
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finish(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buffer_len != 56 {
            self.update(&[0]);
        }
        // Append the length without counting it in total_len.
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let big_s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(big_s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let big_s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = big_s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (word, add) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *word = word.wrapping_add(add);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::rc::Rc;

    #[test]
    fn sha256_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 56-byte FIPS vector: exercises the padding boundary.
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Streaming in odd chunks matches one-shot.
        let mut hasher = Sha256::new();
        for chunk in b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq".chunks(7) {
            hasher.update(chunk);
        }
        assert_eq!(
            to_hex(&hasher.finish()),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    fn temp_root(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("telaneutra-provision-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_manifest(codec_bytes: &[u8], util_bytes: &[u8]) -> Manifest {
        Manifest {
            id: "ffmpeg-test-lgpl".to_owned(),
            artifacts: vec![
                Artifact {
                    file_name: probe::avcodec_candidates()[0].clone(),
                    url: "https://example.invalid/avcodec".to_owned(),
                    sha256: sha256(codec_bytes),
                },
                Artifact {
                    file_name: probe::avutil_candidates()[0].clone(),
                    url: "https://example.invalid/avutil".to_owned(),
                    sha256: sha256(util_bytes),
                },
            ],
        }
    }

    fn lgpl_report() -> ProbeReport {
        ProbeReport {
            avcodec_version: (61, 0, 0),
            avutil_version: (59, 0, 0),
            configuration: "--disable-encoders --enable-shared".to_owned(),
            license: "LGPL version 2.1 or later".to_owned(),
            verdict: LicenseVerdict::Lgpl,
            abi_supported: true,
            decoders: Vec::new(),
        }
    }

    fn gpl_report() -> ProbeReport {
        ProbeReport {
            verdict: LicenseVerdict::Rejected(LicenseRejection::Gpl),
            configuration: "--enable-gpl --enable-libx264".to_owned(),
            license: "GPL version 2 or later".to_owned(),
            ..lgpl_report()
        }
    }

    /// Fake transport: serves canned bytes per URL, counts fetches.
    fn fake_fetcher(bodies: HashMap<String, Vec<u8>>, calls: Rc<Cell<usize>>) -> impl Fetcher {
        move |url: &str, sink: &mut dyn FnMut(&[u8]) -> io::Result<()>| {
            calls.set(calls.get() + 1);
            let body = bodies.get(url).ok_or_else(|| format!("404 for {url}"))?;
            // Stream in small chunks, like a real transport.
            for chunk in body.chunks(3) {
                sink(chunk).map_err(|e| e.to_string())?;
            }
            Ok(())
        }
    }

    fn bodies_for(manifest: &Manifest, codec: &[u8], util: &[u8]) -> HashMap<String, Vec<u8>> {
        HashMap::from([
            (manifest.artifacts[0].url.clone(), codec.to_vec()),
            (manifest.artifacts[1].url.clone(), util.to_vec()),
        ])
    }

    #[test]
    fn declined_fetches_and_writes_nothing() {
        let root = temp_root("declined");
        let manifest = fake_manifest(b"codec", b"util");
        let calls = Rc::new(Cell::new(0));
        let mut fetcher = fake_fetcher(bodies_for(&manifest, b"codec", b"util"), calls.clone());
        let outcome = provision_with_probe(
            &manifest,
            &root,
            Consent::Declined,
            &mut fetcher,
            &|_, _| Ok(lgpl_report()),
        )
        .unwrap();
        assert_eq!(outcome, ProvisionOutcome::Declined);
        assert_eq!(calls.get(), 0, "no consent, no download");
        assert!(!manifest.install_dir(&root).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn granted_downloads_verifies_installs_and_caches() {
        let root = temp_root("granted");
        let manifest = fake_manifest(b"codec-bytes", b"util-bytes");
        let calls = Rc::new(Cell::new(0));
        let mut fetcher = fake_fetcher(
            bodies_for(&manifest, b"codec-bytes", b"util-bytes"),
            calls.clone(),
        );
        let outcome =
            provision_with_probe(&manifest, &root, Consent::Granted, &mut fetcher, &|_, _| {
                Ok(lgpl_report())
            })
            .unwrap();
        let dir = manifest.install_dir(&root);
        assert_eq!(
            outcome,
            ProvisionOutcome::Installed {
                dir: dir.clone(),
                report: lgpl_report()
            }
        );
        assert_eq!(calls.get(), 2);
        let (codec, util) = cached_pair_in(&dir).expect("pair installed");
        assert_eq!(fs::read(codec).unwrap(), b"codec-bytes");
        assert_eq!(fs::read(util).unwrap(), b"util-bytes");

        // Second run: cache is checksum-valid, nothing refetched.
        let outcome =
            provision_with_probe(&manifest, &root, Consent::Granted, &mut fetcher, &|_, _| {
                Ok(lgpl_report())
            })
            .unwrap();
        assert_eq!(outcome, ProvisionOutcome::AlreadyCached { dir });
        assert_eq!(calls.get(), 2, "cached build must not refetch");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn checksum_mismatch_discards_and_leaves_cache_untouched() {
        let root = temp_root("checksum");
        let manifest = fake_manifest(b"codec-bytes", b"util-bytes");
        let calls = Rc::new(Cell::new(0));
        // Server (or attacker) sends different bytes than pinned.
        let mut fetcher = fake_fetcher(
            bodies_for(&manifest, b"tampered!!!", b"util-bytes"),
            calls.clone(),
        );
        let error =
            provision_with_probe(&manifest, &root, Consent::Granted, &mut fetcher, &|_, _| {
                Ok(lgpl_report())
            })
            .unwrap_err();
        assert!(
            matches!(error, ProvisionError::ChecksumMismatch { .. }),
            "got {error:?}"
        );
        let dir = manifest.install_dir(&root);
        assert!(cached_pair_in(&dir).is_none(), "nothing installed");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            0,
            "no partial or .part files left behind"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fetch_failure_rolls_back_partial_install() {
        let root = temp_root("fetch-fail");
        let manifest = fake_manifest(b"codec-bytes", b"util-bytes");
        let calls = Rc::new(Cell::new(0));
        // avcodec downloads fine, avutil 404s: the installed avcodec
        // must be rolled back so the cache never holds half a build.
        let mut bodies = bodies_for(&manifest, b"codec-bytes", b"util-bytes");
        bodies.remove(&manifest.artifacts[1].url);
        let mut fetcher = fake_fetcher(bodies, calls.clone());
        let error =
            provision_with_probe(&manifest, &root, Consent::Granted, &mut fetcher, &|_, _| {
                Ok(lgpl_report())
            })
            .unwrap_err();
        assert!(
            matches!(error, ProvisionError::Fetch { .. }),
            "got {error:?}"
        );
        let dir = manifest.install_dir(&root);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn downloaded_gpl_build_is_refused_and_removed() {
        let root = temp_root("gpl-download");
        let manifest = fake_manifest(b"codec-bytes", b"util-bytes");
        let calls = Rc::new(Cell::new(0));
        let mut fetcher = fake_fetcher(
            bodies_for(&manifest, b"codec-bytes", b"util-bytes"),
            calls.clone(),
        );
        // Checksums match, but the build itself probes GPL: refuse
        // and remove, exactly like a GPL system build.
        let error =
            provision_with_probe(&manifest, &root, Consent::Granted, &mut fetcher, &|_, _| {
                Ok(gpl_report())
            })
            .unwrap_err();
        assert!(
            matches!(
                error,
                ProvisionError::BuildRejected {
                    problem: Problem::LicenseRejected {
                        reason: LicenseRejection::Gpl,
                        ..
                    }
                }
            ),
            "got {error:?}"
        );
        let dir = manifest.install_dir(&root);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn manifest_validation_rejects_unsafe_builds() {
        let root = temp_root("manifest");
        let calls = Rc::new(Cell::new(0));
        let mut fetcher = fake_fetcher(HashMap::new(), calls.clone());
        let probe = &|_: &Path, _: &Path| Ok(lgpl_report());

        let mut http = fake_manifest(b"c", b"u");
        http.artifacts[0].url = "http://example.invalid/avcodec".to_owned();
        assert!(matches!(
            provision_with_probe(&http, &root, Consent::Granted, &mut fetcher, probe),
            Err(ProvisionError::InvalidManifest { .. })
        ));

        let mut stray = fake_manifest(b"c", b"u");
        stray.artifacts[1].file_name = "libx264.so".to_owned();
        assert!(matches!(
            provision_with_probe(&stray, &root, Consent::Granted, &mut fetcher, probe),
            Err(ProvisionError::InvalidManifest { .. })
        ));

        let mut escape = fake_manifest(b"c", b"u");
        escape.id = "../outside".to_owned();
        assert!(matches!(
            provision_with_probe(&escape, &root, Consent::Granted, &mut fetcher, probe),
            Err(ProvisionError::InvalidManifest { .. })
        ));
        assert_eq!(calls.get(), 0, "invalid manifests fetch nothing");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gpl_problem_explains_itself_in_plain_language() {
        let problem = Problem::LicenseRejected {
            reason: LicenseRejection::Gpl,
            license: "GPL version 2 or later".to_owned(),
            configuration: "--enable-gpl".to_owned(),
            source: FfmpegSource::System,
        };
        assert!(!problem.headline().contains("refusing"));
        let text = problem.explanation();
        assert!(text.contains("most distributions ship FFmpeg this way"));
        assert!(text.contains("download a small LGPL FFmpeg build"));
        assert!(text.contains("verified by checksum"));
        assert!(text.contains("nothing installed system-wide"));
    }

    #[test]
    fn assess_maps_probe_outcomes() {
        assert!(assess(Ok(lgpl_report()), FfmpegSource::System).is_ok());
        assert!(matches!(
            assess(Ok(gpl_report()), FfmpegSource::System),
            Err(Problem::LicenseRejected {
                reason: LicenseRejection::Gpl,
                ..
            })
        ));
        assert!(matches!(
            assess(
                Err(DecodeError::LibraryNotFound { tried: vec![] }),
                FfmpegSource::System
            ),
            Err(Problem::NotFound { .. })
        ));
    }
}
