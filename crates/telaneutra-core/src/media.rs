use std::fmt;
use std::num::NonZeroU32;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::error::check_text;
use crate::{
    DomainError, HttpUrl, InfoHash, LanguageCode, Rating, SimpleDate, Title, TrackerUrl, WorkId,
};

/// Kind of work a catalog entry describes. Unknown kinds are preserved
/// verbatim so a newer catalog does not break an older client.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum MediaType {
    /// A standalone film.
    Movie,
    /// A show with episodes.
    Series,
    /// A channel grouping other works.
    Channel,
    /// Live television.
    Tv,
    /// A kind this version does not know, kept as received.
    Other(Box<str>),
}

impl MediaType {
    /// Parse the wire string, preserving unknown kinds.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let value = check_text("media type", raw, 64)?;
        Ok(match value.to_ascii_lowercase().as_str() {
            "movie" => Self::Movie,
            "series" => Self::Series,
            "channel" => Self::Channel,
            "tv" => Self::Tv,
            _ => Self::Other(value.into_boxed_str()),
        })
    }

    /// The wire string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Movie => "movie",
            Self::Series => "series",
            Self::Channel => "channel",
            Self::Tv => "tv",
            Self::Other(other) => other,
        }
    }

    /// Whether episodes/progress-per-episode apply.
    #[must_use]
    pub const fn is_series(&self) -> bool {
        matches!(self, Self::Series)
    }
}

impl fmt::Display for MediaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for MediaType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MediaType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(de::Error::custom)
    }
}

fn clean_list(values: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in values {
        let trimmed = value.trim();
        // Why: catalogs repeat genres/cast with stray whitespace; keeping
        // duplicates makes every consumer dedupe defensively.
        if !trimmed.is_empty()
            && !trimmed.chars().any(char::is_control)
            && !out.iter().any(|seen| seen == trimmed)
        {
            out.push(trimmed.to_owned());
        }
    }
    out
}

/// Catalog entry as shown in grids and search results.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetaPreview {
    id: WorkId,
    media_type: MediaType,
    name: Title,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    poster: Option<HttpUrl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    background: Option<HttpUrl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    logo: Option<HttpUrl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    release_year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runtime_minutes: Option<NonZeroU32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    genres: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rating: Option<Rating>,
}

impl MetaPreview {
    /// Minimal preview; optional fields via the `with_*` builders.
    #[must_use]
    pub fn new(id: WorkId, media_type: MediaType, name: Title) -> Self {
        Self {
            id,
            media_type,
            name,
            poster: None,
            background: None,
            logo: None,
            release_year: None,
            runtime_minutes: None,
            genres: Vec::new(),
            description: None,
            rating: None,
        }
    }

    /// Set poster artwork.
    #[must_use]
    pub fn with_poster(mut self, poster: Option<HttpUrl>) -> Self {
        self.poster = poster;
        self
    }

    /// Set background artwork.
    #[must_use]
    pub fn with_background(mut self, background: Option<HttpUrl>) -> Self {
        self.background = background;
        self
    }

    /// Set logo artwork.
    #[must_use]
    pub fn with_logo(mut self, logo: Option<HttpUrl>) -> Self {
        self.logo = logo;
        self
    }

    /// Set release year; implausible years are dropped, not stored.
    #[must_use]
    pub fn with_release_year(mut self, year: Option<u16>) -> Self {
        self.release_year = year.filter(|y| (1800..=2200).contains(y));
        self
    }

    /// Set runtime in minutes.
    #[must_use]
    pub fn with_runtime_minutes(mut self, minutes: Option<NonZeroU32>) -> Self {
        self.runtime_minutes = minutes;
        self
    }

    /// Set genres, trimming and deduplicating.
    #[must_use]
    pub fn with_genres(mut self, genres: Vec<String>) -> Self {
        self.genres = clean_list(genres);
        self
    }

