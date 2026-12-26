//! Stream metadata parsed from addon text (common addon shape).
//!
//! Addons encode everything a stream list needs as free text:
//! `name` is `"Provider\n1080p"`, `title`/`description` carry the
//! release name plus a line like `"👤 1.240 💾 8.4 GB ⚙️ YTS"`, and
//! `behaviorHints` may add `filename`/`videoSize`. This module turns
//! that into typed fields once, on the worker thread, with a single
//! allocation-light token scan: no regex, no lowercase copy of the
//! whole text, no dependency. The UI then only formats badges.
//!
//! Parsing is deliberately conservative: a field stays `None` unless
//! a known token proves it, so a badge never invents seeders, HDR or
//! a language the addon did not claim.

/// Video resolution tier, best first for sorting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Quality {
    /// Camera/telecine capture.
    Cam,
    /// 360p and below.
    Sd360,
    /// 480p.
    Sd480,
    /// 720p.
    Hd720,
    /// 1080p.
    Hd1080,
    /// 2160p / 4K.
    Uhd2160,
}

impl Quality {
    /// Badge label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Cam => "CAM",
            Self::Sd360 => "360p",
            Self::Sd480 => "480p",
            Self::Hd720 => "720p",
            Self::Hd1080 => "1080p",
            Self::Uhd2160 => "4K",
        }
    }
}

/// High-dynamic-range format claimed by the release name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hdr {
    /// HDR10 / generic HDR.
    Hdr10,
    /// HDR10+.
    Hdr10Plus,
    /// Dolby Vision.
    DolbyVision,
}

impl Hdr {
    /// Badge label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Hdr10 => "HDR",
            Self::Hdr10Plus => "HDR10+",
            Self::DolbyVision => "Dolby Vision",
        }
    }
}

/// Everything the stream card shows besides the title. All fields
/// optional: absence renders no badge, never a guess.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamMeta {
    /// Resolution tier.
    pub quality: Option<Quality>,
    /// HDR format.
    pub hdr: Option<Hdr>,
    /// Video codec label (`HEVC`, `H.264`, `AV1`, ...).
    pub codec: Option<&'static str>,
    /// Audio label (`Atmos`, `DTS-HD`, `DDP 5.1`, ...).
    pub audio: Option<String>,
    /// Seeders, when the addon reports them.
    pub seeders: Option<u32>,
    /// Size in bytes (hint first, parsed text second).
    pub size_bytes: Option<u64>,
    /// Provider/indexer (`YTS`, `RARBG`, ...) or addon name.
    pub source: Option<String>,
    /// Audio/dub languages as short codes (`PT-BR`, `EN`, ...).
    pub audio_languages: Vec<&'static str>,
    /// Subtitle languages as short codes.
    pub subtitle_languages: Vec<&'static str>,
    /// Dubbed audio claimed (`dublado`, `dubbed`, dual audio).
    pub dubbed: bool,
    /// Subtitles claimed (`legendado`, subtitle tracks present).
    pub subtitled: bool,
}

impl StreamMeta {
    /// Sort key: quality first, then a playable swarm (seeders),
    /// then HDR, then smaller size (faster start at equal quality).
    /// Higher is better; the caller sorts descending, stable, so
    /// equal keys keep addon order.
    #[must_use]
    pub fn sort_key(&self) -> (u8, u32, u8, std::cmp::Reverse<u64>) {
        (
            self.quality.map_or(0, |q| q as u8 + 1),
            self.seeders.unwrap_or(0),
            u8::from(self.hdr.is_some()),
            std::cmp::Reverse(self.size_bytes.unwrap_or(u64::MAX)),
        )
    }

    /// Human size (`8.4 GB`, `820 MB`), when known.
    #[must_use]
    pub fn size_label(&self) -> Option<String> {
        let bytes = self.size_bytes?;
        Some(if bytes >= 1_000_000_000 {
            format!("{:.1} GB", bytes as f64 / 1e9)
        } else if bytes >= 1_000_000 {
            format!("{} MB", bytes / 1_000_000)
        } else {
            format!("{} KB", bytes / 1_000)
        })
    }
}

