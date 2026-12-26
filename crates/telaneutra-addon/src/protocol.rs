//! Stremio-compatible addon protocol types and tolerant parsing.
//!
//! Parsing is pure (`&[u8]` in, typed value out) so it is testable against
//! JSON fixtures with no network. Addons in the wild deviate from the spec
//! constantly, so the parser is liberal in what it accepts:
//!
//! - unknown fields are ignored everywhere;
//! - numbers may arrive as strings (`"imdbRating": "8.1"`, `"fileIdx": "2"`)
//!   and strings as numbers (`"year": 1999` vs `"1999"`);
//! - list fields may be a single string instead of an array
//!   (`"genres": "Drama"`, `"types": "movie"`), and legacy spellings are
//!   understood (`genre`, `extraSupported`/`extraRequired`, stream
//!   `description` for `title`);
//! - a malformed entry inside a list is skipped, not fatal — one broken
//!   meta must not blank a whole catalog. A malformed top level (not an
//!   object, `metas` not an array, manifest without `id`) is a schema error.
//!
//! Types are this crate's own; nothing here depends on `telaneutra-core`.

use std::fmt;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::url::{encode_extra_component, mask_url_string};

// ---------------------------------------------------------------------------
// Resources and manifest
// ---------------------------------------------------------------------------

/// A resource an addon can serve. Unknown names are preserved so a future
/// resource kind does not break manifest parsing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ResourceKind {
    Catalog,
    Meta,
    Stream,
    Subtitles,
    Other(String),
}

impl ResourceKind {
    pub fn parse(name: &str) -> ResourceKind {
        match name {
            "catalog" => ResourceKind::Catalog,
            "meta" => ResourceKind::Meta,
            "stream" => ResourceKind::Stream,
            "subtitles" => ResourceKind::Subtitles,
            other => ResourceKind::Other(other.to_owned()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            ResourceKind::Catalog => "catalog",
            ResourceKind::Meta => "meta",
            ResourceKind::Stream => "stream",
            ResourceKind::Subtitles => "subtitles",
            ResourceKind::Other(name) => name,
        }
    }
}

impl Serialize for ResourceKind {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl fmt::Display for ResourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One entry of the manifest `resources` array. `types`/`id_prefixes` are
/// `None` when the resource inherits the manifest-level lists (the string
/// form `"stream"`), and `Some(vec![])` when it explicitly declares no
/// restriction.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResourceDef {
    pub name: ResourceKind,
    pub types: Option<Vec<String>>,
    pub id_prefixes: Option<Vec<String>>,
}

/// One catalog extra (`search`, `genre`, `skip`, …) a catalog accepts.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExtraDef {
    pub name: String,
    pub is_required: bool,
    pub options: Vec<String>,
    pub options_limit: Option<u32>,
}

/// One entry of the manifest `catalogs` array.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CatalogDef {
    pub media_type: String,
    pub id: String,
    pub name: Option<String>,
    pub extra: Vec<ExtraDef>,
}

impl CatalogDef {
    pub fn required_extras(&self) -> impl Iterator<Item = &str> {
        self.extra
            .iter()
            .filter(|extra| extra.is_required)
            .map(|extra| extra.name.as_str())
    }

    pub fn supports_extra(&self, name: &str) -> bool {
        self.extra.iter().any(|extra| extra.name == name)
    }
}

/// One field of the manifest `config` array (addon configuration form).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConfigField {
    pub key: String,
    /// `text`, `password`, `checkbox`, `select`, … as declared.
    pub field_type: String,
    pub title: Option<String>,
    pub default: Option<String>,
    pub options: Vec<String>,
    pub required: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ManifestBehaviorHints {
    pub configurable: bool,
    pub configuration_required: bool,
    pub adult: bool,
    pub p2p: bool,
}

/// Why a manifest does not cover a request. See [`Manifest::check_support`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnsupportedReason {
    /// Resource not declared in the manifest.
    ResourceNotDeclared,
    /// Media type not in the resource's (or manifest's) `types`.
    TypeNotDeclared,
    /// Content id matches none of the declared `idPrefixes`.
    IdPrefixNotDeclared,
    /// No catalog with that type/id is declared.
    CatalogNotDeclared,
}

