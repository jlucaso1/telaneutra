//! Account types.
//!
//! Two rules run through this module:
//! - **Secrets redact.** [`AuthKey`] and [`Password`] print as
//!   `<SENSITIVE>`, have no `Display`, and zero their buffer on drop.
//! - **Server JSON round-trips verbatim.** [`User`], [`Descriptor`] and
//!   [`LibraryItem`] keep the raw [`Value`] and expose typed views over it,
//!   so unknown fields (which the server may add at any time) survive a
//!   pull → push cycle unchanged instead of being dropped by a lossy model.

use std::fmt;

use serde_json::{Map, Value};

fn zeroize(text: &mut String) {
    // SAFETY: filling with 0 keeps the buffer valid UTF-8 (NUL is a valid
    // scalar) and does not change its length.
    unsafe {
        for byte in text.as_bytes_mut() {
            *byte = 0;
        }
    }
    text.clear();
}

/// Bearer session token for the account. Whoever holds it can read and
/// replace the account's addons and library; treat it like a password.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct AuthKey(String);

impl AuthKey {
    pub(crate) fn new(raw: String) -> AuthKey {
        AuthKey(raw)
    }

    /// The raw token. Crate-private: only the client (request bodies) and
    /// credential storage may see it. There is deliberately no public
    /// accessor, `Display`, or `Serialize` impl.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for AuthKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AuthKey(<SENSITIVE>)")
    }
}

impl Drop for AuthKey {
    fn drop(&mut self) {
        zeroize(&mut self.0);
    }
}

/// A password in transit to the login call. Consumed by
/// [`crate::AccountClient::login`]; never stored anywhere by this crate.
#[derive(Clone, PartialEq, Eq)]
pub struct Password(String);

impl Password {
    pub fn new(raw: String) -> Password {
        Password(raw)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password(<SENSITIVE>)")
    }
}

impl Drop for Password {
    fn drop(&mut self) {
        zeroize(&mut self.0);
    }
}

/// The account user object, verbatim. Only read accessors are exposed:
/// this crate never calls `saveUser` (a full-object write of fields it
/// does not own could clobber consent/avatar/premium state).
#[derive(Clone, PartialEq)]
pub struct User {
    raw: Value,
}

impl User {
    pub(crate) fn from_raw(raw: Value) -> User {
        User { raw }
    }

    pub fn id(&self) -> Option<&str> {
        self.raw.get("_id").and_then(Value::as_str)
    }

    pub fn email(&self) -> Option<&str> {
        self.raw.get("email").and_then(Value::as_str)
    }

    pub fn avatar(&self) -> Option<&str> {
        self.raw.get("avatar").and_then(Value::as_str)
    }

    /// The verbatim server object, unknown fields included.
    pub fn raw(&self) -> &Value {
        &self.raw
    }
}

impl fmt::Debug for User {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Email/id are identifiers, not secrets, but the raw object may
        // carry fields we do not know about; print only the known pair.
        f.debug_struct("User")
            .field("id", &self.id())
            .field("email", &self.email())
            .finish_non_exhaustive()
    }
}

/// One installed addon as stored on the account:
/// `{ manifest, transportUrl, flags }`, verbatim.
///
/// The `transportUrl` may embed a configuration secret (e.g. a debrid API
/// key), so `Debug` shows only the manifest id/name and never the URL.
#[derive(Clone, PartialEq)]
pub struct Descriptor {
    raw: Value,
}

impl Descriptor {
    /// Wrap a descriptor object (e.g. built locally for a fresh install).
    /// Returns `None` unless it is an object with a string `transportUrl`
    /// and an object `manifest` — the minimum the account stores.
    pub fn from_raw(raw: Value) -> Option<Descriptor> {
        let object = raw.as_object()?;
        object.get("transportUrl")?.as_str()?;
        object.get("manifest")?.as_object()?;
        Some(Descriptor { raw })
    }

    pub(crate) fn from_server(raw: Value) -> Descriptor {
        Descriptor { raw }
    }

    /// Identity of an installed addon: the same manifest id can be
    /// installed several times with different configurations.
    pub fn transport_url(&self) -> Option<&str> {
        self.raw.get("transportUrl").and_then(Value::as_str)
    }

    pub fn manifest_id(&self) -> Option<&str> {
        self.raw
            .get("manifest")
            .and_then(|m| m.get("id"))
            .and_then(Value::as_str)
    }

    pub fn manifest_name(&self) -> Option<&str> {
        self.raw
            .get("manifest")
            .and_then(|m| m.get("name"))
            .and_then(Value::as_str)
    }

    pub fn is_official(&self) -> bool {
        self.flag("official")
    }

    pub fn is_protected(&self) -> bool {
        self.flag("protected")
    }

