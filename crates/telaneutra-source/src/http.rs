//! HTTP range reader (debrid / direct-link streaming).
//!
//! - Probes length with `Range: bytes=0-0` (some CDNs reject `HEAD`).
//! - Validates every `206` against its `Content-Range` and the probed
//!   total: a length change mid-stream is a protocol error, never silently
//!   served (the URL now points at a different resource).
//! - Retries transport failures and 408/429/5xx with exponential backoff,
//!   honouring `Retry-After` (capped).
//! - On 403/410 (expired debrid link) calls the [`Reunrestrict`] hook for a
//!   fresh URL and retries; refresh is single-flight so concurrent readers
//!   do not stampede the debrid API.
//! - Servers that ignore `Range` (200) are handled by stream-skipping up
//!   to a configured budget, beyond which reads fail with
//!   [`SourceError::RangeUnsupported`] instead of re-downloading the file.
//! - Small reads are served from a read-ahead window: a miss fetches
//!   256 KiB, doubling on each sequential refill up to 1 MiB (both
//!   bounds configurable), so a demuxer walking a cluster in small
//!   steps costs one GET per window instead of one GET per step. A
//!   few windows are retained so head/tail probing does not evict the
//!   playback window; reads at least one window large bypass the
//!   cache and fetch exactly what was asked for.

use std::collections::VecDeque;
use std::io::Read;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use crate::error::{Result, SourceError, is_retryable_status};
use crate::range::RangeReader;

/// Produces a fresh URL when the current one expires (403/410).
/// Implementations typically call the debrid provider's unrestrict API.
pub trait Reunrestrict: Send + Sync {
    fn reunrestrict(&self, stale_url: &str, status: u16) -> Result<String>;
}

impl<F> Reunrestrict for F
where
    F: Fn(&str, u16) -> Result<String> + Send + Sync,
{
    fn reunrestrict(&self, stale_url: &str, status: u16) -> Result<String> {
        self(stale_url, status)
    }
}

/// Sleep function, injectable so retry tests are deterministic and fast.
pub type Sleeper = Arc<dyn Fn(Duration) + Send + Sync>;

#[derive(Clone)]
pub struct HttpConfig {
    /// Retries after the first attempt for retryable failures.
    pub max_retries: u32,
    /// Re-unrestrict attempts per read before giving up.
    pub max_reunrestrict: u32,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    /// Cap applied to server-provided `Retry-After`.
    pub retry_after_max: Duration,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub max_redirects: u32,
    pub user_agent: String,
    /// Extra headers sent on every request (e.g. provider auth).
    pub headers: Vec<(String, String)>,
    /// Max bytes to stream-discard when a server ignores `Range`.
    pub max_skip_bytes: u64,
    /// First read-ahead window fetched on a small-read miss, and the
    /// size a non-sequential miss resets to. `0` (or a zero max)
    /// disables read-ahead: every read fetches exactly its bytes.
    pub read_ahead_min_bytes: usize,
    /// Read-ahead ceiling: the window doubles on each sequential
    /// refill until it reaches this size. Retained windows are
    /// bounded by a small multiple of it (see `MAX_WINDOWS`).
    pub read_ahead_max_bytes: usize,
    pub sleeper: Sleeper,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            max_retries: 4,
            max_reunrestrict: 2,
            backoff_base: Duration::from_millis(200),
            backoff_max: Duration::from_secs(5),
            retry_after_max: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(30),
            max_redirects: 10,
            user_agent: "telaneutra/0.1".to_string(),
            headers: Vec::new(),
            max_skip_bytes: 64 * 1024 * 1024,
            read_ahead_min_bytes: 256 * 1024,
            read_ahead_max_bytes: 1024 * 1024,
            sleeper: Arc::new(std::thread::sleep),
        }
    }
}

impl std::fmt::Debug for HttpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpConfig")
            .field("max_retries", &self.max_retries)
            .field("max_reunrestrict", &self.max_reunrestrict)
            .field("backoff_base", &self.backoff_base)
            .field("backoff_max", &self.backoff_max)
            .field("max_skip_bytes", &self.max_skip_bytes)
            .field("read_ahead_min_bytes", &self.read_ahead_min_bytes)
            .field("read_ahead_max_bytes", &self.read_ahead_max_bytes)
            .finish_non_exhaustive()
    }
}

impl HttpConfig {
    /// Normalised read-ahead bounds, or `None` when disabled. A max
    /// below the min is raised to the min rather than silently
    /// disabling the window the caller asked for.
    fn read_ahead_bounds(&self) -> Option<(usize, usize)> {
        if self.read_ahead_min_bytes == 0 || self.read_ahead_max_bytes == 0 {
            return None;
        }
        Some((
            self.read_ahead_min_bytes,
            self.read_ahead_max_bytes.max(self.read_ahead_min_bytes),
        ))
    }
}

/// Exponential backoff for retry `attempt` (0-based), capped. Pure.
pub fn backoff_delay(config: &HttpConfig, attempt: u32) -> Duration {
    let factor = 1u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX);
    config
        .backoff_base
        .saturating_mul(factor)
        .min(config.backoff_max)
}