/// Inputs for one parse: every text field an addon may fill, plus
/// the structured hints that outrank text.
pub struct MetaInput<'a> {
    /// Stream `name` (often `"Provider\n1080p"`).
    pub name: Option<&'a str>,
    /// Stream `title`.
    pub title: Option<&'a str>,
    /// Stream `description`.
    pub description: Option<&'a str>,
    /// `behaviorHints.filename`.
    pub filename: Option<&'a str>,
    /// `behaviorHints.videoSize`.
    pub video_size: Option<u64>,
    /// Addon display name (source fallback).
    pub addon_name: &'a str,
    /// Subtitle track language tags from the stream.
    pub subtitle_langs: &'a [Option<String>],
}

/// Parse one stream's metadata. Runs once per stream on the worker.
#[must_use]
pub fn parse(input: &MetaInput<'_>) -> StreamMeta {
    let mut meta = StreamMeta {
        size_bytes: input.video_size.filter(|size| *size > 0),
        ..StreamMeta::default()
    };
    // Provider is the first name line when a second line carries the
    // quality (provider shape); a one-line name is the provider too
    // unless it is only a quality token.
    if let Some(name) = input.name {
        let first = name.lines().next().unwrap_or("").trim();
        if !first.is_empty() && quality_of(first).is_none() {
            meta.source = Some(clean_line(first));
        }
    }
    for text in [input.name, input.title, input.description, input.filename]
        .into_iter()
        .flatten()
    {
        scan_text(text, &mut meta);
    }
    if meta.source.is_none() && !input.addon_name.trim().is_empty() {
        meta.source = Some(clean_line(input.addon_name));
    }
    for lang in input.subtitle_langs.iter().flatten() {
        if let Some(code) = language_code(lang) {
            push_unique(&mut meta.subtitle_languages, code);
        }
    }
    if !meta.subtitle_languages.is_empty() {
        meta.subtitled = true;
    }
    meta
}

/// Clean one display line: collapse whitespace (newlines included),
/// drop emoji/symbols and control chars, keep letters, digits and
/// the punctuation release names use. This is what stops a
/// multi-line addon title from drawing over the row below it.
#[must_use]
pub fn clean_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for ch in text.chars() {
        let keep = ch.is_alphanumeric()
            || matches!(
                ch,
                ' ' | '-'
                    | '.'
                    | ','
                    | ':'
                    | ';'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '\''
                    | '+'
                    | '&'
                    | '/'
                    | '!'
                    | '?'
                    | '%'
            );
        if !keep || ch.is_whitespace() {
            space = !out.is_empty();
            continue;
        }
        if space {
            out.push(' ');
            space = false;
        }
        out.push(ch);
    }
    out.trim().to_owned()
}

