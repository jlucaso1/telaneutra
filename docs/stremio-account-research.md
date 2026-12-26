# Stremio account research for telaneutra

Date: 2026-12-26. Scope: login/account compatibility for an alternative,
local-first client (`jlucaso1/telaneutra`, risco UI). Research only; no
account was used and no live login was attempted.

## Executive conclusion

1. **Reuse `stremio-core` if feasible, or mirror its types exactly.**
   It is the official Rust engine used by Stremio apps, is MIT-licensed, and
   already implements account auth, addon collection, library sync,
   continue-watching state, notifications and the addon protocol. Its README
   explicitly invites integration: implement the platform `Env` trait
   (fetch, storage, task execution, time) and compose models, or use only
   `types`. That is materially safer than reverse-engineering JSON by hand.
2. **The account API is public-source but not a documented public API.**
   Endpoints and payloads are visible in official open-source code
   (`stremio-core`, legacy `stremio-api-client`), so this is not binary
   reverse engineering. But there is no developer portal, API key, OAuth
   client registration, versioning/SLA, published rate limit, or explicit
   permission for third-party clients found in primary sources. Treat it as
   an **undocumented compatibility surface that can change or be blocked**.
3. **Preferred login UX: official link/QR flow first, email+password second.**
   The link flow (`link.stremio.com`) lets the user authenticate on an
   official Stremio page and telaneutra only receives an `authKey`. This
   avoids telaneutra ever handling a password, which is the strongest
   security and trust posture for an unofficial client. Email+password
   (`POST /api/login`) is what official clients do and is simple, but an
   unofficial app asking for a Stremio password is inherently phishing-shaped;
   if offered, the password must go directly over TLS to `api.strem.io`,
   never be stored/logged, and the UI must say exactly that.
4. **`authKey` is a bearer session token. There is no refresh token.**
   No expiry, refresh, scope, or device-list mechanism is documented in
   `stremio-core`. Store only the `authKey` (OS keychain), never the
   password; on session-invalid errors, drop to a re-login state. Logout
   should call the API `logout` endpoint and delete the local key.
5. **What syncs through the account: addons + library (incl. progress).**
   What does **not** sync through the account API in `stremio-core`:
   client `Settings` (language, subtitle/audio prefs, streaming-server URL,
   player options). Those live in the local `Profile` storage. telaneutra
   preferences must be local; do not promise cross-device settings sync.
6. **The two ways to break a user's account are both write-path bugs:**
   `addonCollectionSet` replaces the **entire** collection (a partial or
   default list wipes installed addons everywhere), and library
   `datastorePut` with stale `_mtime`/truncated items overwrites newer
   progress from other devices. Both need the guards in §7 before any
   write is enabled. Ship read-only sync first.

## 1. Official vs reverse-engineered

| Surface | Status | Evidence |
|---|---|---|
| Addon protocol (`manifest.json`, catalog/meta/stream/subtitles) | **Official, documented, intended for third parties** | Addon SDK + protocol spec; ToS §1.3 describes community addons via "open-source SDK / protocol" |
| `stremio-core` crate (types, Ctx model, sync logic) | **Official open source, MIT, reuse invited** | README: "integrates into any codebase"; goals include flexibility/correctness |
| `stremio-web` UI | Official open source, **GPL-2.0** | Copying UI code makes the result GPL-2.0; do not copy into MIT telaneutra |
| Account API at `api.strem.io` | **Undocumented; visible in official source** | Endpoints in `stremio-core/src/types/api/request.rs`; legacy JS `stremio-api-client` README documents the same methods, but it is stale (npm 1.6.0, 2020) |
| Link login at `link.stremio.com` | Official flow used by TV apps; API undocumented, visible in core | `LinkRequest`/`LinkCodeResponse`/`LinkAuthKey` in core; user-facing code entry is a normal Stremio feature |
| Error codes, rate limits, session lifetime | **Not documented** | Only secondary/community mappings found; treat as unstable |
| Apple/Facebook sign-in | Partially in core (`authWithFacebook`, `facebook` flag); no Apple variant in `AuthRequest` at research time | Do not promise Apple/Facebook login in telaneutra v1; link flow covers those accounts because auth happens on Stremio's page |

Naming/trademark: "Stremio" is the provider's product name (ToS §7.10–7.11
claim IP in sites/apps, while noting GPL release of the software). telaneutra
should describe itself as an **unofficial client compatible with a Stremio
account**, not use Stremio logos/branding, and not imply endorsement. This
report is not legal advice.

