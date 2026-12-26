# veinstream

Fast, local-first media player. No content and no third-party addons are
bundled, curated or promoted: addons are installed only from URLs the user
provides. Rendering uses [risco](https://github.com/jlucaso1/risco), pinned
by commit.

## Layout

- `vein-core` — typed domain model, library, preferences
- `vein-addon` — addon protocol client, containment, account sync
- `vein-source` — source resolution, torrent/debrid streaming readers
- `vein-video` — frame contracts, demux, decode, presentation pacing
- `vein-ui` — risco shell

## Build

```sh
cargo test --workspace
cargo run -p vein-ui
```