/// Whether [`clean_line`] would return `text` unchanged, so
/// per-redraw row building can skip the allocation for the common
/// already-clean label/detail.
#[must_use]
pub fn is_clean_line(text: &str) -> bool {
    let mut prev_space = true; // leading space would be trimmed
    for ch in text.chars() {
        let keep = ch.is_alphanumeric()
            || matches!(
                ch,
                ' ' | '-'
                    | '.'
                    | ','
                    | ':'
                    | ';'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '\''
                    | '+'
                    | '&'
                    | '/'
                    | '!'
                    | '?'
                    | '%'
            );
        if !keep {
            return false;
        }
        if ch == ' ' {
            if prev_space {
                return false;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
    }
    !prev_space || text.is_empty()
}

/// Release-name title: first meaningful line of title/description/
/// filename, with dot/underscore separators turned into spaces when
/// the line is filename-shaped. Falls back to the addon name line.
#[must_use]
pub fn display_title(input: &MetaInput<'_>) -> String {
    for text in [input.title, input.description, input.filename]
        .into_iter()
        .flatten()
    {
        for line in text.lines() {
            let cleaned = clean_line(line);
            // Skip the metadata line (seeders/size/source) and
            // lines that are only a quality token.
            if cleaned.is_empty()
                || quality_of(&cleaned).is_some() && cleaned.len() <= 12
                || is_meta_line(line)
            {
                continue;
            }
            return prettify_release(&cleaned);
        }
    }
    input
        .name
        .and_then(|name| name.lines().next())
        .map(clean_line)
        .filter(|line| !line.is_empty())
        .unwrap_or_else(|| "Stream".to_owned())
}

fn is_meta_line(line: &str) -> bool {
    line.contains('👤') || line.contains('💾') || line.contains('⚙')
}

/// `Movie.Name.2024.1080p.WEB-DL` -> `Movie Name 2024 1080p WEB-DL`.
/// Only when dots clearly separate words (no spaces), so a real
/// sentence title keeps its punctuation.
fn prettify_release(line: &str) -> String {
    let dots = line.matches('.').count();
    if dots >= 3 && !line.contains(' ') {
        let mut out = line.replace(['.', '_'], " ");
        // Drop a trailing container extension left as a word.
        for ext in [" mkv", " mp4", " avi", " webm", " m4v"] {
            if out.to_lowercase().ends_with(ext) {
                out.truncate(out.len() - ext.len());
                break;
            }
        }
        clean_line(&out)
    } else {
        line.replace('_', " ")
    }
}

fn push_unique(list: &mut Vec<&'static str>, code: &'static str) {
    if !list.contains(&code) {
        list.push(code);
    }
}

/// Normalize a language tag/name to a short badge code.
fn language_code(raw: &str) -> Option<&'static str> {
    let lower: String = raw
        .chars()
        .take(24)
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    let code = match lower.trim() {
        "pt" | "por" | "portuguese" | "português" | "pt-br" | "pob" | "brazilian" => "PT-BR",
        "en" | "eng" | "english" => "EN",
        "es" | "spa" | "spanish" | "español" | "espanol" => "ES",
        "fr" | "fra" | "fre" | "french" => "FR",
        "de" | "deu" | "ger" | "german" => "DE",
        "it" | "ita" | "italian" => "IT",
        "ja" | "jpn" | "japanese" => "JA",
        "ko" | "kor" | "korean" => "KO",
        "hi" | "hin" | "hindi" => "HI",
        "ru" | "rus" | "russian" => "RU",
        _ => return None,
    };
    Some(code)
}

fn quality_of(token: &str) -> Option<Quality> {
    Some(match token {
        "2160P" | "4K" | "UHD" => Quality::Uhd2160,
        "1080P" | "FHD" => Quality::Hd1080,
        "720P" | "HD" => Quality::Hd720,
        "480P" => Quality::Sd480,
        "360P" | "240P" => Quality::Sd360,
        "CAM" | "HDCAM" | "TS" | "HDTS" | "TELESYNC" => Quality::Cam,
        _ => return None,
    })
}

/// One pass over `text`, token by token. Tokens are alphanumeric
/// runs (plus inner `.`/`+`/`-` for `5.1`, `HDR10+`, `PT-BR`),
/// compared ASCII-uppercase without allocating: a token longer than
/// the longest keyword cannot match and is skipped cheaply, except
/// the numeric patterns (seeders/size) handled on the raw text.
fn scan_text(text: &str, meta: &mut StreamMeta) {
    scan_seeders_size_source(text, meta);
    let mut token = String::new();
    let mut previous = String::new();
    let flush = |token: &mut String, previous: &mut String, meta: &mut StreamMeta| {
        if !token.is_empty() {
            // Dot-separated pairs the release name glues together:
            // `5.1` channels and `H.264`/`H.265` codecs.
            match (previous.as_str(), token.as_str()) {
                ("5", "1") => apply_token("5.1", meta),
                ("7", "1") => apply_token("7.1", meta),
                ("2", "0") => apply_token("2.0", meta),
                ("H", "264") => apply_token("H.264", meta),
                ("H", "265") => apply_token("H.265", meta),
                _ => {}
            }
            apply_token(token, meta);
            previous.clear();
            previous.push_str(token);
            token.clear();
        }
    };
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        // Inner `-` only between letters (`DTS-HD`, `PT-BR`): in
        // `H.264-FLUX` it separates codec from release group.
        let inner_dash = ch == '-'
            && token.chars().all(|c| c.is_ascii_alphabetic())
            && chars.peek().is_some_and(|next| next.is_ascii_alphabetic());
        if ch.is_ascii_alphanumeric() || (ch == '+' || inner_dash) && !token.is_empty() {
            if token.len() < 24 {
                token.push(ch.to_ascii_uppercase());
            }
        } else {
            // Accented letters fold to their base for keyword
            // matching (`ÁUDIO` -> `AUDIO`, `DUBLADO` stays).
            let folded = fold_accent(ch);
            if folded.is_ascii_alphabetic() {
                if token.len() < 24 {
                    token.push(folded);
                }
            } else {
                flush(&mut token, &mut previous, meta);
            }
        }
    }
    flush(&mut token, &mut previous, meta);
}