## 2. API shape (from stremio-core source)

Base URLs are constants in core: `API_URL = https://api.strem.io`,
`LINK_API_URL = https://link.stremio.com`. Account calls are
`POST https://api.strem.io/api/<method>` with a JSON body; the body carries
a `type` tag (serde `#[serde(tag = "type")]`) plus camelCase fields.
Responses use an envelope: `{"result": …}` or
`{"error": {"message": string, "code": number}}` (`APIResult<T>` /
`APIError` in `types/api/response.rs`). Always parse the envelope; HTTP
status alone is not the contract, and error `code` values are not a
published enum.

Relevant methods (`APIRequest` + `DatastoreRequest` in `request.rs`):

| Method | Body (besides `type`) | Result |
|---|---|---|
| `login` | `email`, `password`, `facebook: bool` (default false) | `AuthResponse { authKey, user }` |
| `register` | `email`, `password`, `gdprConsent { tos, privacy, marketing, from? }` | `AuthResponse` |
| `authWithFacebook` | `token` | `AuthResponse` |
| `loginWithToken` | `token` | `AuthResponse` |
| `logout` | `authKey` | success |
| `getUser` | `authKey` | `User` |
| `saveUser` | `authKey` + flattened `User` fields | success (avoid; see §6) |
| `addonCollectionGet` | `authKey`, `update: bool` | `{ addons: [Descriptor], lastModified }` |
| `addonCollectionSet` | `authKey`, `addons: [Descriptor]` | success; **full replacement** |
| `datastoreMeta` | `authKey`, `collection: "libraryItem"` | `[[id, mtimeMs], …]` |
| `datastoreGet` | `authKey`, `collection`, `ids: [..]`, `all: bool` | `[LibraryItem]` (invalid items skipped by core) |
| `datastorePut` | `authKey`, `collection`, `changes: [LibraryItem]` | success |
| `dataExport`, `events`, `seekLog`, `getSkipGaps`, `getModal`, `getNotification` | various | Out of scope; `getSkipGaps` is premium/supporter-gated. Do not send analytics `events` from telaneutra. |

`User` fields in core: `_id`, `email`, `fbId?`, `avatar?`, `lastModified`,
`dateRegistered`, `trakt?`, `premiumExpire?`, `gdprConsent`. Unknown fields
must be tolerated (serde defaults / ignore-unknown), because the server can
add fields (e.g. supporter profiles) without notice.

### Auth flows

- **Email+password:** `login` → `{authKey, user}`. Then pull addons
  (`addonCollectionGet` with `update: true`, as core does on auth) and
  library (`datastoreGet all` / sync plan). Core's `Ctx` auth result bundles
  auth + addons result + library items result; mirror that atomicity: do
  not mark "logged in" until addons/library pull has at least been attempted,
  and never push anything during initial login.
- **Register:** `register` requires explicit GDPR consent flags. If
  telaneutra offers registration at all, it needs real consent UI linking
  ToS/privacy and `marketing` as a separate opt-in. Recommendation: **do not
  implement register in v1**; link out to Stremio's own registration, then
  link/login. Account creation is where ToS acceptance, abuse controls and
  email verification belong, and an unofficial client creating accounts is
  the highest ban/abuse-risk surface.
- **Link/QR (preferred):** `GET https://link.stremio.com/api/v2/create?type=Create`
  returns `{code, link, qrcode}`; display link/QR/code, poll
  `GET https://link.stremio.com/api/v2/read?type=Read&code=…` until it
  returns `{authKey}`, then validate with `getUser` and pull addons/library
  exactly as after password login. (Paths derived from core `LinkRequest`
  v2 + `LINK_API_URL`; corroborated by third-party clients. Poll gently,
  e.g. every 2–3 s with a timeout of a few minutes, stop on cancel.)
  This is the same mechanism TV apps expose to users, and the password
  never touches telaneutra. It also works for Facebook/Apple-created
  accounts, which password login may not (Stremio help: Facebook-created
  accounts may need to set a password via the reset flow before email login
  works).
- **Password reset:** no reset method in core `AuthRequest`. Stremio help
  documents a web flow (enter email + any password on the sign-in page,
  follow the reset link, email link sets a new password). telaneutra should
  link to the official sign-in/reset pages, never implement reset itself.