pub(crate) fn validate_http_url(url: &str) -> Result<()> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| SourceError::InvalidSource(format!("not an http(s) url: {url}")))?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() || url.chars().any(|c| c.is_control() || c == ' ') {
        return Err(SourceError::InvalidSource(format!("malformed url: {url}")));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ContentRange {
    start: Option<u64>,
    end: Option<u64>,
    total: Option<u64>,
}

/// Parses `bytes <start>-<end>/<total|*>` and `bytes */<total>`.
fn parse_content_range(value: &str) -> Option<ContentRange> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let total = if total == "*" {
        None
    } else {
        Some(total.parse().ok()?)
    };
    if range == "*" {
        return Some(ContentRange {
            start: None,
            end: None,
            total,
        });
    }
    let (start, end) = range.split_once('-')?;
    Some(ContentRange {
        start: Some(start.parse().ok()?),
        end: Some(end.parse().ok()?),
        total,
    })
}

struct State {
    url: String,
    len: Option<u64>,
    ranges_supported: bool,
}

/// Retained read-ahead windows. Head, tail and the playback position
/// are the live set in practice; four leaves one spare for a seek
/// target without retaining unbounded history. Worst-case retention
/// is `MAX_WINDOWS * read_ahead_max_bytes` (4 MiB by default).
const MAX_WINDOWS: usize = 4;

struct Window {
    start: u64,
    bytes: Arc<[u8]>,
    /// Size asked for, before EOF/server capping shortened it:
    /// the base the next sequential window doubles from.
    requested: usize,
}

impl Window {
    fn end(&self) -> u64 {
        self.start + self.bytes.len() as u64
    }

    fn contains(&self, offset: u64) -> bool {
        offset >= self.start && offset < self.end()
    }
}

#[derive(Default)]
struct ReadAhead {
    /// Least-recently-used first.
    windows: VecDeque<Window>,
    /// End of the last window consumed to its boundary; a miss
    /// exactly there is the sequential refill that grows the window.
    sequential_end: Option<u64>,
    /// Size of the window that ended at `sequential_end`.
    last_window_bytes: usize,
}

impl ReadAhead {
    /// Window size for a miss at `offset`: double the previous
    /// window (capped) when the reader walked sequentially into
    /// this miss, otherwise restart at the minimum so a seek or a
    /// probe does not pull a megabyte it may never read.
    fn window_bytes(&self, offset: u64, bounds: (usize, usize)) -> usize {
        let (min, max) = bounds;
        // A retained window ending exactly here is the strongest
        // sequential signal and survives head/tail interleaving
        // overwriting `sequential_end`; that field covers the
        // evicted-window and large-read cases.
        let previous = self
            .windows
            .iter()
            .find(|w| w.end() == offset)
            .map(|w| w.requested)
            .or_else(|| {
                (self.sequential_end == Some(offset) && self.last_window_bytes > 0)
                    .then_some(self.last_window_bytes)
            });
        match previous {
            Some(previous) => previous.saturating_mul(2).clamp(min, max),
            None => min,
        }
    }

    fn lookup(&mut self, offset: u64) -> Option<Window> {
        let index = self.windows.iter().position(|w| w.contains(offset))?;
        let window = self.windows.remove(index)?;
        let hit = Window {
            start: window.start,
            bytes: window.bytes.clone(),
            requested: window.requested,
        };
        self.windows.push_back(window);
        Some(hit)
    }

    fn insert(&mut self, start: u64, bytes: Arc<[u8]>, requested: usize) {
        self.sequential_end = Some(start + bytes.len() as u64);
        self.last_window_bytes = requested;
        // A refetch of the same range replaces the stale copy;
        // merely overlapping windows (concurrent misses) are both
        // kept, bounded by the LRU cap, so neither evicts the
        // other's head region.
        self.windows.retain(|w| w.start != start);
        self.windows.push_back(Window {
            start,
            bytes,
            requested,
        });
        while self.windows.len() > MAX_WINDOWS {
            self.windows.pop_front();
        }
    }

    fn clear(&mut self) {
        self.windows.clear();
        self.sequential_end = None;
        self.last_window_bytes = 0;
    }
}

pub struct HttpRangeReader {
    agent: ureq::Agent,
    config: HttpConfig,
    hook: Option<Arc<dyn Reunrestrict>>,
    state: RwLock<State>,
    refresh_lock: Mutex<()>,
    read_ahead: Mutex<ReadAhead>,
}

impl std::fmt::Debug for HttpRangeReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRangeReader")
            .field("url", &self.url())
            .field("len", &self.len())
            .field("ranges_supported", &self.ranges_supported())
            .finish_non_exhaustive()
    }
}

struct Fetched {
    bytes: Vec<u8>,
    total: Option<u64>,
    ranges_supported: bool,
}

impl HttpRangeReader {
    pub fn open(
        url: impl Into<String>,
        config: HttpConfig,
        hook: Option<Arc<dyn Reunrestrict>>,
    ) -> Result<Self> {
        let url = url.into();
        validate_http_url(&url)?;
        let agent_config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(config.max_redirects)
            .user_agent(&config.user_agent)
            .timeout_connect(Some(config.connect_timeout))
            .timeout_per_read(Some(config.read_timeout))
            .build();
        let reader = Self {
            agent: ureq::Agent::new_with_config(agent_config),
            config,
            hook,
            state: RwLock::new(State {
                url,
                len: None,
                ranges_supported: true,
            }),
            refresh_lock: Mutex::new(()),
            read_ahead: Mutex::new(ReadAhead::default()),
        };
        // Probe: one byte (or 416 for an empty file) reveals the total.
        let fetched = reader.fetch_range(0, 1)?;
        let total = fetched
            .total
            .ok_or_else(|| SourceError::Protocol("server did not report a total length".into()))?;
        {
            let mut st = reader.state.write().unwrap_or_else(|e| e.into_inner());
            st.len = Some(total);
            st.ranges_supported = fetched.ranges_supported;
        }
        Ok(reader)
    }

    pub fn url(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .url
            .clone()
    }