fn fold_accent(ch: char) -> char {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' => 'A',
        'è' | 'é' | 'ê' | 'ë' | 'È' | 'É' | 'Ê' | 'Ë' => 'E',
        'ì' | 'í' | 'î' | 'ï' | 'Ì' | 'Í' | 'Î' | 'Ï' => 'I',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' => 'O',
        'ù' | 'ú' | 'û' | 'ü' | 'Ù' | 'Ú' | 'Û' | 'Ü' => 'U',
        'ç' | 'Ç' => 'C',
        'ñ' | 'Ñ' => 'N',
        _ => ch,
    }
}

fn apply_token(token: &str, meta: &mut StreamMeta) {
    let token = token.trim_matches(['.', '-', '+']);
    if token.is_empty() {
        return;
    }
    if let Some(quality) = quality_of(token) {
        // Keep the best tier claimed anywhere (name line usually
        // agrees with the release name; a stray `HD` in a group
        // name must not downgrade a real 1080p).
        if meta.quality.is_none_or(|current| quality > current) {
            meta.quality = Some(quality);
        }
        return;
    }
    // Compound release tokens glue codec/audio/channels together
    // (`DDP5.1`, `DTS-HD.MA.5.1`, `DDP5.1.Atmos` is two tokens).
    if token.starts_with("DDP") || token.starts_with("EAC3") {
        set_audio(meta, "DDP");
        if token == "DDP5" {
            apply_token("5.1", meta);
        }
    }
    if token.starts_with("DTS-HD") || token.starts_with("DTSHD") {
        set_audio(meta, "DTS-HD");
    }
    for channels in ["5.1", "7.1", "2.0"] {
        if token.ends_with(channels) && token.len() > channels.len() {
            apply_token(channels, meta);
        }
    }
    match token {
        "HDR10+" | "HDR10PLUS" => meta.hdr = Some(Hdr::Hdr10Plus),
        "HDR10" | "HDR" => {
            if meta.hdr.is_none() {
                meta.hdr = Some(Hdr::Hdr10);
            }
        }
        "DV" | "DOLBYVISION" | "DOVI" => meta.hdr = Some(Hdr::DolbyVision),
        "HEVC" | "X265" | "H265" | "H.265" => meta.codec = Some("HEVC"),
        "X264" | "H264" | "H.264" | "AVC" => {
            if meta.codec.is_none() {
                meta.codec = Some("H.264");
            }
        }
        "AV1" => meta.codec = Some("AV1"),
        "VP9" => meta.codec = Some("VP9"),
        "XVID" => meta.codec = Some("XviD"),
        "ATMOS" => set_audio(meta, "Atmos"),
        "TRUEHD" => set_audio(meta, "TrueHD"),
        "DTS-HD" | "DTSHD" => set_audio(meta, "DTS-HD"),
        "DTS" => set_audio(meta, "DTS"),
        "DDP" | "DD+" | "EAC3" | "E-AC-3" => set_audio(meta, "DDP"),
        "DD" | "AC3" => set_audio(meta, "DD"),
        "AAC" => set_audio(meta, "AAC"),
        "MP3" => set_audio(meta, "MP3"),
        "5.1" | "7.1" | "2.0" => {
            if let Some(audio) = &mut meta.audio
                && !audio.contains(token)
            {
                audio.push(' ');
                audio.push_str(token);
            }
        }
        "DUBLADO" | "DUBBED" | "DUB" => {
            meta.dubbed = true;
            push_unique(&mut meta.audio_languages, "PT-BR");
        }
        "LEGENDADO" | "LEGENDAS" | "SUBTITLED" | "SUBS" => {
            meta.subtitled = true;
            push_unique(&mut meta.subtitle_languages, "PT-BR");
        }
        "DUAL" => {
            meta.dubbed = true;
            push_unique(&mut meta.audio_languages, "PT-BR");
            push_unique(&mut meta.audio_languages, "EN");
        }
        "PT-BR" | "PTBR" | "PORTUGUES" | "BRAZILIAN" | "NACIONAL" => {
            push_unique(&mut meta.audio_languages, "PT-BR");
        }
        "ENGLISH" | "INGLES" => push_unique(&mut meta.audio_languages, "EN"),
        "SPANISH" | "ESPANOL" | "CASTELLANO" => push_unique(&mut meta.audio_languages, "ES"),
        "FRENCH" | "FRANCES" => push_unique(&mut meta.audio_languages, "FR"),
        "GERMAN" | "ALEMAO" => push_unique(&mut meta.audio_languages, "DE"),
        "ITALIAN" | "ITALIANO" => push_unique(&mut meta.audio_languages, "IT"),
        "JAPANESE" | "JAPONES" => push_unique(&mut meta.audio_languages, "JA"),
        "KOREAN" | "COREANO" => push_unique(&mut meta.audio_languages, "KO"),
        _ => {}
    }
}