    /// Set description; blank becomes absent.
    #[must_use]
    pub fn with_description(mut self, description: Option<String>) -> Self {
        self.description = description
            .map(|d| d.trim().to_owned())
            .filter(|d| !d.is_empty());
        self
    }

    /// Set catalog rating.
    #[must_use]
    pub fn with_rating(mut self, rating: Option<Rating>) -> Self {
        self.rating = rating;
        self
    }

    /// Work identity.
    #[must_use]
    pub fn id(&self) -> &WorkId {
        &self.id
    }

    /// Kind of work.
    #[must_use]
    pub fn media_type(&self) -> &MediaType {
        &self.media_type
    }

    /// Display name.
    #[must_use]
    pub fn name(&self) -> &Title {
        &self.name
    }

    /// Poster artwork.
    #[must_use]
    pub fn poster(&self) -> Option<&HttpUrl> {
        self.poster.as_ref()
    }

    /// Background artwork.
    #[must_use]
    pub fn background(&self) -> Option<&HttpUrl> {
        self.background.as_ref()
    }

    /// Logo artwork.
    #[must_use]
    pub fn logo(&self) -> Option<&HttpUrl> {
        self.logo.as_ref()
    }

    /// Release year, if plausible and known.
    #[must_use]
    pub fn release_year(&self) -> Option<u16> {
        self.release_year
    }

    /// Runtime in minutes.
    #[must_use]
    pub fn runtime_minutes(&self) -> Option<NonZeroU32> {
        self.runtime_minutes
    }

    /// Genres, deduplicated.
    #[must_use]
    pub fn genres(&self) -> &[String] {
        &self.genres
    }

    /// Description.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// Catalog rating.
    #[must_use]
    pub fn rating(&self) -> Option<Rating> {
        self.rating
    }
}

/// One playable video inside a series (an episode) or a collection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Video {
    id: WorkId,
    title: Title,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    season: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    episode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    released: Option<SimpleDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    overview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thumbnail: Option<HttpUrl>,
}

impl Video {
    /// Minimal video; optional fields via the `with_*` builders.
    #[must_use]
    pub fn new(id: WorkId, title: Title) -> Self {
        Self {
            id,
            title,
            season: None,
            episode: None,
            released: None,
            overview: None,
            thumbnail: None,
        }
    }

    /// Set season/episode numbering.
    #[must_use]
    pub fn with_numbering(mut self, season: Option<u32>, episode: Option<u32>) -> Self {
        self.season = season;
        self.episode = episode;
        self
    }

    /// Set release date.
    #[must_use]
    pub fn with_released(mut self, released: Option<SimpleDate>) -> Self {
        self.released = released;
        self
    }

    /// Set overview; blank becomes absent.
    #[must_use]
    pub fn with_overview(mut self, overview: Option<String>) -> Self {
        self.overview = overview
            .map(|o| o.trim().to_owned())
            .filter(|o| !o.is_empty());
        self
    }

    /// Set thumbnail artwork.
    #[must_use]
    pub fn with_thumbnail(mut self, thumbnail: Option<HttpUrl>) -> Self {
        self.thumbnail = thumbnail;
        self
    }

    /// Video identity (what stream/subtitle requests key on).
    #[must_use]
    pub fn id(&self) -> &WorkId {
        &self.id
    }

    /// Episode title.
    #[must_use]
    pub fn title(&self) -> &Title {
        &self.title
    }

    /// Season number.
    #[must_use]
    pub fn season(&self) -> Option<u32> {
        self.season
    }

    /// Episode number within its season.
    #[must_use]
    pub fn episode(&self) -> Option<u32> {
        self.episode
    }

    /// Release date.
    #[must_use]
    pub fn released(&self) -> Option<SimpleDate> {
        self.released
    }

    /// Overview text.
    #[must_use]
    pub fn overview(&self) -> Option<&str> {
        self.overview.as_deref()
    }

    /// Thumbnail artwork.
    #[must_use]
    pub fn thumbnail(&self) -> Option<&HttpUrl> {
        self.thumbnail.as_ref()
    }

