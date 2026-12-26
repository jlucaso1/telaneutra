# telaneutra

Fast, local-first media player. The name is Portuguese for "neutral
screen": no content and no third-party addons are bundled, curated or
promoted — addons are installed only from URLs the user provides.
Rendering uses [risco](https://github.com/jlucaso1/risco), pinned by
commit.

## Layout

- `telaneutra-core` — typed domain model, library, preferences
- `telaneutra-addon` — addon protocol client and containment
- `telaneutra-account` — account sign-in, session, sync
- `telaneutra-source` — source resolution, streaming range readers
- `telaneutra-torrent` — torrent session behind a trait
- `telaneutra-video` — frame contracts, demux, presentation pacing
- `telaneutra-decode` — dynamic FFmpeg video decode
- `telaneutra-audio` — dynamic FFmpeg audio decode and output
- `telaneutra-player` — playback pipeline glue
- `telaneutra-ui` — risco shell; builds the `telaneutra` binary

## Build

```sh
cargo test --workspace
cargo run -p telaneutra-ui
```

## Languages

The codebase and docs are English. The UI defaults to English and
can switch to Portuguese in Settings. Localization is
zero-dependency typed static tables in
`crates/telaneutra-ui/src/i18n.rs`: adding a language is one enum
variant plus one complete table, and the compiler rejects missing
strings.