fn set_audio(meta: &mut StreamMeta, label: &str) {
    // First (best) audio claim wins; `Atmos` after `DDP` upgrades.
    match meta.audio.as_deref() {
        None => meta.audio = Some(label.to_owned()),
        Some(current) if label == "Atmos" && !current.contains("Atmos") => {
            meta.audio = Some(format!("{current} Atmos"));
        }
        _ => {}
    }
}

/// The provider meta line and its textual cousins:
/// `👤 1.240 💾 8.4 GB ⚙️ YTS`, `Seeders: 123`, `Size: 700 MB`.
fn scan_seeders_size_source(text: &str, meta: &mut StreamMeta) {
    if meta.seeders.is_none() {
        meta.seeders = number_after(text, '👤')
            .or_else(|| number_after_word(text, "seeders"))
            .or_else(|| number_after_word(text, "seeds"))
            .and_then(|n| u32::try_from(n).ok());
    }
    if meta.size_bytes.is_none() {
        meta.size_bytes = size_after(text, '💾').or_else(|| scan_size(text));
    }
    if let Some(index) = text.find('⚙') {
        let rest = text[index + '⚙'.len_utf8()..].trim_start_matches(['️', ' ', ':']);
        let source = clean_line(rest.lines().next().unwrap_or(""));
        if !source.is_empty() {
            meta.source = Some(source);
        }
    }
}

/// Integer after a marker char, allowing `.`/`,`/` ` thousand
/// separators (`1.240`, `1,240`).
fn number_after(text: &str, marker: char) -> Option<u64> {
    let index = text.find(marker)?;
    parse_grouped_int(&text[index + marker.len_utf8()..])
}

fn number_after_word(text: &str, word: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    let index = lower.find(word)?;
    parse_grouped_int(&text[index + word.len()..])
}

fn parse_grouped_int(text: &str) -> Option<u64> {
    let text = text.trim_start_matches([' ', ':', '=']);
    let mut value: u64 = 0;
    let mut digits = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(digit) = ch.to_digit(10) {
            value = value.checked_mul(10)?.checked_add(u64::from(digit))?;
            digits += 1;
        } else if matches!(ch, '.' | ',')
            && digits > 0
            && chars.peek().is_some_and(|next| next.is_ascii_digit())
        {
            // Thousand separator only when digits follow; a
            // trailing sentence dot ends the number.
            continue;
        } else {
            break;
        }
    }
    (digits > 0).then_some(value)
}

fn size_after(text: &str, marker: char) -> Option<u64> {
    let index = text.find(marker)?;
    parse_size(&text[index + marker.len_utf8()..])
}

/// First `N[.N] GB|MB|GiB|MiB` in the text.
fn scan_size(text: &str) -> Option<u64> {
    for (index, _) in text.char_indices() {
        if text[index..].starts_with(|ch: char| ch.is_ascii_digit())
            && let Some(size) = parse_size(&text[index..])
        {
            return Some(size);
        }
    }
    None
}

fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim_start_matches([' ', ':', '=']);
    let mut end = 0usize;
    let mut seen_digit = false;
    let mut seen_dot = false;
    for (index, ch) in text.char_indices() {
        match ch {
            '0'..='9' => {
                seen_digit = true;
                end = index + 1;
            }
            '.' | ',' if seen_digit && !seen_dot => {
                seen_dot = true;
                end = index + 1;
            }
            _ => break,
        }
    }
    if !seen_digit {
        return None;
    }
    let number: f64 = text[..end].replace(',', ".").parse().ok()?;
    let unit = text[end..].trim_start();
    let multiplier = if unit.starts_with("GB") || unit.starts_with("GiB") {
        1e9
    } else if unit.starts_with("MB") || unit.starts_with("MiB") {
        1e6
    } else if unit.starts_with("KB") || unit.starts_with("KiB") {
        1e3
    } else {
        return None;
    };
    let bytes = number * multiplier;
    (bytes > 0. && bytes < 9e15).then_some(bytes as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input<'a>(name: &'a str, title: &'a str) -> MetaInput<'a> {
        MetaInput {
            name: Some(name),
            title: Some(title),
            description: None,
            filename: None,
            video_size: None,
            addon_name: "Torrentio",
            subtitle_langs: &[],
        }
    }

    #[test]
    fn torrentio_line_parses_every_badge_field() {
        let meta = parse(&input(
            "Torrentio\n1080p",
            "Duna.Parte.Dois.2024.1080p.WEB-DL.DDP5.1.Atmos.H.264-FLUX\n👤 1.240 💾 8.4 GB ⚙️ YTS",
        ));
        assert_eq!(meta.quality, Some(Quality::Hd1080));
        assert_eq!(meta.codec, Some("H.264"));
        assert_eq!(meta.audio.as_deref(), Some("DDP 5.1 Atmos"));
        assert_eq!(meta.seeders, Some(1240));
        assert_eq!(meta.size_bytes, Some(8_400_000_000));
        assert_eq!(meta.size_label().as_deref(), Some("8.4 GB"));
        assert_eq!(meta.source.as_deref(), Some("YTS"));
    }

    #[test]
    fn hdr_dolby_vision_and_hevc_win_over_plain_tokens() {
        let meta = parse(&input(
            "Torrentio\n4K HDR",
            "Movie.2024.2160p.WEB-DL.DV.HDR10+.HEVC.DTS-HD.MA.5.1\n👤 386 💾 24.7 GB ⚙️ Torrentio",
        ));
        assert_eq!(meta.quality, Some(Quality::Uhd2160));
        assert_eq!(meta.hdr, Some(Hdr::DolbyVision));
        assert_eq!(meta.codec, Some("HEVC"));
        assert_eq!(meta.audio.as_deref(), Some("DTS-HD 5.1"));
    }

    #[test]
    fn brazilian_dub_sub_and_dual_audio_languages() {
        let dubbed = parse(&input(
            "Brazilian Dub\n720p",
            "Filme.2024.720p.WEBRip.x264.Dublado.AAC\n👤 92 💾 1.9 GB",
        ));
        assert!(dubbed.dubbed);
        assert_eq!(dubbed.audio_languages, ["PT-BR"]);

        let dual = parse(&input(
            "Torrentio\n1080p",
            "Duna 2 (2024) 1080p Dual Audio PT-BR EN Legendado",
        ));
        assert!(dual.dubbed && dual.subtitled);
        assert_eq!(dual.audio_languages, ["PT-BR", "EN"]);
        assert_eq!(dual.subtitle_languages, ["PT-BR"]);
    }

    #[test]
    fn hints_outrank_text_and_subtitle_tracks_add_languages() {
        let langs = [Some("por".to_owned()), Some("eng".to_owned()), None];
        let meta = parse(&MetaInput {
            name: Some("Addon\n720p"),
            title: Some("Movie 720p 💾 9.9 GB"),
            description: None,
            filename: Some("Movie.720p.mkv"),
            video_size: Some(700_000_000),
            addon_name: "Addon",
            subtitle_langs: &langs,
        });
        assert_eq!(meta.size_bytes, Some(700_000_000));
        assert_eq!(meta.subtitle_languages, ["PT-BR", "EN"]);
        assert!(meta.subtitled);
    }

    #[test]
    fn clean_line_kills_newlines_and_emoji() {
        assert_eq!(clean_line("Torrentio\n1080p"), "Torrentio 1080p");
        for sample in [
            "Torrentio 1080p",
            "",
            "a",
            " leading",
            "trailing ",
            "double  space",
            "emoji 👤 here",
            "new\nline",
            "under_score",
            "Duna.Parte.Dois",
            "100% & more!",
        ] {
            assert_eq!(
                is_clean_line(sample),
                clean_line(sample) == sample,
                "{sample:?}"
            );
        }
        assert_eq!(clean_line("👤 10 💾 1 GB"), "10 1 GB");
        assert_eq!(
            display_title(&input(
                "Torrentio\n1080p",
                "Duna.Parte.Dois.2024.1080p.WEB-DL.mkv\n👤 5 💾 1 GB ⚙️ YTS",
            )),
            "Duna Parte Dois 2024 1080p WEB-DL"
        );
    }

    #[test]
    fn absent_metadata_stays_absent() {
        let meta = parse(&input("Some Addon", "Just a stream"));
        assert_eq!(meta.quality, None);
        assert_eq!(meta.seeders, None);
        assert_eq!(meta.size_bytes, None);
        assert_eq!(meta.hdr, None);
        assert_eq!(meta.source.as_deref(), Some("Some Addon"));
    }
}