    fn sort_key(&self) -> (u32, u32, Option<SimpleDate>, &WorkId) {
        // Why: specials (season 0) and unnumbered videos must not jump
        // ahead of season 1, so missing numbering sorts last, not first.
        (
            self.season.unwrap_or(u32::MAX),
            self.episode.unwrap_or(u32::MAX),
            self.released,
            &self.id,
        )
    }
}

/// Full catalog entry for a detail screen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetaDetail {
    #[serde(flatten)]
    preview: MetaPreview,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cast: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    directors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    writers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    release_date: Option<SimpleDate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    videos: Vec<Video>,
}

impl MetaDetail {
    /// Detail around a preview; optional fields via the `with_*` builders.
    #[must_use]
    pub fn new(preview: MetaPreview) -> Self {
        Self {
            preview,
            cast: Vec::new(),
            directors: Vec::new(),
            writers: Vec::new(),
            release_date: None,
            videos: Vec::new(),
        }
    }

    /// Set cast, trimming and deduplicating.
    #[must_use]
    pub fn with_cast(mut self, cast: Vec<String>) -> Self {
        self.cast = clean_list(cast);
        self
    }

    /// Set directors, trimming and deduplicating.
    #[must_use]
    pub fn with_directors(mut self, directors: Vec<String>) -> Self {
        self.directors = clean_list(directors);
        self
    }

    /// Set writers, trimming and deduplicating.
    #[must_use]
    pub fn with_writers(mut self, writers: Vec<String>) -> Self {
        self.writers = clean_list(writers);
        self
    }

    /// Set exact release date.
    #[must_use]
    pub fn with_release_date(mut self, date: Option<SimpleDate>) -> Self {
        self.release_date = date;
        self
    }

    /// Set episodes/videos.
    #[must_use]
    pub fn with_videos(mut self, videos: Vec<Video>) -> Self {
        self.videos = videos;
        self
    }

    /// The preview portion.
    #[must_use]
    pub fn preview(&self) -> &MetaPreview {
        &self.preview
    }

    /// Work identity.
    #[must_use]
    pub fn id(&self) -> &WorkId {
        self.preview.id()
    }

    /// Kind of work.
    #[must_use]
    pub fn media_type(&self) -> &MediaType {
        self.preview.media_type()
    }

    /// Display name.
    #[must_use]
    pub fn name(&self) -> &Title {
        self.preview.name()
    }

    /// Cast.
    #[must_use]
    pub fn cast(&self) -> &[String] {
        &self.cast
    }

    /// Directors.
    #[must_use]
    pub fn directors(&self) -> &[String] {
        &self.directors
    }

    /// Writers.
    #[must_use]
    pub fn writers(&self) -> &[String] {
        &self.writers
    }

    /// Exact release date.
    #[must_use]
    pub fn release_date(&self) -> Option<SimpleDate> {
        self.release_date
    }

    /// Episodes/videos as received.
    #[must_use]
    pub fn videos(&self) -> &[Video] {
        &self.videos
    }

    /// Episodes in watching order: season, episode, date, id.
    #[must_use]
    pub fn videos_in_order(&self) -> Vec<&Video> {
        let mut videos: Vec<&Video> = self.videos.iter().collect();
        videos.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        videos
    }

    /// The video after `current` in watching order, if any.
    #[must_use]
    pub fn next_video(&self, current: &WorkId) -> Option<&Video> {
        let ordered = self.videos_in_order();
        let position = ordered.iter().position(|v| v.id() == current)?;
        ordered.get(position + 1).copied()
    }
}