    pub fn ranges_supported(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .ranges_supported
    }

    /// Single-flight URL refresh: if another thread already replaced the
    /// stale URL, reuse theirs instead of calling the hook again.
    fn refresh_url(&self, stale: &str, status: u16) -> Result<String> {
        let _guard = self.refresh_lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            if st.url != stale {
                return Ok(st.url.clone());
            }
        }
        let hook = self.hook.as_ref().ok_or(SourceError::Http { status })?;
        let fresh = hook.reunrestrict(stale, status).map_err(|err| match err {
            SourceError::Reunrestrict { .. } => err,
            other => SourceError::Reunrestrict {
                status,
                message: other.to_string(),
            },
        })?;
        validate_http_url(&fresh).map_err(|err| SourceError::Reunrestrict {
            status,
            message: err.to_string(),
        })?;
        {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.url = fresh.clone();
        }
        // The fresh URL is only validated by total length; cached
        // windows came from the stale one and must not outlive it.
        self.read_ahead
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        Ok(fresh)
    }

    fn sleep_before_retry(&self, attempt: u32, retry_after: Option<Duration>) {
        let delay = match retry_after {
            Some(d) => d.min(self.config.retry_after_max),
            None => backoff_delay(&self.config, attempt),
        };
        if !delay.is_zero() {
            (self.config.sleeper)(delay);
        }
    }

    /// Fetches up to `want` bytes starting at `start`. Returns fewer only
    /// at EOF or when the server caps the range end; empty means EOF.
    fn fetch_range(&self, start: u64, want: usize) -> Result<Fetched> {
        let end = start.saturating_add(want as u64).saturating_sub(1);
        let mut attempt: u32 = 0;
        let mut reunrestricts: u32 = 0;
        loop {
            let (url, known_len) = {
                let st = self.state.read().unwrap_or_else(|e| e.into_inner());
                (st.url.clone(), st.len)
            };
            let mut request = self
                .agent
                .get(&url)
                .header("Range", format!("bytes={start}-{end}"));
            for (name, value) in &self.config.headers {
                request = request.header(name.as_str(), value.as_str());
            }
            let mut response = match request.call() {
                Ok(resp) => resp,
                Err(err) => {
                    let source_err = classify_ureq_error(err);
                    if source_err.is_retryable() && attempt < self.config.max_retries {
                        self.sleep_before_retry(attempt, None);
                        attempt += 1;
                        continue;
                    }
                    return Err(source_err);
                }
            };
            let status = response.status().as_u16();
            match status {
                206 => {
                    let header = header_str(response.headers(), "content-range")
                        .ok_or_else(|| SourceError::Protocol("206 without Content-Range".into()))?;
                    let range = parse_content_range(&header).ok_or_else(|| {
                        SourceError::Protocol(format!("malformed Content-Range: {header}"))
                    })?;
                    let (rstart, rend) = match (range.start, range.end) {
                        (Some(s), Some(e)) if s == start && e >= s && e <= end => (s, e),
                        _ => {
                            return Err(SourceError::Protocol(format!(
                                "Content-Range {header} does not match request bytes={start}-{end}"
                            )));
                        }
                    };
                    if let (Some(total), Some(known)) = (range.total, known_len)
                        && total != known
                    {
                        return Err(SourceError::Protocol(format!(
                            "total length changed: {known} -> {total}"
                        )));
                    }
                    let expected = (rend - rstart + 1) as usize;
                    match read_body(&mut response, expected + 1) {
                        Ok(bytes) if bytes.len() == expected => {
                            return Ok(Fetched {
                                bytes,
                                total: range.total.or(known_len),
                                ranges_supported: true,
                            });
                        }
                        Ok(bytes) if bytes.len() > expected => {
                            return Err(SourceError::Protocol(
                                "body longer than Content-Range".into(),
                            ));
                        }
                        Ok(_) | Err(_) if attempt < self.config.max_retries => {
                            // Short/truncated body: retryable.
                            self.sleep_before_retry(attempt, None);
                            attempt += 1;
                            continue;
                        }
                        Ok(bytes) => {
                            return Err(SourceError::Transport(format!(
                                "short body: {} of {expected} bytes",
                                bytes.len()
                            )));
                        }
                        Err(err) => return Err(err),
                    }
                }
                200 => {
                    // Range ignored. A length mismatch against the probed
                    // total means this URL no longer serves our file
                    // (error page, different resource): refuse it.
                    let total = header_str(response.headers(), "content-length")
                        .and_then(|v| v.parse::<u64>().ok());
                    if let (Some(total), Some(known)) = (total, known_len)
                        && total != known
                    {
                        return Err(SourceError::Protocol(format!(
                            "total length changed: {known} -> {total}"
                        )));
                    }
                    if start > self.config.max_skip_bytes {
                        return Err(SourceError::RangeUnsupported);
                    }
                    match skip_and_read(&mut response, start, want) {
                        Ok(bytes) => {
                            return Ok(Fetched {
                                bytes,
                                total: total.or(known_len),
                                ranges_supported: false,
                            });
                        }
                        Err(err) if attempt < self.config.max_retries => {
                            let _ = err;
                            self.sleep_before_retry(attempt, None);
                            attempt += 1;
                            continue;
                        }
                        Err(err) => return Err(err),
                    }
                }
                403 | 410 => {
                    if self.hook.is_some() && reunrestricts < self.config.max_reunrestrict {
                        reunrestricts += 1;
                        self.refresh_url(&url, status)?;
                        continue;
                    }
                    return Err(SourceError::Http { status });
                }
                416 => {
                    let total = header_str(response.headers(), "content-range")
                        .and_then(|v| parse_content_range(&v))
                        .and_then(|r| r.total);
                    match total {
                        Some(total) if start >= total => {
                            return Ok(Fetched {
                                bytes: Vec::new(),
                                total: Some(total),
                                ranges_supported: true,
                            });
                        }
                        _ => {
                            return Err(SourceError::Protocol(format!(
                                "416 for in-range request bytes={start}-{end}"
                            )));
                        }
                    }
                }
                status if is_retryable_status(status) => {
                    if attempt < self.config.max_retries {
                        let retry_after = header_str(response.headers(), "retry-after")
                            .and_then(|v| v.parse::<u64>().ok())
                            .map(Duration::from_secs);
                        self.sleep_before_retry(attempt, retry_after);
                        attempt += 1;
                        continue;
                    }
                    return Err(SourceError::Http { status });
                }
                status => return Err(SourceError::Http { status }),
            }
        }
    }
}