    fn flag(&self, name: &str) -> bool {
        self.raw
            .get("flags")
            .and_then(|flags| flags.get(name))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// The verbatim descriptor, unknown fields included. This is exactly
    /// what a collection push sends back for unchanged addons.
    pub fn raw(&self) -> &Value {
        &self.raw
    }
}

impl fmt::Debug for Descriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Descriptor")
            .field("manifest_id", &self.manifest_id())
            .field("manifest_name", &self.manifest_name())
            .field("transport_url", &"<redacted>")
            .finish_non_exhaustive()
    }
}

/// The account's addon collection as pulled. `last_modified` is kept
/// verbatim (its exact shape is undocumented) for change detection.
#[derive(Clone, PartialEq)]
pub struct AddonCollection {
    pub addons: Vec<Descriptor>,
    pub last_modified: Option<Value>,
}

impl fmt::Debug for AddonCollection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddonCollection")
            .field("addons", &self.addons)
            .field("last_modified", &self.last_modified)
            .finish()
    }
}

/// One `libraryItem` datastore entry, verbatim, with typed views over the
/// fields sync and continue-watching need.
#[derive(Clone, PartialEq)]
pub struct LibraryItem {
    raw: Value,
}

impl LibraryItem {
    /// Wrap an item object. Returns `None` unless it is an object with a
    /// string `_id`.
    pub fn from_raw(raw: Value) -> Option<LibraryItem> {
        raw.as_object()?.get("_id")?.as_str()?;
        Some(LibraryItem { raw })
    }

    pub fn id(&self) -> Option<&str> {
        self.raw.get("_id").and_then(Value::as_str)
    }

    pub fn name(&self) -> Option<&str> {
        self.raw.get("name").and_then(Value::as_str)
    }

    pub fn media_type(&self) -> Option<&str> {
        self.raw.get("type").and_then(Value::as_str)
    }

    pub fn poster(&self) -> Option<&str> {
        self.raw.get("poster").and_then(Value::as_str)
    }

    /// Tombstone: removed from the library. Removal syncs as this flag,
    /// never as an absence.
    pub fn removed(&self) -> bool {
        self.bool_field("removed")
    }

    /// Watched-but-not-in-library item (progress without library entry).
    pub fn temp(&self) -> bool {
        self.bool_field("temp")
    }

    fn bool_field(&self, name: &str) -> bool {
        self.raw.get(name).and_then(Value::as_bool).unwrap_or(false)
    }

    /// `_mtime` as written by the server (RFC 3339), verbatim.
    pub fn mtime_raw(&self) -> Option<&str> {
        self.raw.get("_mtime").and_then(Value::as_str)
    }

    /// `_mtime` in epoch milliseconds, when it parses.
    pub fn mtime_ms(&self) -> Option<i64> {
        self.mtime_raw().and_then(parse_rfc3339_ms)
    }

    fn state(&self) -> Option<&Map<String, Value>> {
        self.raw.get("state").and_then(Value::as_object)
    }

    fn state_i64(&self, name: &str) -> i64 {
        self.state()
            .and_then(|state| state.get(name))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    }

    /// Playback position in milliseconds.
    pub fn time_offset_ms(&self) -> i64 {
        self.state_i64("timeOffset")
    }

    pub fn duration_ms(&self) -> i64 {
        self.state_i64("duration")
    }

    pub fn time_watched_ms(&self) -> i64 {
        self.state_i64("timeWatched")
    }

    pub fn video_id(&self) -> Option<&str> {
        self.state()
            .and_then(|state| state.get("videoId"))
            .and_then(Value::as_str)
    }