- **2FA:** no 2FA/TOTP variant, field, or help article found in primary
  sources. Assume **Stremio accounts have no 2FA**; the email inbox is the
  recovery factor. The link flow inherits whatever protection the user's
  browser session/email has. Do not invent a 2FA prompt.
- **Guest mode:** core default `Profile { auth: None, addons: OFFICIAL_ADDONS,
  settings: default }`. telaneutra should be fully usable logged-out with
  user-provided addon URLs, consistent with its README (no bundled/promoted
  addons). Note: official addons (Cinemeta etc.) are Stremio services;
  whether telaneutra pre-installs any is a product/legal decision, not an
  account requirement.

### Session semantics

- `authKey` is an opaque string (`AuthKey(pub String)`), sent in the JSON
  body of every account call — not a header, not scoped, not JWT-shaped by
  contract. Treat it as a full-account bearer token: whoever holds it can
  read/replace addons and library.
- No refresh token, expiry field, or rotation endpoint exists in core.
  Secondary clients report error code `1` ≈ session not found/expired,
  `2` ≈ user not found, `3` ≈ wrong password, and register codes
  `26/27/28` ≈ invalid email / email exists / weak password. **These are
  community-observed, not documented**; map them defensively (unknown code
  → generic message + keep local data), never as exhaustive logic.
- Core redacts secrets in `Debug`: `AuthRequest` password/token fields and
  `AuthResponse.key` / `LinkAuthKey.auth_key` print as `<SENSITIVE>`.
  telaneutra types must do the same (custom `Debug`, no derived `Debug` on
  credential-bearing structs, no `Display` for the key).
- Logout: core dispatches `Logout`, clears profile/library locally, and has
  a `delete_session` path calling API `logout`. telaneutra: best-effort API
  logout, then always delete the keychain entry and local account cache,
  even if the network call fails. Warn that other devices stay logged in
  (no documented "logout everywhere").

## 3. Addons installed on the account

`addonCollectionGet` returns `Descriptor`s:
`{ manifest, transportUrl, flags: { official, protected } }`. The manifest
is the full addon manifest snapshot stored on the account (id, name,
version, resources, types, idPrefixes, catalogs, behaviorHints, …), and
`transportUrl` is the install URL (usually `…/manifest.json`, possibly with
a config segment/query containing user API keys, e.g. debrid-configured
addons). Consequences:

- **Transport URLs are secrets.** A configured addon URL can embed debrid /
  service API keys. Never log full transport URLs, never put them in crash
  reports/analytics, redact to scheme+host in any diagnostic. Same for
  stream URLs returned by addons.
- Identity of an installed addon is its `transportUrl` (core compares
  transport URLs for install/uninstall/upgrade); manifest `id` alone is not
  unique (same addon, different configs).
- `flags.official/protected` come from trusted collections; core only
  assigns flags to known official addons when loading a manifest. When
  pushing a collection back, preserve descriptors **verbatim** (manifest,
  transportUrl, flags, order) for addons telaneutra did not change.
  Re-serializing through a lossy local model (dropping unknown manifest
  fields, null-vs-absent differences) can corrupt the collection for
  official clients. If not using stremio-core types, keep the raw JSON
  `Value` per descriptor and only construct new descriptors for addons the
  user installs in telaneutra.
- Installing by URL: fetch `manifest.json`, validate minimally (id, name,
  version, resources, types, catalogs), then append a descriptor and push
  the whole collection. Uninstall/upgrade likewise mutate the pulled list.
  Addon protocol details (resources catalog/meta/stream/subtitles, extra
  args, CORS, legacy `/stremio/v1` transport) are in the official protocol
  spec; HTTP transport is the only one telaneutra needs initially.
- **Lock guard:** core `Profile.addons_locked` exists precisely to avoid
  overwriting the account collection when the initial addon fetch failed
  and the client fell back to official defaults. Mirror it: if
  `addonCollectionGet` has not succeeded in this session, **all addon
  writes are disabled**. Same after any ambiguous push failure until a
  fresh pull succeeds.

## 4. Library, history, continue watching

Library sync is a datastore collection named `libraryItem`. Each
`LibraryItem`:

```jsonc
{
  "_id": "tt1234567",            // meta id (often IMDb id, addon-defined)
  "name": "…", "type": "movie|series|…",
  "poster": "https://…", "posterShape": "poster|landscape|square",
  "removed": false,              // tombstone: removed from library
  "temp": false,                 // true = watched-but-not-in-library item
  "_ctime": "…", "_mtime": "…",  // RFC3339; _mtime drives sync
  "state": {
    "lastWatched": "…", "timeWatched": 0, "timeOffset": 0,
    "overallTimeWatched": 0, "timesWatched": 0, "flaggedWatched": 0,
    "duration": 0,               // all times in milliseconds
    "videoId": "tt…:1:2",        // current/last video (episode) id
    "watched": "…",              // watched-bitfield for series videos
    "noNotif": false
  },
  "behaviorHints": { "defaultVideoId": null, "featuredVideoId": null }
}
```

Semantics that matter (from core `library_item.rs` / `update_library.rs`):

- There is **no separate history/continue-watching endpoint**. Continue
  watching is derived: `type != "other" && (!removed || temp) &&
  state.timeOffset > 0`, ordered by recency (`lastWatched`/`_mtime`).
  A `temp` item is created when the user plays something not in their
  library, so progress exists without polluting the library list.
- Progress is **one position per title** (`videoId` + `timeOffset` +
  `duration`), not a per-episode log. Per-episode watched state for series
  is the `state.watched` bitfield (`stremio-watched-bitfield` crate);
  reusing core avoids reimplementing that encoding. Marking watched uses
  thresholds in core (watched ≈ `timeWatched > 0.7 * duration`, credits
  ≈ `0.9`); player updates are throttled (core pushes library updates at
  most every ~90 s during playback, plus on pause/stop transitions).
- Removal is a **tombstone** (`removed: true, temp: false`), not a delete.
  `should_sync` keeps recently-removed items syncing for a year so other
  devices learn of the removal. Never hard-delete items locally and push
  an absence; absence means nothing to the datastore.
- Sync algorithm in core (`plan_sync_with_api`): `datastoreMeta` returns
  remote `[id, mtime]` pairs; pull ids whose remote `_mtime` is newer (or
  unknown locally), push local items that `should_sync` and whose local
  `_mtime` is newer (or unknown remotely); then `datastoreGet(ids)` /
  `datastorePut(changes)`. Conflict resolution is **last-writer-wins by
  `_mtime` at whole-item granularity**, comparing second-resolution
  timestamps. Clock skew therefore loses data: use server-observed times
  where possible, never fabricate future `_mtime`, and bump `_mtime` only
  when a field actually changed (core checks `eq_no_mtime` first).
- On login, core replaces the local library bucket with the account's items
  (guest library does not silently merge into the account). telaneutra
  should do the same, or explicitly ask before merging guest progress —
  silently pushing a guest library into a freshly logged-in account is a
  data-corruption surprise. Keep per-account local caches keyed by user
  `_id`, and wipe/segregate on account switch.

## 5. Preferences

Core `Settings` (interface language, streaming-server URL, player type,
binge watching, hardware decoding, audio/subtitle languages and styling,
frame-rate matching, etc.) lives in the **local** profile storage
(`PROFILE_STORAGE_KEY`); there is no settings endpoint in `APIRequest`, and
`saveUser` only carries the `User` object (email/avatar/consent/trakt/
premium), not settings. Therefore:

- telaneutra preferences are local-only. Optionally seed first-run defaults
  from nothing (there is nothing to import) — do not claim settings sync.
- Do not call `saveUser` in v1. It is a full-object write of account fields
  telaneutra does not own; a stale `User` snapshot could clobber consent,
  avatar, trakt or premium fields changed elsewhere. `getUser` is read-only
  and sufficient (display email/avatar, supporter/premium expiry if shown).
- Trakt is a separate integration (`User.trakt`, install-trakt-addon flow
  in core); out of scope for account login.

## 6. Sync design that does not break the account

Recommended rollout: **(1) guest + manual addon URLs → (2) login + read-only
pull (addons, library, continue watching) → (3) library progress push →
(4) addon install/uninstall push.** Each write stage behind the guards
below, with tests against recorded fixtures (never a real account in CI).

Guards for any write:

1. **Pull-before-push, same session.** No `addonCollectionSet` or
   `datastorePut` unless the corresponding pull succeeded after login and
   the local state is derived from that pull. (`addons_locked` pattern.)
2. **Verbatim preservation.** Unknown JSON fields in descriptors, library
   items and user objects round-trip unchanged. Prefer core types; if
   hand-rolled, store raw `serde_json::Value` alongside typed views.
3. **Minimal changes.** Push only items/descriptors that changed; for
   library, only when `eq_no_mtime`-style comparison shows a real change,
   with `_mtime = now` (not future, not reused).