/// Where a stream's bytes come from. Exhaustive on purpose: a new source
/// kind is a playback decision every consumer must make explicitly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamSource {
    /// Direct HTTP(S) media URL. Masked in `Debug` via [`HttpUrl`].
    Url {
        /// Media URL.
        url: HttpUrl,
    },
    /// A file inside a torrent.
    Torrent {
        /// Torrent identity.
        info_hash: InfoHash,
        /// File index inside the torrent; absent means "pick the main file".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_idx: Option<u32>,
        /// Tracker announce URLs (masked in `Debug` via [`TrackerUrl`]).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sources: Vec<TrackerUrl>,
    },
    /// Handed to an external player/browser instead of playing inline.
    External {
        /// External URL.
        url: HttpUrl,
    },
}

/// Discriminant of [`StreamSource`] without its payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceKind {
    /// Direct URL.
    Url,
    /// Torrent file.
    Torrent,
    /// External hand-off.
    External,
}

impl StreamSource {
    /// Torrent source with tracker sources deduplicated, order preserved.
    #[must_use]
    pub fn torrent(info_hash: InfoHash, file_idx: Option<u32>, sources: Vec<TrackerUrl>) -> Self {
        let mut deduped: Vec<TrackerUrl> = Vec::new();
        for source in sources {
            if !deduped.contains(&source) {
                deduped.push(source);
            }
        }
        Self::Torrent {
            info_hash,
            file_idx,
            sources: deduped,
        }
    }

    /// Which kind of source this is.
    #[must_use]
    pub const fn kind(&self) -> SourceKind {
        match self {
            Self::Url { .. } => SourceKind::Url,
            Self::Torrent { .. } => SourceKind::Torrent,
            Self::External { .. } => SourceKind::External,
        }
    }

    /// Whether playback stays inside the app.
    #[must_use]
    pub const fn is_inline(&self) -> bool {
        !matches!(self, Self::External { .. })
    }
}

/// One selectable stream for a work/video.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stream {
    source: StreamSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<Title>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

impl Stream {
    /// Stream from a source; label via the `with_*` builders.
    #[must_use]
    pub fn new(source: StreamSource) -> Self {
        Self {
            source,
            name: None,
            description: None,
        }
    }

    /// Set short label (quality, provider).
    #[must_use]
    pub fn with_name(mut self, name: Option<Title>) -> Self {
        self.name = name;
        self
    }

    /// Set longer description; blank becomes absent.
    #[must_use]
    pub fn with_description(mut self, description: Option<String>) -> Self {
        self.description = description
            .map(|d| d.trim().to_owned())
            .filter(|d| !d.is_empty());
        self
    }

    /// Byte source.
    #[must_use]
    pub fn source(&self) -> &StreamSource {
        &self.source
    }

    /// Short label.
    #[must_use]
    pub fn name(&self) -> Option<&Title> {
        self.name.as_ref()
    }

    /// Longer description.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }
}

/// One subtitle track offered for a work/video.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subtitle {
    id: String,
    language: LanguageCode,
    url: HttpUrl,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

impl Subtitle {
    /// Build a subtitle; `id` is the provider's opaque identifier.
    pub fn new(id: &str, language: LanguageCode, url: HttpUrl) -> Result<Self, DomainError> {
        Ok(Self {
            id: check_text("subtitle id", id, 256)?,
            language,
            url,
            label: None,
        })
    }

    /// Set display label; blank becomes absent.
    #[must_use]
    pub fn with_label(mut self, label: Option<String>) -> Self {
        self.label = label.map(|l| l.trim().to_owned()).filter(|l| !l.is_empty());
        self
    }

    /// Provider identifier.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Track language.
    #[must_use]
    pub fn language(&self) -> &LanguageCode {
        &self.language
    }

    /// Subtitle file URL (masked in `Debug` via [`HttpUrl`]).
    #[must_use]
    pub fn url(&self) -> &HttpUrl {
        &self.url
    }

    /// Display label.
    #[must_use]
    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview() -> MetaPreview {
        MetaPreview::new(
            WorkId::new("tt0133093").unwrap(),
            MediaType::Movie,
            Title::new("The Matrix").unwrap(),
        )
    }