    /// `state.lastWatched` in epoch milliseconds, when it parses.
    pub fn last_watched_ms(&self) -> Option<i64> {
        self.state()
            .and_then(|state| state.get("lastWatched"))
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_ms)
    }

    /// Whether this item belongs in continue watching:
    /// `type != "other" && (!removed || temp) && timeOffset > 0`.
    pub fn is_continue_watching(&self) -> bool {
        self.media_type() != Some("other")
            && (!self.removed() || self.temp())
            && self.time_offset_ms() > 0
    }

    /// Recency key for continue watching: `lastWatched`, falling back to
    /// `_mtime`.
    pub fn recency_ms(&self) -> i64 {
        self.last_watched_ms()
            .or_else(|| self.mtime_ms())
            .unwrap_or(i64::MIN)
    }

    /// Equality ignoring `_mtime` — the check that decides whether a local
    /// edit is real enough to bump `_mtime` and push.
    pub fn eq_no_mtime(&self, other: &LibraryItem) -> bool {
        fn stripped(item: &LibraryItem) -> Value {
            let mut raw = item.raw.clone();
            if let Some(object) = raw.as_object_mut() {
                object.remove("_mtime");
            }
            raw
        }
        stripped(self) == stripped(other)
    }

    /// Apply a playback-progress update in place and stamp `_mtime` /
    /// `state.lastWatched` with `now_ms`. Returns `false` (and changes
    /// nothing, `_mtime` included) when the update is identical to the
    /// current state, so no-op progress ticks never win last-writer-wins
    /// against another device.
    pub fn apply_progress(
        &mut self,
        video_id: Option<&str>,
        time_offset_ms: i64,
        duration_ms: i64,
        now_ms: i64,
    ) -> bool {
        let before = self.clone();
        let Some(object) = self.raw.as_object_mut() else {
            return false;
        };
        let state = object
            .entry("state".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(state) = state.as_object_mut() else {
            return false;
        };
        state.insert("timeOffset".to_owned(), Value::from(time_offset_ms));
        if duration_ms > 0 {
            state.insert("duration".to_owned(), Value::from(duration_ms));
        }
        if let Some(video_id) = video_id {
            state.insert("videoId".to_owned(), Value::from(video_id));
        }
        if self.eq_no_mtime(&before) {
            *self = before;
            return false;
        }
        let stamp = format_rfc3339_ms(now_ms);
        if let Some(object) = self.raw.as_object_mut() {
            object.insert("_mtime".to_owned(), Value::from(stamp.as_str()));
            if let Some(state) = object.get_mut("state").and_then(Value::as_object_mut) {
                state.insert("lastWatched".to_owned(), Value::from(stamp));
            }
        }
        true
    }

    /// Mark removed (tombstone) or restore, stamping `_mtime` on a real
    /// change only. Returns whether anything changed.
    pub fn set_removed(&mut self, removed: bool, now_ms: i64) -> bool {
        if self.removed() == removed && (!removed || !self.temp()) {
            return false;
        }
        if let Some(object) = self.raw.as_object_mut() {
            object.insert("removed".to_owned(), Value::from(removed));
            if removed {
                object.insert("temp".to_owned(), Value::from(false));
            }
            object.insert("_mtime".to_owned(), Value::from(format_rfc3339_ms(now_ms)));
        }
        true
    }

    /// The verbatim item, unknown fields included. This is exactly what a
    /// datastore push sends.
    pub fn raw(&self) -> &Value {
        &self.raw
    }

    pub fn into_raw(self) -> Value {
        self.raw
    }
}

impl fmt::Debug for LibraryItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LibraryItem")
            .field("id", &self.id())
            .field("name", &self.name())
            .field("type", &self.media_type())
            .field("removed", &self.removed())
            .field("temp", &self.temp())
            .field("mtime", &self.mtime_raw())
            .finish_non_exhaustive()
    }
}

/// Parse an RFC 3339 timestamp to epoch milliseconds. Accepts fractional
/// seconds and numeric offsets; rejects anything else (returns `None`
/// rather than guessing, so a malformed `_mtime` never wins sync).
pub fn parse_rfc3339_ms(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    let num =
        |range: std::ops::Range<usize>| -> Option<i64> { text.get(range)?.parse::<i64>().ok() };
    if bytes.get(4) != Some(&b'-')
        || bytes.get(7) != Some(&b'-')
        || !matches!(bytes.get(10), Some(b'T' | b't' | b' '))
        || bytes.get(13) != Some(&b':')
        || bytes.get(16) != Some(&b':')
    {
        return None;
    }
    let year = num(0..4)?;
    let month = num(5..7)?;
    let day = num(8..10)?;
    let hour = num(11..13)?;
    let minute = num(14..16)?;
    let second = num(17..19)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut index = 19;
    let mut millis: i64 = 0;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == start {
            return None;
        }
        let fraction = &text[start..index];
        let mut digits = fraction.chars().take(3).collect::<String>();
        while digits.len() < 3 {
            digits.push('0');
        }
        millis = digits.parse().ok()?;
    }
    let offset_ms: i64 = match bytes.get(index) {
        Some(b'Z' | b'z') if index + 1 == bytes.len() => 0,
        Some(sign @ (b'+' | b'-')) => {
            let rest = text.get(index + 1..)?;
            let (hours, minutes) = rest.split_once(':')?;
            if hours.len() != 2 || minutes.len() != 2 {
                return None;
            }
            let total = hours.parse::<i64>().ok()? * 60 + minutes.parse::<i64>().ok()?;
            (if *sign == b'-' { -total } else { total }) * 60_000
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    Some(((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000 + millis - offset_ms)
}

/// Format epoch milliseconds as RFC 3339 UTC with millisecond precision —
/// the shape `_mtime` uses. Never fabricate a future stamp: callers pass
/// their real clock.
pub fn format_rfc3339_ms(ms: i64) -> String {
    let (days, day_ms) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (year, month, day) = civil_from_days(days);
    let hour = day_ms / 3_600_000;
    let minute = (day_ms % 3_600_000) / 60_000;
    let second = (day_ms % 60_000) / 1000;
    let millis = day_ms % 1000;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

// Howard Hinnant's civil-date algorithms (public domain math).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let mp = (month + 9).rem_euclid(12);
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}