impl fmt::Display for UnsupportedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            UnsupportedReason::ResourceNotDeclared => "resource not declared",
            UnsupportedReason::TypeNotDeclared => "type not declared for this resource",
            UnsupportedReason::IdPrefixNotDeclared => "id prefix not declared for this resource",
            UnsupportedReason::CatalogNotDeclared => "catalog not declared",
        };
        f.write_str(text)
    }
}

/// Parsed `manifest.json`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Manifest {
    pub id: String,
    pub version: String,
    pub name: String,
    pub description: Option<String>,
    pub logo: Option<String>,
    pub background: Option<String>,
    pub contact_email: Option<String>,
    pub resources: Vec<ResourceDef>,
    pub types: Vec<String>,
    pub id_prefixes: Vec<String>,
    pub catalogs: Vec<CatalogDef>,
    pub behavior_hints: ManifestBehaviorHints,
    pub config: Vec<ConfigField>,
}

impl Manifest {
    pub fn resource(&self, kind: &ResourceKind) -> Option<&ResourceDef> {
        self.resources.iter().find(|def| &def.name == kind)
    }

    pub fn catalog(&self, media_type: &str, catalog_id: &str) -> Option<&CatalogDef> {
        self.catalogs
            .iter()
            .find(|def| def.media_type.eq_ignore_ascii_case(media_type) && def.id == catalog_id)
    }

    /// Filtering gate run before any resource request: the manifest must
    /// declare the resource, the media type must be in the effective
    /// `types`, and (when `id` is given) the id must match an effective
    /// `idPrefixes` entry. An empty effective list means unrestricted.
    pub fn check_support(
        &self,
        kind: &ResourceKind,
        media_type: &str,
        id: Option<&str>,
    ) -> std::result::Result<(), UnsupportedReason> {
        let def = self
            .resource(kind)
            .ok_or(UnsupportedReason::ResourceNotDeclared)?;
        let types = def.types.as_ref().unwrap_or(&self.types);
        if !types.is_empty() && !types.iter().any(|t| t.eq_ignore_ascii_case(media_type)) {
            return Err(UnsupportedReason::TypeNotDeclared);
        }
        if let Some(id) = id {
            let prefixes = def.id_prefixes.as_ref().unwrap_or(&self.id_prefixes);
            if !prefixes.is_empty() && !prefixes.iter().any(|prefix| id.starts_with(prefix)) {
                return Err(UnsupportedReason::IdPrefixNotDeclared);
            }
        }
        Ok(())
    }

    pub fn supports(&self, kind: &ResourceKind, media_type: &str, id: Option<&str>) -> bool {
        self.check_support(kind, media_type, id).is_ok()
    }
}

// ---------------------------------------------------------------------------
// Meta
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct MetaBehaviorHints {
    pub default_video_id: Option<String>,
    pub has_scheduled_videos: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Trailer {
    /// YouTube id (`source`/`ytId` in the wire format).
    pub source: Option<String>,
    pub trailer_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetaLink {
    pub name: Option<String>,
    pub category: Option<String>,
    pub url: Option<String>,
}

/// One episode/video inside a full meta.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Video {
    pub id: String,
    pub title: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub released: Option<String>,
    pub overview: Option<String>,
    pub thumbnail: Option<String>,
    pub streams: Vec<Stream>,
}

/// A meta preview (catalog entry) or full meta (meta resource). Previews
/// simply have empty `videos` and fewer fields populated.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Meta {
    pub id: String,
    pub media_type: String,
    pub name: String,
    pub poster: Option<String>,
    pub poster_shape: Option<String>,
    pub background: Option<String>,
    pub logo: Option<String>,
    pub description: Option<String>,
    pub release_info: Option<String>,
    pub year: Option<i64>,
    pub imdb_rating: Option<f64>,
    pub genres: Vec<String>,
    pub cast: Vec<String>,
    pub director: Vec<String>,
    pub runtime: Option<String>,
    pub language: Option<String>,
    pub country: Option<String>,
    pub awards: Option<String>,
    pub website: Option<String>,
    pub trailers: Vec<Trailer>,
    pub links: Vec<MetaLink>,
    pub videos: Vec<Video>,
    pub behavior_hints: MetaBehaviorHints,
}

/// Catalog entries are meta previews; same type, fewer fields populated.
pub type MetaPreview = Meta;