    #[test]
    fn media_type_preserves_unknown() {
        assert_eq!(MediaType::parse("Movie").unwrap(), MediaType::Movie);
        let other = MediaType::parse("audiobook").unwrap();
        assert_eq!(other.as_str(), "audiobook");
        let json = serde_json::to_string(&other).unwrap();
        assert_eq!(serde_json::from_str::<MediaType>(&json).unwrap(), other);
        assert!(MediaType::parse(" ").is_err());
    }

    #[test]
    fn preview_cleans_and_roundtrips() {
        let meta = preview()
            .with_genres(vec![" Sci-Fi ".into(), "Sci-Fi".into(), "".into()])
            .with_release_year(Some(1999))
            .with_description(Some("  ".into()));
        assert_eq!(meta.genres(), ["Sci-Fi"]);
        assert_eq!(meta.description(), None);
        let json = serde_json::to_string(&meta).unwrap();
        assert_eq!(serde_json::from_str::<MetaPreview>(&json).unwrap(), meta);
        assert_eq!(preview().with_release_year(Some(1200)).release_year(), None);
    }

    #[test]
    fn detail_orders_episodes_and_finds_next() {
        let ep = |id: &str, season: Option<u32>, episode: Option<u32>| {
            Video::new(WorkId::new(id).unwrap(), Title::new(id).unwrap())
                .with_numbering(season, episode)
        };
        let detail = MetaDetail::new(preview()).with_videos(vec![
            ep("s1e2", Some(1), Some(2)),
            ep("special", None, None),
            ep("s1e1", Some(1), Some(1)),
            ep("s0e1", Some(0), Some(1)),
        ]);
        let order: Vec<&str> = detail
            .videos_in_order()
            .iter()
            .map(|v| v.id().as_str())
            .collect();
        assert_eq!(order, ["s0e1", "s1e1", "s1e2", "special"]);
        assert_eq!(
            detail
                .next_video(&WorkId::new("s1e1").unwrap())
                .unwrap()
                .id()
                .as_str(),
            "s1e2"
        );
        assert!(
            detail
                .next_video(&WorkId::new("special").unwrap())
                .is_none()
        );
        let json = serde_json::to_string(&detail).unwrap();
        assert_eq!(serde_json::from_str::<MetaDetail>(&json).unwrap(), detail);
    }

    #[test]
    fn stream_sources_tagged_and_masked() {
        let tracker = TrackerUrl::parse("udp://t.example.com:6969/announce?k=SECRET").unwrap();
        let torrent = StreamSource::torrent(
            InfoHash::parse(&"ab".repeat(20)).unwrap(),
            Some(3),
            vec![tracker.clone(), tracker],
        );
        assert_eq!(torrent.kind(), SourceKind::Torrent);
        assert!(torrent.is_inline());
        assert!(!format!("{torrent:?}").contains("SECRET"));
        let json = serde_json::to_string(&torrent).unwrap();
        assert!(json.contains("\"kind\":\"torrent\""));
        assert_eq!(
            serde_json::from_str::<StreamSource>(&json).unwrap(),
            torrent
        );

        let external = StreamSource::External {
            url: HttpUrl::parse("https://example.com/watch?token=SECRET").unwrap(),
        };
        assert!(!external.is_inline());
        assert!(!format!("{external:?}").contains("SECRET"));
    }

    #[test]
    fn subtitle_validates_and_masks() {
        let sub = Subtitle::new(
            "sub-1",
            LanguageCode::parse("pt-br").unwrap(),
            HttpUrl::parse("https://example.com/s.srt?k=SECRET").unwrap(),
        )
        .unwrap()
        .with_label(Some(" Português ".into()));
        assert_eq!(sub.language().as_str(), "pt-BR");
        assert_eq!(sub.label(), Some("Português"));
        assert!(!format!("{sub:?}").contains("SECRET"));
        assert!(
            Subtitle::new(
                " ",
                LanguageCode::parse("en").unwrap(),
                HttpUrl::parse("https://example.com/s.srt").unwrap(),
            )
            .is_err()
        );
    }
}
