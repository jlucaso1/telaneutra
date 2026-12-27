//! Zero-dependency UI localization: typed static string tables.
//!
//! One [`Strings`] struct lists every user-visible string as a
//! `&'static str` field; each [`Locale`] owns one complete `const`
//! table. Lookup is a match plus a field read: no hash map, no
//! allocation, no runtime parsing, no dependency. The compiler
//! rejects an incomplete table, so a new string cannot ship
//! untranslated and a new language cannot ship half done.
//!
//! Adding a language is three edits in this file: add a [`Locale`]
//! variant, add it to [`Locale::ALL`], and write its table (copy
//! [`EN`] and translate; missing fields are compile errors).
//! Templates carry `{name}` placeholders filled by [`fill`], which
//! allocates only for the already-owned status/row text it builds.
//!
//! English is the default and the language of the codebase and
//! docs; other tables are data, not prose. Language names in the
//! settings row stay in their native form (`English`,
//! `Português`) so users can find their language from any locale.

use telaneutra_core::LanguageCode;

/// A UI language with a complete string table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Locale {
    /// English (default).
    #[default]
    En,
    /// Portuguese (Brazil).
    Pt,
}

impl Locale {
    /// Every locale, in settings-cycle order.
    pub const ALL: [Locale; 2] = [Locale::En, Locale::Pt];

    /// BCP 47 tag persisted in preferences.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Locale::En => "en",
            Locale::Pt => "pt-BR",
        }
    }

    /// Native name, shown untranslated in the settings row.
    #[must_use]
    pub const fn native_name(self) -> &'static str {
        match self {
            Locale::En => "English",
            Locale::Pt => "Português",
        }
    }

    /// The complete static table for this locale.
    #[must_use]
    pub const fn strings(self) -> &'static Strings {
        match self {
            Locale::En => &EN,
            Locale::Pt => &PT,
        }
    }

    /// Next locale in [`Locale::ALL`], wrapping.
    #[must_use]
    pub fn next(self) -> Locale {
        let index = Self::ALL.iter().position(|l| *l == self).unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }

    /// Locale for a persisted preference tag. Matches on the
    /// primary subtag (`pt`, `pt-BR`, `pt-PT` all select
    /// Portuguese); anything without a table falls back to
    /// English, so a preference written by a newer build with
    /// more languages still loads here.
    #[must_use]
    pub fn from_language_code(code: &LanguageCode) -> Locale {
        match code.primary() {
            "pt" => Locale::Pt,
            _ => Locale::En,
        }
    }
}