// ---------------------------------------------------------------------------
// Streams and subtitles
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ProxyHeaders {
    pub request: Vec<(String, String)>,
    pub response: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct StreamBehaviorHints {
    pub not_web_ready: bool,
    pub binge_group: Option<String>,
    pub country_whitelist: Vec<String>,
    pub proxy_headers: Option<ProxyHeaders>,
    pub video_hash: Option<String>,
    pub video_size: Option<u64>,
    pub filename: Option<String>,
}

/// One playable stream. `Debug` masks `url` (stream URLs carry tokens);
/// the field itself is the real URL for the player.
#[derive(Clone, PartialEq, Serialize)]
pub struct Stream {
    pub name: Option<String>,
    /// `title`, falling back to `description` when only that is present.
    pub title: Option<String>,
    pub description: Option<String>,
    pub url: Option<String>,
    pub yt_id: Option<String>,
    pub info_hash: Option<String>,
    pub file_idx: Option<i64>,
    pub sources: Vec<String>,
    pub subtitles: Vec<Subtitle>,
    pub behavior_hints: StreamBehaviorHints,
}

impl fmt::Debug for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stream")
            .field("name", &self.name)
            .field("title", &self.title)
            .field("url", &self.url.as_deref().map(mask_url_string))
            .field("yt_id", &self.yt_id)
            .field("info_hash", &self.info_hash)
            .field("file_idx", &self.file_idx)
            .field("sources", &self.sources)
            .field("behavior_hints", &self.behavior_hints)
            .finish_non_exhaustive()
    }
}

/// One subtitle track. `Debug` masks `url` like [`Stream`].
#[derive(Clone, PartialEq, Serialize)]
pub struct Subtitle {
    pub id: Option<String>,
    pub url: String,
    pub lang: Option<String>,
}