4. **Re-plan before push.** Run the meta/pull plan immediately before a
   library push batch; if a remote item is newer than the local edit base,
   pull and re-apply (or drop the local progress write) instead of
   overwriting. For addons, re-pull and re-apply install/uninstall onto
   the fresh list; compare `lastModified` to detect concurrent edits.
5. **Debounce + single-flight.** Coalesce progress writes (core: ~90 s
   during playback; telaneutra can do pause/stop/seek + periodic),
   serialize all account writes through one queue, exponential backoff on
   5xx/network errors, no retry storm on auth errors.
6. **Fail closed.** On envelope error, malformed response, or session
   invalid: stop writing, keep local state, surface a non-destructive
   message ("sync paused, your account data was not changed"), require
   re-login for session errors. Never fall back to pushing defaults.
7. **No destructive bulk ops.** No "reset library/addons", no pushing an
   empty collection, sanity-check counts (refuse a push that would drop
   >N addons/items unless the user explicitly removed them in telaneutra).
8. **Account isolation.** Local caches keyed by user `_id`; logout or
   account switch cannot leak items/addons/keys into another account or
   guest profile.

## 7. Credential security

- **Never store the password.** Not in config, keychain, logs, or memory
  beyond the login request. Zeroize the password buffer after use where
  practical; clear the UI field on submit.
- **Store `authKey` in the OS keychain** (Secret Service / kwallet on
  Linux, Keychain on macOS, Credential Manager on Windows) under a
  telaneutra-specific service name, keyed by user `_id`/email. Fallback if
  no keychain: file with `0600` in the app data dir, clearly documented —
  never plaintext in a world-readable config, never in the repo/workspace.
  Note core itself just persists `Profile` (incl. auth key) through the
  platform `Env` storage; telaneutra can do better than the reference.
- **Never log** passwords, `authKey`, link codes, full transport URLs,
  stream URLs, or raw login/addon-collection response bodies. Redact in
  `Debug` impls and in the HTTP layer (log method + host + status +
  envelope error code only). Add a test that formats credential types and
  asserts redaction.
- **TLS only** to `api.strem.io` / `link.stremio.com`; no user-configurable
  account endpoint in release builds (a custom endpoint field is a
  credential-harvesting feature). Pin nothing exotic; use the platform
  verifier via the HTTP client. Addon URLs are user-provided and may be
  http on LAN — that is separate from account traffic and must not carry
  the `authKey` (addons never receive account credentials; the addon
  protocol has no authKey parameter).
- **Phishing posture:** label the feature "Sign in with your Stremio
  account (unofficial client)", explain the password goes directly to
  Stremio and is not stored, prefer link/QR, and never ask for credentials
  anywhere except the dedicated sign-in screen. Support burden note: users
  will blame telaneutra for Stremio outages/password resets; link to
  official help.
- **Token refresh:** none exists. On session-invalid, delete the stored
  key, keep local library/addon cache read-only, prompt re-login. Do not
  silently re-login with a stored password (there must not be one).

## 8. Ban / rate-limit / ToS risk

- **No published rate limits** were found for `api.strem.io`. Absence of a
  limit is not permission to hammer: behave like an official client —
  one login, one addon pull, one library plan per session start; debounced
  progress pushes; no polling loops except link-code read (bounded,
  cancellable) and explicit user refresh. Cache catalog/meta responses per
  addon protocol norms instead of refetching.
- **ToS exposure (primary text, updated 2026-12-19):** §3.4 users must not
  disclose username/password to third parties — a local client that sends
  the password only to Stremio is arguably the user's own agent, but a
  hosted/proxied login would clearly violate it; this is another reason to
  prefer link flow and never proxy credentials through any telaneutra
  server. §5.4.1 prohibits monitoring/copying/extracting information from
  Stremio by automated means (aimed at scraping the catalogue/database);
  syncing the user's own library/addons at human-client cadence is a
  different act, but bulk extraction features would cross it. §6.4 the
  provider may suspend access at its sole discretion without notice for
  ToS/law conflicts. §7.9–7.10 IP/branding restrictions. There is **no
  clause found that explicitly bans alternative clients**, and the core
  engine is MIT with an integration-inviting README — but the account API
  itself has no third-party grant, so access can be revoked technically
  (endpoint change, client checks, IP/account blocks) at any time.