/// Fill `{name}` placeholders in a template. Unknown placeholders
/// stay verbatim, so a typo shows up in the UI instead of
/// panicking or silently dropping text.
#[must_use]
pub fn fill(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let Some(close) = rest[open..].find('}') else {
            break;
        };
        let name = &rest[open + 1..open + close];
        match args.iter().find(|(key, _)| *key == name) {
            Some((_, value)) => {
                out.push_str(&rest[..open]);
                out.push_str(value);
                rest = &rest[open + close + 1..];
            }
            None => {
                out.push_str(&rest[..open + close + 1]);
                rest = &rest[open + close + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Every user-visible string. Field docs are the English text;
/// templates note their placeholders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Strings {
    /// `Home`
    pub home: &'static str,
    /// `Library`
    pub library: &'static str,
    /// `Addons`
    pub addons: &'static str,
    /// `Settings`
    pub settings: &'static str,
    /// `Login`
    pub login: &'static str,
    /// `Streams`
    pub streams: &'static str,
    /// `Playback`
    pub playback: &'static str,
    /// `Dubbed`
    pub dubbed: &'static str,
    /// `Subtitled`
    pub subtitled: &'static str,
    /// `{count} seeds`
    pub seeds: &'static str,
    /// `{pct}% watched`
    pub watched: &'static str,
    /// `Nothing to continue yet`
    pub nothing_to_continue: &'static str,
    /// `Library is empty`
    pub library_empty: &'static str,
    /// `Install an addon or sign in to sync`
    pub install_or_sign_in: &'static str,
    /// `Paste the addon URL (Ctrl+V)`
    pub paste_addon_url: &'static str,
    /// `Paste the manifest.json URL (Ctrl+V)`
    pub paste_manifest_url: &'static str,
    /// `Installing...`
    pub installing: &'static str,
    /// `Install addon`
    pub install_addon: &'static str,
    /// `No addons installed`
    pub no_addons: &'static str,
    /// `Addons come only from URLs you provide`
    pub addons_only_your_urls: &'static str,
    /// `Addon`
    pub addon: &'static str,
    /// `local`
    pub local: &'static str,
    /// `account`
    pub account: &'static str,
    /// `Language`
    pub language: &'static str,
    /// `Theme`
    pub theme: &'static str,
    /// `system`
    pub theme_system: &'static str,
    /// `light`
    pub theme_light: &'static str,
    /// `dark`
    pub theme_dark: &'static str,
    /// `Subtitles`
    pub subtitles: &'static str,
    /// `Audio`
    pub audio: &'static str,
    /// `no audio tracks`
    pub no_audio_tracks: &'static str,
    /// `Mute`
    pub mute: &'static str,
    /// `Unmute`
    pub unmute: &'static str,
    /// `Autoplay next episode`
    pub autoplay_next: &'static str,
    /// `Hardware decoding`
    pub hardware_decoding: &'static str,
    /// `Telemetry`
    pub telemetry: &'static str,
    /// `on`
    pub on: &'static str,
    /// `off`
    pub off: &'static str,
    /// `auto`
    pub auto: &'static str,
    /// `Signed in`
    pub signed_in: &'static str,
    /// `{addons} account addons, {items} library items`
    pub account_summary: &'static str,
    /// `Sign out`
    pub sign_out: &'static str,
    /// `Link code: {code}`
    pub link_code: &'static str,
    /// `Creating link code...`
    pub creating_link_code: &'static str,
    /// `Cancel`
    pub cancel: &'static str,
    /// `Back also cancels`
    pub back_also_cancels: &'static str,
    /// `Signing in...`
    pub signing_in: &'static str,
    /// `Sign in with link code`
    pub sign_in_link: &'static str,
    /// `Recommended: password never touches this app`
    pub sign_in_link_detail: &'static str,
    /// `Email (Ctrl+V pastes)`
    pub email_placeholder: &'static str,
    /// `Ctrl+V pastes, Ctrl+C copies`
    pub email_detail: &'static str,
    /// `Password (Ctrl+V pastes)`
    pub password_placeholder: &'static str,
    /// `Ctrl+V pastes; copying is disabled`
    pub password_detail: &'static str,
    /// `Sign in with password`
    pub sign_in_password: &'static str,
    /// `No work selected`
    pub no_work_selected: &'static str,
    /// `Loading streams for {title}...`
    pub loading_streams: &'static str,
    /// `Asking installed addons`
    pub asking_addons: &'static str,
    /// `Could not load streams`
    pub could_not_load_streams: &'static str,
    /// `No playable streams`
    pub no_playable_streams: &'static str,
    /// `Addons returned nothing this client can play`
    pub addons_returned_nothing: &'static str,
    /// `Play`
    pub play: &'static str,
    /// `Pause`
    pub pause: &'static str,
    /// `opening...`
    pub opening: &'static str,
    /// `buffered {seconds}s`
    pub buffered: &'static str,
    /// `ttff {ttff} - stalls {stalls} ({seconds}s) - frames {frames}`
    pub metrics: &'static str,
    /// `track {track} {language}`
    pub subtitle_track: &'static str,
    /// `no subtitle tracks`
    pub no_subtitle_tracks: &'static str,
    /// `Back 10s`
    pub back_10s: &'static str,
    /// `Forward 10s`
    pub forward_10s: &'static str,
    /// `Stop`
    pub stop: &'static str,
    /// `Text truncated at the {max}-character limit`
    pub text_truncated: &'static str,
    /// `Copying is disabled in the password field`
    pub copy_disabled_password: &'static str,
    /// `Nothing to copy`
    pub nothing_to_copy: &'static str,
    /// `Copied`
    pub copied: &'static str,
    /// `Cut`
    pub cut_done: &'static str,
    /// `Selection deleted (passwords never copy)`
    pub selection_deleted: &'static str,
    /// `Select text to cut (Shift+arrows)`
    pub select_text_to_cut: &'static str,
    /// `Link sign-in cancelled`
    pub link_cancelled: &'static str,
    /// `Install an addon first to get streams`
    pub install_addon_first: &'static str,
    /// `Signing out...`
    pub signing_out: &'static str,
    /// `Install already in progress`
    pub install_in_progress: &'static str,
    /// `Paste or type the addon URL first`
    pub paste_or_type_url_first: &'static str,
    /// `Invalid addon URL: {error}`
    pub invalid_addon_url: &'static str,
    /// `Already installed: {url}`
    pub already_installed: &'static str,
    /// `Installing {url}...`
    pub installing_url: &'static str,
    /// `Enter email and password (Ctrl+V pastes)`
    pub enter_email_password: &'static str,
    /// `Invalid email: check the pasted address`
    pub invalid_email: &'static str,
    /// `Installed {name} ({catalogs} catalogs)`
    pub installed: &'static str,
    /// `Install failed for {url}: {message}`
    pub install_failed: &'static str,
    /// `Signed in as {email}`
    pub signed_in_as: &'static str,
    /// `Sign-in failed: {message}`
    pub sign_in_failed: &'static str,
    /// `Signed out`
    pub signed_out: &'static str,
    /// `Finished {title}`
    pub finished: &'static str,
    /// `Clipboard is empty or unavailable`
    pub clipboard_empty: &'static str,
    /// `Could not access the clipboard`
    pub clipboard_unavailable: &'static str,
    /// `local only`
    pub local_only: &'static str,
    /// `Director`
    pub director: &'static str,
    /// `Cast`
    pub cast: &'static str,
    /// `Loading details...`
    pub loading_details: &'static str,
    /// `{count} options`
    pub stream_options: &'static str,
    /// `Esc back`
    pub esc_back: &'static str,
    /// `Buffering...`
    pub buffering: &'static str,
    /// `Seeking...`
    pub seeking: &'static str,
    /// `Space play/pause  Left/Right seek  C subtitles  S stop  Esc back`
    pub playback_hint: &'static str,
    /// `ttff {ttff}  stalls {stalls} ({seconds}s)  frames {frames} dropped {dropped}  {backend}`
    pub hud_metrics: &'static str,
    /// `peers {peers}  down {rate} MB/s  {pct}%  pieces {have}/{total}`
    pub hud_torrent: &'static str,
    /// `Download LGPL FFmpeg ({mb} MB) to enable playback`
    pub ffmpeg_download: &'static str,
    /// `Your system FFmpeg cannot be used; this verified build stays in telaneutra's cache`
    pub ffmpeg_download_detail: &'static str,
    /// `Downloading FFmpeg... {pct}%`
    pub ffmpeg_downloading: &'static str,
    /// `FFmpeg ready`
    pub ffmpeg_ready: &'static str,
    /// `FFmpeg download failed: {message}`
    pub ffmpeg_download_failed: &'static str,
}

/// English table.
pub static EN: Strings = Strings {
    home: "Home",
    library: "Library",
    addons: "Addons",
    settings: "Settings",
    login: "Login",
    streams: "Streams",
    playback: "Playback",
    dubbed: "Dubbed",
    subtitled: "Subtitled",
    seeds: "{count} seeds",
    watched: "{pct}% watched",
    nothing_to_continue: "Nothing to continue yet",
    library_empty: "Library is empty",
    install_or_sign_in: "Install an addon or sign in to sync",
    paste_addon_url: "Paste the addon URL (Ctrl+V)",
    paste_manifest_url: "Paste the manifest.json URL (Ctrl+V)",
    installing: "Installing...",
    install_addon: "Install addon",
    no_addons: "No addons installed",
    addons_only_your_urls: "Addons come only from URLs you provide",
    addon: "Addon",
    local: "local",
    account: "account",
    language: "Language",
    theme: "Theme",
    theme_system: "system",
    theme_light: "light",
    theme_dark: "dark",
    subtitles: "Subtitles",
    audio: "Audio",
    no_audio_tracks: "no audio tracks",
    mute: "Mute",
    unmute: "Unmute",
    autoplay_next: "Autoplay next episode",
    hardware_decoding: "Hardware decoding",
    telemetry: "Telemetry",
    on: "on",
    off: "off",
    auto: "auto",
    signed_in: "Signed in",
    account_summary: "{addons} account addons, {items} library items",
    sign_out: "Sign out",
    link_code: "Link code: {code}",
    creating_link_code: "Creating link code...",
    cancel: "Cancel",
    back_also_cancels: "Back also cancels",
    signing_in: "Signing in...",
    sign_in_link: "Sign in with link code",
    sign_in_link_detail: "Recommended: password never touches this app",
    email_placeholder: "Email (Ctrl+V pastes)",
    email_detail: "Ctrl+V pastes, Ctrl+C copies",
    password_placeholder: "Password (Ctrl+V pastes)",
    password_detail: "Ctrl+V pastes; copying is disabled",
    sign_in_password: "Sign in with password",
    no_work_selected: "No work selected",
    loading_streams: "Loading streams for {title}...",
    asking_addons: "Asking installed addons",
    could_not_load_streams: "Could not load streams",
    no_playable_streams: "No playable streams",
    addons_returned_nothing: "Addons returned nothing this client can play",
    play: "Play",
    pause: "Pause",
    opening: "opening...",
    buffered: "buffered {seconds}s",
    metrics: "ttff {ttff} - stalls {stalls} ({seconds}s) - frames {frames}",
    subtitle_track: "track {track} {language}",
    no_subtitle_tracks: "no subtitle tracks",
    back_10s: "Back 10s",
    forward_10s: "Forward 10s",
    stop: "Stop",
    text_truncated: "Text truncated at the {max}-character limit",
    copy_disabled_password: "Copying is disabled in the password field",
    nothing_to_copy: "Nothing to copy",
    copied: "Copied",
    cut_done: "Cut",
    selection_deleted: "Selection deleted (passwords never copy)",
    select_text_to_cut: "Select text to cut (Shift+arrows)",
    link_cancelled: "Link sign-in cancelled",
    install_addon_first: "Install an addon first to get streams",
    signing_out: "Signing out...",
    install_in_progress: "Install already in progress",
    paste_or_type_url_first: "Paste or type the addon URL first",
    invalid_addon_url: "Invalid addon URL: {error}",
    already_installed: "Already installed: {url}",
    installing_url: "Installing {url}...",
    enter_email_password: "Enter email and password (Ctrl+V pastes)",
    invalid_email: "Invalid email: check the pasted address",
    installed: "Installed {name} ({catalogs} catalogs)",
    install_failed: "Install failed for {url}: {message}",
    signed_in_as: "Signed in as {email}",
    sign_in_failed: "Sign-in failed: {message}",
    signed_out: "Signed out",
    finished: "Finished {title}",
    clipboard_empty: "Clipboard is empty or unavailable",
    clipboard_unavailable: "Could not access the clipboard",
    local_only: "local only",
    director: "Director",
    cast: "Cast",
    loading_details: "Loading details...",
    stream_options: "{count} options",
    esc_back: "Esc back",
    buffering: "Buffering...",
    seeking: "Seeking...",
    playback_hint: "Space play/pause  Left/Right seek  C subtitles  A audio  M mute  +/- volume  S stop  Esc back",
    hud_metrics: "ttff {ttff}  stalls {stalls} ({seconds}s)  frames {frames} dropped {dropped}  {backend}",
    hud_torrent: "peers {peers}  down {rate} MB/s  {pct}%  pieces {have}/{total}",
    ffmpeg_download: "Download LGPL FFmpeg ({mb} MB) to enable playback",
    ffmpeg_download_detail: "Your system FFmpeg cannot be used; this verified build stays in telaneutra's cache",
    ffmpeg_downloading: "Downloading FFmpeg... {pct}%",
    ffmpeg_ready: "FFmpeg ready",
    ffmpeg_download_failed: "FFmpeg download failed: {message}",
};

/// Portuguese (Brazil) table.
pub static PT: Strings = Strings {
    home: "Início",
    library: "Biblioteca",
    addons: "Addons",
    settings: "Configurações",
    login: "Entrar",
    streams: "Streams",
    playback: "Reprodução",
    dubbed: "Dublado",
    subtitled: "Legendado",
    seeds: "{count} seeds",
    watched: "{pct}% assistido",
    nothing_to_continue: "Nada para continuar ainda",
    library_empty: "A biblioteca está vazia",
    install_or_sign_in: "Instale um addon ou entre para sincronizar",
    paste_addon_url: "Cole a URL do addon (Ctrl+V)",
    paste_manifest_url: "Cole a URL do manifest.json (Ctrl+V)",
    installing: "Instalando...",
    install_addon: "Instalar addon",
    no_addons: "Nenhum addon instalado",
    addons_only_your_urls: "Addons vêm só de URLs que você fornece",
    addon: "Addon",
    local: "local",
    account: "conta",
    language: "Idioma",
    theme: "Tema",
    theme_system: "sistema",
    theme_light: "claro",
    theme_dark: "escuro",
    subtitles: "Legendas",
    audio: "Áudio",
    no_audio_tracks: "sem faixas de áudio",
    mute: "Silenciar",
    unmute: "Reativar som",
    autoplay_next: "Reproduzir próximo episódio",
    hardware_decoding: "Decodificação por hardware",
    telemetry: "Telemetria",
    on: "ligado",
    off: "desligado",
    auto: "auto",
    signed_in: "Conectado",
    account_summary: "{addons} addons da conta, {items} itens na biblioteca",
    sign_out: "Sair",
    link_code: "Código de acesso: {code}",
    creating_link_code: "Criando código de acesso...",
    cancel: "Cancelar",
    back_also_cancels: "Voltar também cancela",
    signing_in: "Entrando...",
    sign_in_link: "Entrar com código de acesso",
    sign_in_link_detail: "Recomendado: a senha nunca passa por este app",
    email_placeholder: "E-mail (Ctrl+V cola)",
    email_detail: "Ctrl+V cola, Ctrl+C copia",
    password_placeholder: "Senha (Ctrl+V cola)",
    password_detail: "Ctrl+V cola; copiar desativado",
    sign_in_password: "Entrar com senha",
    no_work_selected: "Nenhuma obra selecionada",
    loading_streams: "Carregando streams de {title}...",
    asking_addons: "Consultando addons instalados",
    could_not_load_streams: "Não foi possível carregar os streams",
    no_playable_streams: "Nenhum stream reproduzível",
    addons_returned_nothing: "Os addons não retornaram nada que este cliente reproduza",
    play: "Reproduzir",
    pause: "Pausar",
    opening: "abrindo...",
    buffered: "buffer {seconds}s",
    metrics: "ttff {ttff} - travadas {stalls} ({seconds}s) - quadros {frames}",
    subtitle_track: "faixa {track} {language}",
    no_subtitle_tracks: "sem faixas de legenda",
    back_10s: "Voltar 10s",
    forward_10s: "Avançar 10s",
    stop: "Parar",
    text_truncated: "Texto cortado no limite de {max} caracteres",
    copy_disabled_password: "Copiar desativado no campo de senha",
    nothing_to_copy: "Nada para copiar",
    copied: "Copiado",
    cut_done: "Recortado",
    selection_deleted: "Seleção apagada (senha não copia)",
    select_text_to_cut: "Selecione texto para recortar (Shift+setas)",
    link_cancelled: "Entrada por código cancelada",
    install_addon_first: "Instale um addon primeiro para ver streams",
    signing_out: "Saindo...",
    install_in_progress: "Instalação já em andamento",
    paste_or_type_url_first: "Cole ou digite a URL do addon primeiro",
    invalid_addon_url: "URL de addon inválida: {error}",
    already_installed: "Já instalado: {url}",
    installing_url: "Instalando {url}...",
    enter_email_password: "Digite e-mail e senha (Ctrl+V cola)",
    invalid_email: "E-mail inválido: confira o endereço colado",
    installed: "Instalado {name} ({catalogs} catálogos)",
    install_failed: "Falha ao instalar {url}: {message}",
    signed_in_as: "Conectado como {email}",
    sign_in_failed: "Falha ao entrar: {message}",
    signed_out: "Desconectado",
    finished: "Terminou {title}",
    clipboard_empty: "Área de transferência vazia ou indisponível",
    clipboard_unavailable: "Não foi possível acessar a área de transferência",
    local_only: "somente local",
    director: "Direção",
    cast: "Elenco",
    loading_details: "Carregando detalhes...",
    stream_options: "{count} opções",
    esc_back: "Esc voltar",
    buffering: "Carregando...",
    seeking: "Buscando...",
    playback_hint: "Espaço reproduz/pausa  Esq/Dir busca  C legendas  A áudio  M silencia  +/- volume  S para  Esc volta",
    hud_metrics: "ttff {ttff}  travadas {stalls} ({seconds}s)  quadros {frames} descartados {dropped}  {backend}",
    hud_torrent: "peers {peers}  down {rate} MB/s  {pct}%  peças {have}/{total}",
    ffmpeg_download: "Baixar FFmpeg LGPL ({mb} MB) para reproduzir",
    ffmpeg_download_detail: "O FFmpeg do seu sistema não pode ser usado; esta build verificada fica no cache do telaneutra",
    ffmpeg_downloading: "Baixando FFmpeg... {pct}%",
    ffmpeg_ready: "FFmpeg pronto",
    ffmpeg_download_failed: "Falha ao baixar o FFmpeg: {message}",
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_english_and_cycle_wraps() {
        assert_eq!(Locale::default(), Locale::En);
        assert_eq!(Locale::En.next(), Locale::Pt);
        assert_eq!(Locale::Pt.next(), Locale::En);
        assert_eq!(Locale::En.strings().settings, "Settings");
        assert_eq!(Locale::Pt.strings().settings, "Configurações");
    }

    #[test]
    fn preference_tags_map_with_english_fallback() {
        let pt = LanguageCode::parse("pt-PT").unwrap();
        assert_eq!(Locale::from_language_code(&pt), Locale::Pt);
        let fr = LanguageCode::parse("fr").unwrap();
        assert_eq!(Locale::from_language_code(&fr), Locale::En);
    }

    #[test]
    fn fill_substitutes_and_keeps_unknown() {
        assert_eq!(fill("{count} options", &[("count", "3")]), "3 options");
        assert_eq!(fill("{nope} x", &[]), "{nope} x");
        assert_eq!(fill("plain", &[("a", "b")]), "plain");
    }
}