impl fmt::Debug for Subtitle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subtitle")
            .field("id", &self.id)
            .field("url", &mask_url_string(&self.url))
            .field("lang", &self.lang)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CatalogResponse {
    pub metas: Vec<MetaPreview>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MetaResponse {
    /// `None` when the addon answers `{"meta": null}` (unknown id).
    pub meta: Option<Meta>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StreamResponse {
    pub streams: Vec<Stream>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SubtitlesResponse {
    pub subtitles: Vec<Subtitle>,
}

// ---------------------------------------------------------------------------
// Extra args
// ---------------------------------------------------------------------------

/// Ordered extra args for catalog/subtitles requests, encoded into the path
/// as `key=value&key=value` with both sides percent-encoded so a value can
/// never break out of its pair.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtraArgs(Vec<(String, String)>);

impl ExtraArgs {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set a key, replacing any existing value for it.
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
        let key = key.into();
        let value = value.into();
        if let Some(slot) = self.0.iter_mut().find(|(k, _)| *k == key) {
            slot.1 = value;
        } else {
            self.0.push((key, value));
        }
        self
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Path-segment encoding: `search=the%20matrix&skip=100`.
    pub fn encode(&self) -> String {
        self.0
            .iter()
            .map(|(k, v)| {
                format!(
                    "{}={}",
                    encode_extra_component(k),
                    encode_extra_component(v)
                )
            })
            .collect::<Vec<_>>()
            .join("&")
    }
}

impl FromIterator<(String, String)> for ExtraArgs {
    fn from_iter<T: IntoIterator<Item = (String, String)>>(iter: T) -> Self {
        let mut args = ExtraArgs::new();
        for (key, value) in iter {
            args.set(key, value);
        }
        args
    }
}

/// Typed catalog extras; anything else goes in `extra`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogExtra {
    pub search: Option<String>,
    pub genre: Option<String>,
    pub skip: Option<u32>,
    pub extra: ExtraArgs,
}

impl From<CatalogExtra> for ExtraArgs {
    fn from(catalog: CatalogExtra) -> ExtraArgs {
        let mut args = catalog.extra;
        if let Some(search) = catalog.search {
            args.set("search", search);
        }
        if let Some(genre) = catalog.genre {
            args.set("genre", genre);
        }
        if let Some(skip) = catalog.skip {
            args.set("skip", skip.to_string());
        }
        args
    }
}

/// Typed subtitles extras; anything else goes in `extra`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubtitlesExtra {
    pub video_hash: Option<String>,
    pub video_size: Option<u64>,
    pub filename: Option<String>,
    pub extra: ExtraArgs,
}

impl From<SubtitlesExtra> for ExtraArgs {
    fn from(subtitles: SubtitlesExtra) -> ExtraArgs {
        let mut args = subtitles.extra;
        if let Some(hash) = subtitles.video_hash {
            args.set("videoHash", hash);
        }
        if let Some(size) = subtitles.video_size {
            args.set("videoSize", size.to_string());
        }
        if let Some(filename) = subtitles.filename {
            args.set("filename", filename);
        }
        args
    }
}

// ---------------------------------------------------------------------------
// Tolerant extraction helpers
// ---------------------------------------------------------------------------

type Object = Map<String, Value>;

fn schema_error(resource: &'static str) -> Error {
    Error::Schema {
        resource,
        line: 0,
        column: 0,
    }
}

fn parse_top_level(bytes: &[u8], resource: &'static str) -> Result<Object> {
    let value: Value = serde_json::from_slice(bytes).map_err(|err| Error::Schema {
        resource,
        line: err.line(),
        column: err.column(),
    })?;
    match value {
        Value::Object(object) => Ok(object),
        _ => Err(schema_error(resource)),
    }
}

/// String field, coercing numbers/bools some addons emit unquoted.
fn get_string(object: &Object, key: &str) -> Option<String> {
    match object.get(key)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn get_bool(object: &Object, key: &str) -> bool {
    match object.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        Some(Value::Number(n)) => n.as_i64().is_some_and(|v| v != 0),
        _ => false,
    }
}

fn get_i64(object: &Object, key: &str) -> Option<i64> {
    match object.get(key)? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn get_u64(object: &Object, key: &str) -> Option<u64> {
    match object.get(key)? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().map(|f| f as u64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn get_f64(object: &Object, key: &str) -> Option<f64> {
    match object.get(key)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// String list: array of strings (numbers coerced, junk skipped) or a single
/// string. `None` when the key is absent entirely — the distinction matters
/// for resource `types`/`idPrefixes` inheritance.
fn get_string_list(object: &Object, key: &str) -> Option<Vec<String>> {
    match object.get(key)? {
        Value::Array(items) => Some(
            items
                .iter()
                .filter_map(|item| match item {
                    Value::String(s) if !s.is_empty() => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .collect(),
        ),
        Value::String(s) if !s.is_empty() => Some(vec![s.clone()]),
        Value::Null => None,
        _ => Some(Vec::new()),
    }
}

fn string_list(object: &Object, key: &str) -> Vec<String> {
    get_string_list(object, key).unwrap_or_default()
}

/// Object list under `key`; missing/null means empty, a non-array is a
/// schema error at the top level but tolerated (empty) when nested.
fn get_object_list<'a>(
    object: &'a Object,
    key: &str,
    resource: &'static str,
) -> Result<Vec<&'a Object>> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => Ok(items.iter().filter_map(|item| item.as_object()).collect()),
        Some(_) => Err(schema_error(resource)),
    }
}

fn nested_object_list<'a>(object: &'a Object, key: &str) -> Vec<&'a Object> {
    match object.get(key) {
        Some(Value::Array(items)) => items.iter().filter_map(|item| item.as_object()).collect(),
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Manifest parsing
// ---------------------------------------------------------------------------

pub fn parse_manifest(bytes: &[u8]) -> Result<Manifest> {
    let object = parse_top_level(bytes, "manifest")?;
    let id = get_string(&object, "id").ok_or_else(|| schema_error("manifest"))?;
    let name = get_string(&object, "name").unwrap_or_else(|| id.clone());
    let version = get_string(&object, "version").unwrap_or_else(|| "0.0.0".to_owned());

    let resources = match object.get("resources") {
        Some(Value::Array(items)) => items.iter().filter_map(parse_resource_def).collect(),
        _ => Vec::new(),
    };
    let catalogs = nested_object_list(&object, "catalogs")
        .into_iter()
        .filter_map(parse_catalog_def)
        .collect();
    let config = nested_object_list(&object, "config")
        .into_iter()
        .filter_map(parse_config_field)
        .collect();
    let hints = object
        .get("behaviorHints")
        .and_then(Value::as_object)
        .map(|hints| ManifestBehaviorHints {
            configurable: get_bool(hints, "configurable"),
            configuration_required: get_bool(hints, "configurationRequired"),
            adult: get_bool(hints, "adult"),
            p2p: get_bool(hints, "p2p"),
        })
        .unwrap_or_default();

    Ok(Manifest {
        id,
        version,
        name,
        description: get_string(&object, "description"),
        logo: get_string(&object, "logo"),
        background: get_string(&object, "background"),
        contact_email: get_string(&object, "contactEmail"),
        resources,
        types: string_list(&object, "types"),
        id_prefixes: string_list(&object, "idPrefixes"),
        catalogs,
        behavior_hints: hints,
        config,
    })
}

fn parse_resource_def(value: &Value) -> Option<ResourceDef> {
    match value {
        Value::String(name) if !name.is_empty() => Some(ResourceDef {
            name: ResourceKind::parse(name),
            types: None,
            id_prefixes: None,
        }),
        Value::Object(object) => {
            let name = get_string(object, "name")?;
            Some(ResourceDef {
                name: ResourceKind::parse(&name),
                types: get_string_list(object, "types"),
                id_prefixes: get_string_list(object, "idPrefixes"),
            })
        }
        _ => None,
    }
}

fn parse_catalog_def(object: &Object) -> Option<CatalogDef> {
    let media_type = get_string(object, "type")?;
    let id = get_string(object, "id")?;

    let mut extra: Vec<ExtraDef> = nested_object_list(object, "extra")
        .into_iter()
        .filter_map(|entry| {
            Some(ExtraDef {
                name: get_string(entry, "name")?,
                is_required: get_bool(entry, "isRequired"),
                options: string_list(entry, "options"),
                options_limit: get_u64(entry, "optionsLimit").map(|v| v as u32),
            })
        })
        .collect();
    // Legacy shape: extraSupported/extraRequired name lists.
    let required = string_list(object, "extraRequired");
    for name in string_list(object, "extraSupported") {
        if !extra.iter().any(|entry| entry.name == name) {
            extra.push(ExtraDef {
                is_required: required.contains(&name),
                name,
                options: Vec::new(),
                options_limit: None,
            });
        }
    }
    for name in required {
        if !extra.iter().any(|entry| entry.name == name) {
            extra.push(ExtraDef {
                name,
                is_required: true,
                options: Vec::new(),
                options_limit: None,
            });
        }
    }

    Some(CatalogDef {
        media_type,
        id,
        name: get_string(object, "name"),
        extra,
    })
}

fn parse_config_field(object: &Object) -> Option<ConfigField> {
    Some(ConfigField {
        key: get_string(object, "key")?,
        field_type: get_string(object, "type").unwrap_or_else(|| "text".to_owned()),
        title: get_string(object, "title"),
        default: get_string(object, "default"),
        options: string_list(object, "options"),
        required: get_bool(object, "required"),
    })
}

// ---------------------------------------------------------------------------
// Meta parsing
// ---------------------------------------------------------------------------

fn parse_meta_object(object: &Object) -> Option<Meta> {
    let id = get_string(object, "id")?;
    let media_type = get_string(object, "type")?;
    let name = get_string(object, "name")?;

    let release_info = get_string(object, "releaseInfo").or_else(|| get_string(object, "year"));
    let year = get_i64(object, "year").or_else(|| {
        release_info
            .as_deref()
            .and_then(|info| info.get(..4))
            .and_then(|prefix| prefix.parse().ok())
    });
    let mut genres = string_list(object, "genres");
    if genres.is_empty() {
        genres = string_list(object, "genre");
    }
    let hints = object
        .get("behaviorHints")
        .and_then(Value::as_object)
        .map(|hints| MetaBehaviorHints {
            default_video_id: get_string(hints, "defaultVideoId"),
            has_scheduled_videos: get_bool(hints, "hasScheduledVideos"),
        })
        .unwrap_or_default();

    Some(Meta {
        id,
        media_type,
        name,
        poster: get_string(object, "poster"),
        poster_shape: get_string(object, "posterShape"),
        background: get_string(object, "background"),
        logo: get_string(object, "logo"),
        description: get_string(object, "description"),
        release_info,
        year,
        imdb_rating: get_f64(object, "imdbRating"),
        genres,
        cast: string_list(object, "cast"),
        director: string_list(object, "director"),
        runtime: get_string(object, "runtime"),
        language: get_string(object, "language"),
        country: get_string(object, "country"),
        awards: get_string(object, "awards"),
        website: get_string(object, "website"),
        trailers: parse_trailers(object),
        links: nested_object_list(object, "links")
            .into_iter()
            .map(|link| MetaLink {
                name: get_string(link, "name"),
                category: get_string(link, "category"),
                url: get_string(link, "url"),
            })
            .collect(),
        videos: nested_object_list(object, "videos")
            .into_iter()
            .filter_map(parse_video)
            .collect(),
        behavior_hints: hints,
    })
}

fn parse_trailers(object: &Object) -> Vec<Trailer> {
    match object.get("trailers") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(source) => Some(Trailer {
                    source: Some(source.clone()),
                    trailer_type: None,
                }),
                Value::Object(trailer) => Some(Trailer {
                    source: get_string(trailer, "source").or_else(|| get_string(trailer, "ytId")),
                    trailer_type: get_string(trailer, "type"),
                }),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_video(object: &Object) -> Option<Video> {
    Some(Video {
        id: get_string(object, "id")?,
        title: get_string(object, "title").or_else(|| get_string(object, "name")),
        season: get_i64(object, "season"),
        episode: get_i64(object, "episode"),
        released: get_string(object, "released"),
        overview: get_string(object, "overview").or_else(|| get_string(object, "description")),
        thumbnail: get_string(object, "thumbnail"),
        streams: nested_object_list(object, "streams")
            .into_iter()
            .filter_map(parse_stream)
            .collect(),
    })
}

pub fn parse_catalog(bytes: &[u8]) -> Result<CatalogResponse> {
    let object = parse_top_level(bytes, "catalog")?;
    let metas = get_object_list(&object, "metas", "catalog")?
        .into_iter()
        .filter_map(parse_meta_object)
        .collect();
    Ok(CatalogResponse { metas })
}

pub fn parse_meta(bytes: &[u8]) -> Result<MetaResponse> {
    let object = parse_top_level(bytes, "meta")?;
    let meta = match object.get("meta") {
        None | Some(Value::Null) => None,
        Some(Value::Object(meta)) => {
            Some(parse_meta_object(meta).ok_or_else(|| schema_error("meta"))?)
        }
        Some(_) => return Err(schema_error("meta")),
    };
    Ok(MetaResponse { meta })
}

// ---------------------------------------------------------------------------
// Stream / subtitles parsing
// ---------------------------------------------------------------------------

fn parse_stream(object: &Object) -> Option<Stream> {
    let url = get_string(object, "url");
    let yt_id = get_string(object, "ytId");
    let info_hash = get_string(object, "infoHash");
    if url.is_none() && yt_id.is_none() && info_hash.is_none() {
        // Nothing playable; skip rather than surface a dead entry.
        return None;
    }
    let description = get_string(object, "description");
    let title = get_string(object, "title").or_else(|| description.clone());
    let hints = object
        .get("behaviorHints")
        .and_then(Value::as_object)
        .map(parse_stream_hints)
        .unwrap_or_default();

    Some(Stream {
        name: get_string(object, "name"),
        title,
        description,
        url,
        yt_id,
        info_hash,
        file_idx: get_i64(object, "fileIdx"),
        sources: string_list(object, "sources"),
        subtitles: nested_object_list(object, "subtitles")
            .into_iter()
            .filter_map(parse_subtitle)
            .collect(),
        behavior_hints: hints,
    })
}

fn parse_stream_hints(object: &Object) -> StreamBehaviorHints {
    let proxy_headers = object
        .get("proxyHeaders")
        .and_then(Value::as_object)
        .map(|headers| ProxyHeaders {
            request: header_pairs(headers.get("request")),
            response: header_pairs(headers.get("response")),
        });
    StreamBehaviorHints {
        not_web_ready: get_bool(object, "notWebReady"),
        binge_group: get_string(object, "bingeGroup"),
        country_whitelist: string_list(object, "countryWhitelist"),
        proxy_headers,
        video_hash: get_string(object, "videoHash"),
        video_size: get_u64(object, "videoSize"),
        filename: get_string(object, "filename"),
    }
}

fn header_pairs(value: Option<&Value>) -> Vec<(String, String)> {
    match value {
        Some(Value::Object(headers)) => headers
            .iter()
            .filter_map(|(name, value)| match value {
                Value::String(v) => Some((name.clone(), v.clone())),
                Value::Number(n) => Some((name.clone(), n.to_string())),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_subtitle(object: &Object) -> Option<Subtitle> {
    Some(Subtitle {
        id: get_string(object, "id"),
        url: get_string(object, "url")?,
        lang: get_string(object, "lang"),
    })
}

pub fn parse_streams(bytes: &[u8]) -> Result<StreamResponse> {
    let object = parse_top_level(bytes, "stream")?;
    let streams = get_object_list(&object, "streams", "stream")?
        .into_iter()
        .filter_map(parse_stream)
        .collect();
    Ok(StreamResponse { streams })
}

pub fn parse_subtitles(bytes: &[u8]) -> Result<SubtitlesResponse> {
    let object = parse_top_level(bytes, "subtitles")?;
    let subtitles = get_object_list(&object, "subtitles", "subtitles")?
        .into_iter()
        .filter_map(parse_subtitle)
        .collect();
    Ok(SubtitlesResponse { subtitles })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_args_encoding_cannot_break_out() {
        let mut args = ExtraArgs::new();
        args.set("search", "a&skip=9999");
        args.set("skip", "100");
        args.set("skip", "200"); // replaces
        assert_eq!(args.encode(), "search=a%26skip%3D9999&skip=200");
        assert_eq!(args.get("skip"), Some("200"));
    }

    #[test]
    fn typed_extras_convert() {
        let args: ExtraArgs = CatalogExtra {
            search: Some("the matrix".into()),
            skip: Some(100),
            ..Default::default()
        }
        .into();
        assert_eq!(args.encode(), "search=the%20matrix&skip=100");
        let args: ExtraArgs = SubtitlesExtra {
            video_hash: Some("abc".into()),
            video_size: Some(42),
            filename: Some("a b.mkv".into()),
            ..Default::default()
        }
        .into();
        assert_eq!(
            args.encode(),
            "videoHash=abc&videoSize=42&filename=a%20b.mkv"
        );
    }

    #[test]
    fn resource_filtering_inherits_and_overrides() {
        let manifest = parse_manifest(
            br#"{
                "id": "org.example", "version": "1.0.0", "name": "Example",
                "resources": [
                    "catalog",
                    {"name": "stream", "types": ["movie"], "idPrefixes": ["tt"]},
                    {"name": "meta", "types": [], "idPrefixes": []}
                ],
                "types": ["movie", "series"],
                "idPrefixes": ["tt", "kitsu:"],
                "catalogs": []
            }"#,
        )
        .unwrap();
        // String resource inherits manifest types/prefixes.
        assert!(manifest.supports(&ResourceKind::Catalog, "series", None));
        assert!(!manifest.supports(&ResourceKind::Catalog, "channel", None));
        // Object resource overrides both lists.
        assert!(manifest.supports(&ResourceKind::Stream, "movie", Some("tt123")));
        assert!(!manifest.supports(&ResourceKind::Stream, "series", Some("tt123")));
        assert!(!manifest.supports(&ResourceKind::Stream, "movie", Some("kitsu:1")));
        // Explicit empty lists mean unrestricted.
        assert!(manifest.supports(&ResourceKind::Meta, "channel", Some("anything")));
        // Undeclared resource.
        assert_eq!(
            manifest.check_support(&ResourceKind::Subtitles, "movie", Some("tt1")),
            Err(UnsupportedReason::ResourceNotDeclared)
        );
    }

    #[test]
    fn schema_errors_do_not_echo_values() {
        let err = parse_manifest(br#"{"id": "x", "name": "#).unwrap_err();
        assert!(matches!(
            err,
            Error::Schema {
                resource: "manifest",
                ..
            }
        ));
        assert!(parse_manifest(br#"{"name": "no id"}"#).is_err());
        assert!(parse_catalog(br#"{"metas": {"id": "tt1"}}"#).is_err());
        assert!(parse_catalog(br#"{}"#).unwrap().metas.is_empty());
        assert!(parse_meta(br#"{"meta": null}"#).unwrap().meta.is_none());
    }
}