- **Account-ban risk in practice** is driven by abuse-shaped traffic:
  mass account creation, credential stuffing patterns, scraping, or
  corrupting shared state. A single-user local client at official-client
  cadence, no register endpoint, no analytics events, no catalogue
  scraping, is the lowest-risk profile available. Still, tell users plainly:
  unofficial client, use at your own risk, keep a backup of addon URLs.
- **Supporter/premium features** (profiles, skip intro/outro via
  `getSkipGaps`, downloads) are server-gated; telaneutra must not attempt
  to unlock or emulate entitlement checks. Reading `premiumExpire` for
  display is fine.

## 9. Recommendation for telaneutra implementation

1. Depend on `stremio-core` (pin a release/tag, MIT) for types + `Ctx`
   sync if its `Env`/model composition fits risco's loop; otherwise vendor
   the exact serde types (MIT, keep copyright notice) and implement the
   §6 sync plan. Decide by spike: core brings futures/Elm runtime weight;
   types-only is the smaller commitment. Either way, do not copy
   `stremio-web` (GPL-2.0) code or assets.
2. `telaneutra-addon` account module: typed `AuthKey` (redacted `Debug`,
   zeroize-on-drop where practical), envelope parser, link-flow client,
   password login, `getUser`, addon pull, library plan/pull/push — all
   behind a trait so tests use fixtures/fakes, no network in unit tests.
3. Keychain storage via a small platform abstraction; `0600` file fallback
   with explicit user-visible note.
4. Read-only sync first release; progress push second; addon writes last,
   each with the §6 guards and count-sanity checks.
5. UI copy: unofficial-client disclosure, link/QR default, password
   explanation, sync status that distinguishes "pulled", "push pending",
   "sync paused (account unchanged)".
6. Fixtures: capture response **shapes** from core types/tests, never real
   credentials or real transport URLs with embedded keys, in the repo.

## Sources (primary first)

- stremio-core repo, README, MIT license:
  https://github.com/Stremio/stremio-core
- stremio-core API request types (endpoints, AuthRequest, datastore):
  https://stremio.github.io/stremio-core/src/stremio_core/types/api/request.rs.html
- stremio-core API response types (envelope, AuthResponse, link):
  https://stremio.github.io/stremio-core/src/stremio_core/types/api/response.rs.html
- stremio-core constants (API_URL, LINK_API_URL, libraryItem):
  https://stremio.github.io/stremio-core/src/stremio_core/constants.rs.html
- stremio-core library item/state:
  https://stremio.github.io/stremio-core/stremio_core/types/library/struct.LibraryItem.html
  https://stremio.github.io/stremio-core/stremio_core/types/library/struct.LibraryItemState.html
- stremio-core library sync plan:
  https://stremio.github.io/stremio-core/src/stremio_core/models/ctx/update_library.rs.html
- stremio-core profile/settings/user:
  https://stremio.github.io/stremio-core/src/stremio_core/types/profile/profile.rs.html
  https://stremio.github.io/stremio-core/stremio_core/types/profile/struct.Settings.html
  https://stremio.github.io/stremio-core/stremio_core/types/profile/struct.User.html
- stremio-core addon descriptor:
  https://stremio.github.io/stremio-core/src/stremio_core/types/addon/descriptor.rs.html
- Addon protocol spec:
  https://stremio.github.io/stremio-addon-sdk/protocol.html
- stremio-addon-sdk (MIT):
  https://github.com/Stremio/stremio-addon-sdk
- stremio-web (GPL-2.0, do not copy):
  https://github.com/Stremio/stremio-web
- Stremio Terms (GTC, updated 2026-12-19):
  https://www.stremio.com/tos
- Stremio Privacy Policy:
  https://www.stremio.com/privacy
- Stremio help, password reset:
  https://stremio.zendesk.com/hc/en-us/articles/360017246960-How-do-I-reset-my-password
- Stremio help, Facebook-created account email sign-in:
  https://stremio.zendesk.com/hc/en-us/articles/9877172192786-How-do-I-sign-in-with-email-if-I-created-my-account-with-Facebook
- Legacy official JS API client (stale, corroborates method names):
  https://npm.io/package/stremio-api-client

Secondary (community clients, used only to corroborate error codes and
link-flow paths, not as contract): pkg.go.dev/github.com/itssoap/cremio
account package; pkg.go.dev/github.com/MunifTanjim/stremthru stremio api;
github.com/quantumriftinteractive/pocketcinema docs/stremio-account-addons.md.