fn header_str(headers: &ureq::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

fn read_body(response: &mut ureq::http::Response<ureq::Body>, limit: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(limit as u64)
        .read_to_end(&mut buf)
        .map_err(|e| SourceError::Transport(e.to_string()))?;
    Ok(buf)
}

fn skip_and_read(
    response: &mut ureq::http::Response<ureq::Body>,
    skip: u64,
    want: usize,
) -> Result<Vec<u8>> {
    let mut reader = response.body_mut().as_reader();
    let mut remaining = skip;
    let mut scratch = [0u8; 8192];
    while remaining > 0 {
        let step = remaining.min(scratch.len() as u64) as usize;
        let n = reader
            .read(&mut scratch[..step])
            .map_err(|e| SourceError::Transport(e.to_string()))?;
        if n == 0 {
            return Ok(Vec::new()); // EOF before the requested offset
        }
        remaining -= n as u64;
    }
    let mut buf = Vec::new();
    reader
        .take(want as u64)
        .read_to_end(&mut buf)
        .map_err(|e| SourceError::Transport(e.to_string()))?;
    Ok(buf)
}

fn classify_ureq_error(err: ureq::Error) -> SourceError {
    match err {
        ureq::Error::StatusCode(status) => SourceError::Http { status },
        ureq::Error::BadUri(msg) => SourceError::InvalidSource(msg),
        ureq::Error::Http(err) => SourceError::Protocol(err.to_string()),
        other => SourceError::Transport(other.to_string()),
    }
}

impl RangeReader for HttpRangeReader {
    fn len(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len
            .unwrap_or(0)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let len = self.len();
        if buf.is_empty() || offset >= len {
            return Ok(0);
        }
        let want = buf.len().min((len - offset) as usize);
        let bounds = self.config.read_ahead_bounds();
        let mut filled = 0usize;
        while filled < want {
            let pos = offset + filled as u64;
            let remaining = want - filled;
            if let Some(bounds) = bounds {
                // Cache hit: serve without a GET. The lock is only
                // held for the lookup; the copy runs on the Arc.
                let hit = self
                    .read_ahead
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .lookup(pos);
                if let Some(window) = hit {
                    let from = (pos - window.start) as usize;
                    let n = (window.bytes.len() - from).min(remaining);
                    buf[filled..filled + n].copy_from_slice(&window.bytes[from..from + n]);
                    filled += n;
                    if from + n == window.bytes.len() {
                        // Consumed to the window boundary: the miss
                        // that follows is a sequential refill, so it
                        // may grow. Record it here, where the
                        // boundary was actually reached by reading.
                        let mut ahead = self.read_ahead.lock().unwrap_or_else(|e| e.into_inner());
                        ahead.sequential_end = Some(window.end());
                        ahead.last_window_bytes = window.requested.clamp(bounds.0, bounds.1);
                    }
                    continue;
                }
            }
            // Miss. A read at least one minimum window large already
            // amortises its GET, so fetch it exactly and retain
            // nothing; a small read fetches a whole window and
            // retains the tail for the steps that follow. The fetch
            // runs outside the cache lock, so a slow window never
            // blocks hits on other windows; two threads missing the
            // same range may both fetch it, which the next insert
            // deduplicates.
            let window_bytes = match bounds {
                Some(bounds) if remaining < bounds.0 => Some(
                    self.read_ahead
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .window_bytes(pos, bounds),
                ),
                _ => None,
            };
            let fetch_len = match window_bytes {
                Some(window) => window.max(remaining).min((len - pos) as usize),
                None => remaining,
            };
            let fetched = self.fetch_range(pos, fetch_len)?;
            if fetched.bytes.is_empty() {
                break;
            }
            let n = fetched.bytes.len().min(remaining);
            buf[filled..filled + n].copy_from_slice(&fetched.bytes[..n]);
            filled += n;
            if !fetched.ranges_supported {
                let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
                st.ranges_supported = false;
            }
            if let Some(window) = window_bytes {
                // Retain even a server-capped short window: its
                // bytes are already paid for, and the refill at its
                // end still counts as sequential.
                self.read_ahead
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(pos, Arc::from(fetched.bytes.into_boxed_slice()), window);
            } else if let Some(bounds) = bounds {
                // A large exact read proves sequential consumption
                // just as a window does: the small read after it
                // starts at the ceiling instead of the minimum.
                let mut ahead = self.read_ahead.lock().unwrap_or_else(|e| e.into_inner());
                ahead.sequential_end = Some(pos + fetched.bytes.len() as u64);
                ahead.last_window_bytes = bounds.1;
            }
        }
        Ok(filled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type Handler = Arc<dyn Fn(&str, &str) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync>;

    /// Scripted loopback HTTP server: `handler(path, range_header)`.
    /// Returns (base_url, request_log).
    fn serve(handler: Handler, connections: usize) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let log_thread = log.clone();
        std::thread::spawn(move || {
            for _ in 0..connections {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                let _ = reader.read_line(&mut request_line);
                let mut range = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("range:") {
                        range = v.trim().to_string();
                    }
                }
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                log_thread
                    .lock()
                    .unwrap()
                    .push(format!("{path} range={range}"));
                let (status, headers, body) = handler(&path, &range);
                let mut stream = stream;
                let mut head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), log)
    }

    fn range_handler(data: Vec<u8>) -> Handler {
        Arc::new(move |_path, range| {
            let total = data.len() as u64;
            let spec = range.strip_prefix("bytes=").unwrap_or("0-0");
            let (start, end) = spec.split_once('-').unwrap();
            let start: u64 = start.parse().unwrap();
            let end: u64 = end.parse::<u64>().unwrap().min(total - 1);
            let body = data[start as usize..=end as usize].to_vec();
            (
                206,
                vec![(
                    "Content-Range".to_string(),
                    format!("bytes {start}-{end}/{total}"),
                )],
                body,
            )
        })
    }

    fn recording_sleeper() -> (Sleeper, Arc<Mutex<Vec<Duration>>>) {
        let delays = Arc::new(Mutex::new(Vec::new()));
        let recorded = delays.clone();
        (Arc::new(move |d| recorded.lock().unwrap().push(d)), delays)
    }

    fn test_config() -> (HttpConfig, Arc<Mutex<Vec<Duration>>>) {
        let (sleeper, delays) = recording_sleeper();
        (
            HttpConfig {
                sleeper,
                // Exact-range tests pin one GET per read; the
                // read-ahead tests opt back into the default window.
                read_ahead_min_bytes: 0,
                ..HttpConfig::default()
            },
            delays,
        )
    }

    fn read_ahead_config() -> HttpConfig {
        let (sleeper, _) = recording_sleeper();
        HttpConfig {
            sleeper,
            ..HttpConfig::default()
        }
    }

    fn big_data(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    fn data() -> Vec<u8> {
        (0..10_000u32).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn probe_and_range_reads() {
        let (base, log) = serve(range_handler(data()), 3);
        let (config, _) = test_config();
        let reader = HttpRangeReader::open(format!("{base}/file.mkv"), config, None).unwrap();
        assert_eq!(reader.len(), 10_000);
        assert!(reader.ranges_supported());
        let mut buf = [0u8; 100];
        assert_eq!(reader.read_at(5_000, &mut buf).unwrap(), 100);
        assert_eq!(&buf[..], &data()[5_000..5_100]);
        // Short read at EOF, no request past EOF.
        assert_eq!(reader.read_at(9_990, &mut buf).unwrap(), 10);
        assert_eq!(reader.read_at(10_000, &mut buf).unwrap(), 0);
        let log = log.lock().unwrap();
        assert_eq!(
            *log,
            vec![
                "/file.mkv range=bytes=0-0".to_string(),
                "/file.mkv range=bytes=5000-5099".to_string(),
                "/file.mkv range=bytes=9990-9999".to_string(),
            ]
        );
    }

    #[test]
    fn retries_retryable_statuses_with_backoff() {
        let calls = Arc::new(AtomicUsize::new(0));
        let handler: Handler = {
            let calls = calls.clone();
            let inner = range_handler(data());
            Arc::new(move |path, range| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 1 || n == 2 {
                    return (500, vec![], b"err".to_vec());
                }
                inner(path, range)
            })
        };
        let (base, _) = serve(handler, 4);
        let (config, delays) = test_config();
        let reader = HttpRangeReader::open(format!("{base}/f"), config, None).unwrap();
        let mut buf = [0u8; 10];
        assert_eq!(reader.read_at(0, &mut buf).unwrap(), 10);
        assert_eq!(
            *delays.lock().unwrap(),
            vec![Duration::from_millis(200), Duration::from_millis(400)]
        );
    }

    #[test]
    fn retry_after_honoured_and_capped() {
        let calls = Arc::new(AtomicUsize::new(0));
        let handler: Handler = {
            let calls = calls.clone();
            let inner = range_handler(data());
            Arc::new(move |path, range| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 1 {
                    return (
                        429,
                        vec![("Retry-After".to_string(), "999".to_string())],
                        vec![],
                    );
                }
                inner(path, range)
            })
        };
        let (base, _) = serve(handler, 3);
        let (config, delays) = test_config();
        let reader = HttpRangeReader::open(format!("{base}/f"), config, None).unwrap();
        let mut buf = [0u8; 4];
        reader.read_at(0, &mut buf).unwrap();
        assert_eq!(*delays.lock().unwrap(), vec![Duration::from_secs(30)]);
    }

    #[test]
    fn retries_exhausted_surfaces_status() {
        let handler: Handler = Arc::new(|_, _| (503, vec![], vec![]));
        let (base, log) = serve(handler, 3);
        let (mut config, delays) = test_config();
        config.max_retries = 2;
        match HttpRangeReader::open(format!("{base}/f"), config, None) {
            Err(SourceError::Http { status: 503 }) => {}
            other => panic!("expected Http 503, got {other:?}"),
        }
        assert_eq!(log.lock().unwrap().len(), 3, "1 attempt + 2 retries");
        assert_eq!(delays.lock().unwrap().len(), 2);
    }

    #[test]
    fn expired_link_reunrestricts_once_and_continues() {
        let old_calls = Arc::new(AtomicUsize::new(0));
        let handler: Handler = {
            let old_calls = old_calls.clone();
            let inner = range_handler(data());
            Arc::new(move |path, range| {
                if path == "/old" && old_calls.fetch_add(1, Ordering::SeqCst) > 0 {
                    return (410, vec![], vec![]);
                }
                inner(path, range)
            })
        };
        let (base, log) = serve(handler, 4);
        let (config, _) = test_config();
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let hook: Arc<dyn Reunrestrict> = {
            let hook_calls = hook_calls.clone();
            let fresh = format!("{base}/new");
            Arc::new(move |_stale: &str, status: u16| {
                assert_eq!(status, 410);
                hook_calls.fetch_add(1, Ordering::SeqCst);
                Ok(fresh.clone())
            })
        };
        let reader = HttpRangeReader::open(format!("{base}/old"), config, Some(hook)).unwrap();
        let mut buf = [0u8; 50];
        assert_eq!(reader.read_at(100, &mut buf).unwrap(), 50);
        assert_eq!(&buf[..], &data()[100..150]);
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        assert!(reader.url().ends_with("/new"));
        // Subsequent reads go straight to the fresh URL.
        assert_eq!(reader.read_at(200, &mut buf).unwrap(), 50);
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        let log = log.lock().unwrap();
        assert_eq!(log[1], "/old range=bytes=100-149");
        assert_eq!(log[2], "/new range=bytes=100-149");
        assert_eq!(log[3], "/new range=bytes=200-249");
    }

    #[test]
    fn expired_link_without_hook_is_terminal() {
        let handler: Handler = Arc::new(|_, _| (403, vec![], vec![]));
        let (base, log) = serve(handler, 1);
        let (config, delays) = test_config();
        match HttpRangeReader::open(format!("{base}/f"), config, None) {
            Err(SourceError::Http { status: 403 }) => {}
            other => panic!("expected Http 403, got {other:?}"),
        }
        assert_eq!(log.lock().unwrap().len(), 1, "403 is not retried blindly");
        assert!(delays.lock().unwrap().is_empty());
    }

    #[test]
    fn hook_failure_is_typed() {
        let handler: Handler = Arc::new(|_, _| (410, vec![], vec![]));
        let (base, _) = serve(handler, 1);
        let (config, _) = test_config();
        let hook: Arc<dyn Reunrestrict> =
            Arc::new(|_: &str, _: u16| Err(SourceError::Transport("provider down".into())));
        match HttpRangeReader::open(format!("{base}/f"), config, Some(hook)) {
            Err(SourceError::Reunrestrict {
                status: 410,
                message,
            }) => {
                assert!(message.contains("provider down"));
            }
            other => panic!("expected Reunrestrict, got {other:?}"),
        }
    }

    #[test]
    fn range_ignoring_server_skip_read_and_budget() {
        let handler: Handler = {
            let data = data();
            Arc::new(move |_, _| (200, vec![], data.clone()))
        };
        let (base, _) = serve(handler, 3);
        let (mut config, _) = test_config();
        config.max_skip_bytes = 1_000;
        let reader = HttpRangeReader::open(format!("{base}/f"), config, None).unwrap();
        assert_eq!(reader.len(), 10_000);
        assert!(!reader.ranges_supported());
        let mut buf = [0u8; 20];
        assert_eq!(reader.read_at(500, &mut buf).unwrap(), 20);
        assert_eq!(&buf[..], &data()[500..520]);
        match reader.read_at(5_000, &mut buf) {
            Err(SourceError::RangeUnsupported) => {}
            other => panic!("expected RangeUnsupported, got {other:?}"),
        }
    }

    #[test]
    fn content_range_mismatch_is_protocol_error_without_retry() {
        let calls = Arc::new(AtomicUsize::new(0));
        let handler: Handler = {
            let calls = calls.clone();
            let inner = range_handler(data());
            Arc::new(move |path, range| {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    return inner(path, range);
                }
                (
                    206,
                    vec![("Content-Range".to_string(), "bytes 0-9/10000".to_string())],
                    vec![0u8; 10],
                )
            })
        };
        let (base, log) = serve(handler, 2);
        let (config, delays) = test_config();
        let reader = HttpRangeReader::open(format!("{base}/f"), config, None).unwrap();
        let mut buf = [0u8; 10];
        match reader.read_at(5_000, &mut buf) {
            Err(SourceError::Protocol(_)) => {}
            other => panic!("expected Protocol, got {other:?}"),
        }
        assert_eq!(log.lock().unwrap().len(), 2, "no retry on protocol error");
        assert!(delays.lock().unwrap().is_empty());
    }

    #[test]
    fn total_length_change_is_protocol_error() {
        let calls = Arc::new(AtomicUsize::new(0));
        let handler: Handler = {
            let calls = calls.clone();
            Arc::new(move |_, _| {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    (
                        206,
                        vec![("Content-Range".into(), "bytes 0-0/10000".into())],
                        vec![1u8],
                    )
                } else {
                    (
                        206,
                        vec![("Content-Range".into(), "bytes 100-109/9999".into())],
                        vec![2u8; 10],
                    )
                }
            })
        };
        let (base, _) = serve(handler, 2);
        let (config, _) = test_config();
        let reader = HttpRangeReader::open(format!("{base}/f"), config, None).unwrap();
        let mut buf = [0u8; 10];
        match reader.read_at(100, &mut buf) {
            Err(SourceError::Protocol(msg)) => assert!(msg.contains("changed")),
            other => panic!("expected Protocol, got {other:?}"),
        }
    }

    #[test]
    fn empty_file_probes_via_416() {
        let handler: Handler = Arc::new(|_, _| {
            (
                416,
                vec![("Content-Range".into(), "bytes */0".into())],
                vec![],
            )
        });
        let (base, _) = serve(handler, 1);
        let (config, _) = test_config();
        let reader = HttpRangeReader::open(format!("{base}/f"), config, None).unwrap();
        assert_eq!(reader.len(), 0);
        assert!(reader.is_empty());
        let mut buf = [0u8; 4];
        assert_eq!(reader.read_at(0, &mut buf).unwrap(), 0);
    }

    #[test]
    fn server_capping_range_end_is_followed_up() {
        // Server answers at most 10 bytes per range request.
        let handler: Handler = {
            let data = data();
            Arc::new(move |_, range| {
                let spec = range.strip_prefix("bytes=").unwrap_or("0-0");
                let (start, end) = spec.split_once('-').unwrap();
                let start: u64 = start.parse().unwrap();
                let end: u64 = end.parse::<u64>().unwrap().min(start + 9);
                (
                    206,
                    vec![(
                        "Content-Range".to_string(),
                        format!("bytes {start}-{end}/{}", data.len()),
                    )],
                    data[start as usize..=end as usize].to_vec(),
                )
            })
        };
        let (base, log) = serve(handler, 4);
        let (config, _) = test_config();
        let reader = HttpRangeReader::open(format!("{base}/f"), config, None).unwrap();
        let mut buf = [0u8; 25];
        assert_eq!(reader.read_at(100, &mut buf).unwrap(), 25);
        assert_eq!(&buf[..], &data()[100..125]);
        assert_eq!(log.lock().unwrap().len(), 4, "probe + 3 capped chunks");
    }

    #[test]
    fn concurrent_readers_share_one_reunrestrict() {
        let old_calls = Arc::new(AtomicUsize::new(0));
        let handler: Handler = {
            let old_calls = old_calls.clone();
            let inner = range_handler(data());
            Arc::new(move |path, range| {
                if path == "/old" && old_calls.fetch_add(1, Ordering::SeqCst) > 0 {
                    return (403, vec![], vec![]);
                }
                inner(path, range)
            })
        };
        // probe + 2 reads on /old (403) + 2 reads on /new, worst case.
        let (base, _) = serve(handler, 5);
        let (config, _) = test_config();
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let hook: Arc<dyn Reunrestrict> = {
            let hook_calls = hook_calls.clone();
            let fresh = format!("{base}/new");
            Arc::new(move |_: &str, _: u16| {
                hook_calls.fetch_add(1, Ordering::SeqCst);
                Ok(fresh.clone())
            })
        };
        let reader =
            Arc::new(HttpRangeReader::open(format!("{base}/old"), config, Some(hook)).unwrap());
        let threads: Vec<_> = [100u64, 200]
            .into_iter()
            .map(|offset| {
                let reader = reader.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 10];
                    reader.read_at(offset, &mut buf).map(|n| (n, buf))
                })
            })
            .collect();
        for (thread, offset) in threads.into_iter().zip([100usize, 200]) {
            let (n, buf) = thread.join().unwrap().unwrap();
            assert_eq!(n, 10);
            assert_eq!(&buf[..], &data()[offset..offset + 10]);
        }
        assert_eq!(
            hook_calls.load(Ordering::SeqCst),
            1,
            "single-flight refresh"
        );
    }

    #[test]
    fn invalid_urls_rejected_before_any_request() {
        let (config, _) = test_config();
        for url in ["ftp://x/f", "https://", "not a url", "http://exa mple/f"] {
            assert!(
                HttpRangeReader::open(url, config.clone(), None).is_err(),
                "{url}"
            );
        }
    }

    #[test]
    fn read_ahead_turns_small_sequential_reads_into_window_gets() {
        // The demux-cluster shape: hundreds of small sequential
        // reads. 700 x 512 B used to be 700 GETs; the window grows
        // 256 KiB -> 512 KiB and covers it in two.
        let data = big_data(2 * 1024 * 1024);
        let (base, log) = serve(range_handler(data.clone()), 3);
        let reader = HttpRangeReader::open(format!("{base}/f"), read_ahead_config(), None).unwrap();
        let mut buf = [0u8; 512];
        for step in 0..700usize {
            let offset = step * 512;
            assert_eq!(reader.read_at(offset as u64, &mut buf).unwrap(), 512);
            assert_eq!(&buf[..], &data[offset..offset + 512], "step {step}");
        }
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "/f range=bytes=0-0".to_string(),
                "/f range=bytes=0-262143".to_string(),
                "/f range=bytes=262144-786431".to_string(),
            ]
        );
    }

    #[test]
    fn read_ahead_grows_to_ceiling_and_resets_on_seek() {
        let data = big_data(3 * 1024 * 1024);
        let (base, log) = serve(range_handler(data.clone()), 6);
        let reader = HttpRangeReader::open(format!("{base}/f"), read_ahead_config(), None).unwrap();
        let mut byte = [0u8; 1];
        // Walk window boundary to boundary: 256 KiB, 512 KiB, then
        // the 1 MiB ceiling twice.
        for offset in [0u64, 262_144, 786_432, 1_835_008] {
            assert_eq!(reader.read_at(offset, &mut byte).unwrap(), 1);
            assert_eq!(byte[0], data[offset as usize]);
        }
        // A miss away from the sequential end restarts at 256 KiB
        // (here clamped by EOF), it does not pull another megabyte.
        assert_eq!(reader.read_at(3_000_000, &mut byte).unwrap(), 1);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "/f range=bytes=0-0".to_string(),
                "/f range=bytes=0-262143".to_string(),
                "/f range=bytes=262144-786431".to_string(),
                "/f range=bytes=786432-1835007".to_string(),
                "/f range=bytes=1835008-2883583".to_string(),
                "/f range=bytes=3000000-3145727".to_string(),
            ]
        );
    }

    #[test]
    fn read_ahead_retains_head_and_tail_windows() {
        let data = big_data(2 * 1024 * 1024);
        let (base, log) = serve(range_handler(data.clone()), 3);
        let reader = HttpRangeReader::open(format!("{base}/f"), read_ahead_config(), None).unwrap();
        let mut buf = [0u8; 100];
        let tail = data.len() as u64 - 1_000;
        for offset in [0u64, tail, 1_000, tail + 500, 2_000] {
            assert_eq!(reader.read_at(offset, &mut buf).unwrap(), 100);
            assert_eq!(
                &buf[..],
                &data[offset as usize..offset as usize + 100],
                "offset {offset}"
            );
        }
        assert_eq!(log.lock().unwrap().len(), 3, "probe + head + tail GETs");
    }

    #[test]
    fn large_read_bypasses_window_and_seeds_ceiling() {
        let data = big_data(2 * 1024 * 1024);
        let (base, log) = serve(range_handler(data.clone()), 3);
        let reader = HttpRangeReader::open(format!("{base}/f"), read_ahead_config(), None).unwrap();
        let mut buf = vec![0u8; 300_000];
        assert_eq!(reader.read_at(0, &mut buf).unwrap(), 300_000);
        assert_eq!(&buf[..], &data[..300_000]);
        // The small read right after it is sequential, so its
        // window starts at the 1 MiB ceiling, not the minimum.
        let mut byte = [0u8; 1];
        assert_eq!(reader.read_at(300_000, &mut byte).unwrap(), 1);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "/f range=bytes=0-0".to_string(),
                "/f range=bytes=0-299999".to_string(),
                "/f range=bytes=300000-1348575".to_string(),
            ]
        );
    }

    #[test]
    fn reunrestrict_clears_cached_windows() {
        // Same length, different bytes per URL: a stale window
        // would serve the old resource's bytes after the refresh.
        let len = 2 * 1024 * 1024usize;
        let old_calls = Arc::new(AtomicUsize::new(0));
        let handler: Handler = {
            let old_calls = old_calls.clone();
            Arc::new(move |path, range| {
                if path == "/old" && old_calls.fetch_add(1, Ordering::SeqCst) > 1 {
                    return (410, vec![], vec![]);
                }
                let spec = range.strip_prefix("bytes=").unwrap_or("0-0");
                let (start, end) = spec.split_once('-').unwrap();
                let start: u64 = start.parse().unwrap();
                let end: u64 = end.parse::<u64>().unwrap().min(len as u64 - 1);
                let shift = if path == "/new" { 1usize } else { 0 };
                let body = (start as usize..=end as usize)
                    .map(|i| ((i + shift) % 251) as u8)
                    .collect();
                (
                    206,
                    vec![(
                        "Content-Range".to_string(),
                        format!("bytes {start}-{end}/{len}"),
                    )],
                    body,
                )
            })
        };
        // probe + far window on /old, expired /old, head window on
        // /new, far window refetched on /new.
        let (base, log) = serve(handler, 5);
        let hook: Arc<dyn Reunrestrict> = {
            let fresh = format!("{base}/new");
            Arc::new(move |_: &str, _: u16| Ok(fresh.clone()))
        };
        let reader =
            HttpRangeReader::open(format!("{base}/old"), read_ahead_config(), Some(hook)).unwrap();
        let mut byte = [0u8; 1];
        reader.read_at(1_500_000, &mut byte).unwrap();
        assert_eq!(byte[0], (1_500_000usize % 251) as u8);
        reader.read_at(0, &mut byte).unwrap();
        assert_eq!(byte[0], 1, "fresh URL bytes");
        // Inside the previously cached far window: must refetch
        // from the fresh URL, not serve the stale window.
        reader.read_at(1_500_100, &mut byte).unwrap();
        assert_eq!(byte[0], ((1_500_100usize + 1) % 251) as u8);
        assert_eq!(log.lock().unwrap().len(), 5);
    }

    #[test]
    fn backoff_is_exponential_and_capped() {
        let config = HttpConfig::default();
        assert_eq!(backoff_delay(&config, 0), Duration::from_millis(200));
        assert_eq!(backoff_delay(&config, 1), Duration::from_millis(400));
        assert_eq!(backoff_delay(&config, 2), Duration::from_millis(800));
        assert_eq!(backoff_delay(&config, 10), Duration::from_secs(5));
        assert_eq!(backoff_delay(&config, 100), Duration::from_secs(5));
    }

    #[test]
    fn parse_content_range_forms() {
        assert_eq!(
            parse_content_range("bytes 0-99/1000"),
            Some(ContentRange {
                start: Some(0),
                end: Some(99),
                total: Some(1000)
            })
        );
        assert_eq!(
            parse_content_range("bytes */1000"),
            Some(ContentRange {
                start: None,
                end: None,
                total: Some(1000)
            })
        );
        assert_eq!(
            parse_content_range("bytes 0-99/*"),
            Some(ContentRange {
                start: Some(0),
                end: Some(99),
                total: None
            })
        );
        assert_eq!(parse_content_range("items 0-99/1000"), None);
        assert_eq!(parse_content_range("bytes a-b/c"), None);
    }
}
