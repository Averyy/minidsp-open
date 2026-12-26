# Apple TV Companion Watcher Research

The idea: watch one specific Apple TV on the LAN, find what it is playing, match
the title to the ezBEQ catalogue and let the user choose the BEQ variant. The
product only observes; it needs no touch, keyboard, Siri, remote-control parity,
playback initiation or AirPlay.

## Findings

- Apple ships Apple TV remote surfaces on iPhone, iPad and Watch, and documents app-side Now Playing publishing, Bonjour and the security model. No public API was found that lets a third party observe what an Apple TV is playing over the LAN.
- Apple's private frameworks (`TVRemoteCore`, `MediaRemote`, `Rapport`) contain a now-playing and system-status client.
- Independent implementations show modern observation runs over Companion Link with pairing, pair-verify and encrypted sessions. Pairing authorizes the client and provides the credentials for reconnects and encryption. No need for Apple Home enrollment was found.
- Passive capture shows discovery, endpoints, frame headers, timing and lengths, not playback metadata. Reading traffic needs a participating client or proxy that holds the session keys.
- No unpaired path to rich metadata on tvOS 26+ was found. The exceptions are legacy `DMAP` Home Sharing, where Zeroconf properties can expose credentials, and AirPlay Bonjour TXT flags that distinguish `not playing`, local media and receiving AirPlay without any title.
- The product path is a paired, read-only LAN-side watcher.

## Official Apple sources

- Remote features: <https://support.apple.com/en-ca/108778> (same Wi-Fi network, four-digit passcode at setup), <https://support.apple.com/en-ca/guide/tv/atvb701cadc1/26/tvos/26> (Watch; `Remote App and Devices` setting), <https://support.apple.com/en-ca/guide/tv/atvb7944597f/26/tvos/26> (`InSight` metadata also shows on the remote device).
- Developer: <https://developer.apple.com/bonjour/>, <https://developer.apple.com/library/archive/documentation/Cocoa/Conceptual/NetServices/Articles/programming.html>, <https://developer.apple.com/documentation/avfoundation/supporting-remote-interactions-in-tvos>, WWDC 2017 <https://developer.apple.com/videos/play/wwdc2017/251/> (apps publish Now Playing; the iOS TV Remote shows it), WWDC 2022 <https://developer.apple.com/videos/play/wwdc2022/110338/> (`MPNowPlayingSession`, `MPNowPlayingInfoCenter`, `MPRemoteCommandCenter`).
- Security: <https://support.apple.com/en-ca/guide/security/sec3a881ccb1/web> (Ed25519 identities, encrypted HAP sessions), <https://support.apple.com/en-ca/guide/security/sec5d283419e/web> (a per-session `HKDF-SHA512` key pair encrypts the local connection to Apple TV).
- Packet traces: <https://developer.apple.com/documentation/network/recording-a-packet-trace>, <https://developer.apple.com/documentation/network/troubleshooting-packet-traces>.

## Apple private framework evidence

`.tbd` files under
`/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX26.2.sdk/System/Library/PrivateFrameworks/{TVRemoteCore,MediaRemote,Rapport}.framework/Versions/A/`.

- `TVRemoteCore`: `TVRCFetchAttentionState`, `TVRCFetchCurrentNowPlayingInfoEvent`, `TVRCFetchUpNextInfoEvent`, `TVRCNowPlayingInfoEvent`, `TVRCSystemStatus`, `TVRCNowPlayingInfo`, `TVRCNowPlayingMetadata`, `TVRCPINEntryAttributes`, `TVRCRPCompanionLinkClientWrapper`, `TVRCRapportDeviceImpl`, `TVRCRapportDeviceQuery`, `TVRCRapportMediaEventsManager`.
- `MediaRemote`: `MRRapportTransport`, `MRNowPlayingClientProtobuf._bundleIdentifier`, and `MRNowPlayingInfoProtobuf` fields `_title`, `_artist`, `_album`, `_duration`, `_elapsedTime`, `_playbackRate`, `_timestamp`, `_artworkDataDigest`.

The layering is `Rapport` for transport and sessions, `TVRemoteCore` for remote
client behaviour and `MediaRemote` for the playback data model.

Runtime headers, under `https://raw.githubusercontent.com/qingralf/iOS18-Runtime-Headers/master/PrivateFrameworks/`:

- `TVRemoteCore.framework/TVRCRPCompanionLinkClientWrapper.h`: `_mediaManager`, `_nowPlayingInfo`, `_fetchTVSystemStatusAndStartMonitoring`, `_startMonitoringNowPlayingInfo`, `_startMonitoringTVSystemStatus`, `registerEvent:options:handler:`, `sendEvent:options:response:`, `fetchUpNextInfoWithPaginationToken:completion:`, `markAsWatchedWithMediaIdentifier:completion:`, `playItem:completion:`.
- `TVRemoteCore.framework/TVRCDevice.h` and `https://raw.githubusercontent.com/qingralf/iOS18-Runtime-Headers/master/protocols/TVRCDeviceDelegate.h`: a `nowPlayingInfo` property and the callback `device:updatedNowPlayingInfo:`.
- `TVRemoteCore.framework/TVRCNowPlayingMetadata.h`: `bundleID`, `canonicalID`, `duration`, `episodeNumber`, `episodeTitle`, `extendedDescription`, `genre`, `iTunesStoreIdentifier`, `mainContentStartTime`, `productPageURL`, `programID`, `releaseDate`, `seasonNumber`, `showID`, `showProductPageURL`, `timeOffset`, `timestamp`, `title`.
- `TVRemoteCore.framework/TVRCRapportMediaEventsManager.h`: `RPMediaControlSession * _mediaSession`, `sendMediaEvent:`, `supportedMediaCommands`, `volumeSupported`.
- `Rapport.framework/RPCompanionLinkDevice.h` (pairing and session properties) and `MediaRemote.framework/MRRapportTransport.h` (`RPCompanionLinkDevice *targetDevice`).

## Open implementations

Use them as behavioural references and write our own code.

- <https://github.com/basmilius/apple-protocols> (TypeScript; `packages/companion-link/src/{messages,pairing,protocol}.ts`): first reference for the metadata slice: `_systemInfo`, `_sessionStart`, `_interest`, `FetchCurrentNowPlayingInfoEvent`, `FetchUpNextInfoEvent`, now-playing state.
- `pyatv` (<https://github.com/postlund/pyatv>): pairing, reconnect, storage and edge cases. Protocol: <https://pyatv.dev/documentation/protocols/#companion-link>; also <https://pyatv.dev/development/scan_pair_and_connect/>, <https://pyatv.dev/documentation/supported_features/>, <https://pyatv.dev/support/faq/>. Issues with newer tvOS observations: 2325, 2461, 2656, 2837; legacy Home Sharing discovery: 214.
- <https://github.com/LaurentVoillot/AppleTVr> (native macOS; `ATVDiscovery.swift`, `CompanionConnection.swift`, `SRPClient.swift`, `OPACK.swift`; SRP and ChaCha20-Poly1305): sanity check for framing and session lifecycle.
- <https://github.com/jeanregisser/mediaremotetv-protocol> (older MRP era, history only) and <https://openairplay.github.io/airplay-spec/service_discovery.html> (AirPlay discovery).

Protocol facts: the service is `_companion-link._tcp.local.`, frames are a
one-byte type plus a three-byte length, pair-setup and pair-verify are separate
phases, traffic after verify is encrypted and events are subscribed with
`_interest`. To study traffic use `atvproxy`
(<https://pyatv.dev/documentation/atvproxy/>), which terminates both legs and logs
decrypted messages.

The observer needs: discover the configured Apple TV, pair once and store
credentials, pair-verify, `_systemInfo`, session start, register interest,
subscribe to now-playing and system status, and optionally fetch now-playing and
up-next.

Fields useful for matching: title, episode title, season and episode numbers,
duration, playback state and rate, elapsed time, timestamp, bundle ID, canonical
ID, iTunes Store identifier, program ID, product page URL, show ID and artwork.
Movies need mainly title, duration, bundle ID and canonical/program/store IDs.

Newer tvOS builds appear sensitive to `_systemInfo` identity details, and there is
a report of pairing quirks on tvOS 26.3, so keep a stable client identity, stored
credentials, a re-pair path and bring-up logging.

## Other metadata sources

- Infuse (<https://support.firecore.com/hc/en-us/articles/215090997-API-for-Third-Party-Apps-Services>, <https://support.firecore.com/hc/en-us/articles/4405110679447-Media-Server-Sync>): x-callback playback URLs, TMDB deep links and server sync, with no "now playing" API.
- Plex webhooks (<https://support.plex.tv/articles/115002267687-webhooks/>): `media.play/pause/resume/stop/scrobble` with player and metadata IDs. The cleanest source for Plex-server playback, but only for Plex.
- Trakt (<https://trakt.docs.apiary.io/>): cloud watch state, possibly useful for enrichment, not a live local observer.

The watcher stays in this repo, in its own crate or tool, not wired into
`protocol`, `daemon` or `app-esp32` until proven. It is desktop first and
portable, not macOS only. Later candidates for sharing are the normalized
now-playing model, matching and confidence scoring, apply policy and
configuration schema; discovery, pairing, credentials and reconnect are not
assumed shared.

## Current spike status

The desktop spike in [atv-companion-spike](../atv-companion-spike/) implements
discovery, pairing, restricted credential storage keyed by stable device ID,
IPv4/IPv6 reconnect hints, decoded asynchronous events, and replayable movie
suggestions. Completed changes are in [CHANGELOG.md](../CHANGELOG.md).

Real Apple TV checks established:

- Infuse and Plex provide title/duration, but no reliable app/program identity or progress. Per-item UUIDs aren't app routing keys.
- Prime supplies app/content identifiers but lacks program/show/episode fields in the captured movie sample; Apple TV movie payloads also supply program/store identifiers and progress.
- Netflix supplies empty now-playing metadata even after attention-state/bootstrap checks. Up Next can be stale or fail, so it isn't a reliable third-party playback source.
- Useful metadata arrives in later events rather than the almost-empty direct fetch reply. Address churn must be handled without re-pairing.

The matcher uses normalized title plus duration within ±15 min and exposes
candidate variants. It doesn't determine the actual audio mix; manual variant
selection remains required even for one hit. Backend/session rules, sustained
reconnect/watch behavior, ESP32 feasibility, and the product phases below are
still open. Samples and replay output stay under ignored
`.scratch/atv-companion/`.

## Matching policy

- require an exact normalized title match
- allow duration drift of ±15 min (±900 s)
- prefer stronger identifiers when present (bundle, canonical, program, store or provider content ID)
- let Infuse and Plex match on title plus duration, since they expose no stable app identifier
- treat Netflix as unsupported: the watcher receives empty payloads
- group results by movie, list its BEQ variants, and log to `.scratch/atv-companion/matches.jsonl`
- never auto-apply, even when one catalogue row remains

The external ezBEQ catalogue fetched by `tools/build-catalogue.py` stays the only
source of truth. If the watcher needs search fields (normalized and original
title, duration, year, content type, entry digest), add them to the compact index
already published for the ESP32; don't keep a second database.

Replay of captured samples against the upstream `database.json`:

- ambiguous (several digests): `Example Film C`, `Example Film D`, `Example Film B`
- no match: `Example Film F`, `Example Film A`, `Example Film E`

Title plus duration finds likely movies but often can't pick one variant, because
the catalogue holds several same-title entries for different audio mixes or
editions with similar runtimes. AVSForum guidance is to match the BEQ to the
actual audio mix; a mismatched entry is unsupported and can be risky. The watcher
can't tell the codec or mix, so it only suggests.

Spike state lives in gitignored `.scratch/atv-companion/`: `devices.json`,
`credentials.json`, `metadata.jsonl`, `matches.jsonl`, `debug/`. Decide the
production persistence format after the watcher is proven.

## Automation boundary

Manual apply in, automatic reset out:

- never auto-apply a variant because a movie matches
- auto-reset to a user-configured default preset/slot is on by default and can be turned off
- arm it only when the user applies a variant from the detected-movie flow
- after apply, require the same movie to be observed again before the session is active
- keep the session alive while that movie matches
- reset only after the movie is absent for a sustained grace period, never on one empty or changed payload
- disarm at once if the user changes preset/slot, clears the BEQ or applies another variant
- treat disconnects, idle and unknown metadata as weak exit signals under the same grace period

This tolerates pause screens, menus, empty payloads and short reconnect gaps, and
never guesses the variant on the way in.

## Product Phases

This is the plan of record, including the custom UI.

Pairing and reconnect work, and Infuse and Plex were validated on real playback.
Still to prove: catalogue matching good enough to rely on, stable reconnect over
long periods, and the ESP32.

Product goal:

- pick the one Apple TV to watch
- see what is playing now
- show the detected movie match
- show the matching BEQ variants
- let the user choose the variant to apply
- preserve a default "normal" slot or preset
- support optional auto-reset back to that default after a watcher-owned movie session ends

Scope:

- one watched Apple TV per product instance, no multi-Apple-TV management (one MiniDSP/receiver chain has one relevant Apple TV)
- the automation boundary above
- stock ezBEQ stays available as `/classic`, with no broad frontend rewrite; the custom flow is Apple-TV-first, not catalogue-first
- the next work is the backend session model and the ESP32 gate, not more protocol digging

Phase 1: desktop watcher lock-in

- keep the current desktop watcher as the source of truth unless something regresses
- define backend session state for the one watched Apple TV, detected movie, candidate variants, chosen variant, default slot or preset, and auto-reset state
- implement the automation boundary rules
- confirm the watcher cadence and reconnect behavior are good enough for daily desktop use

Phase 2: early ESP32 feasibility gate

- keep it narrow, disposable, and separate from the main product path
- no custom UI is required for this gate
- first prove the Companion client can run acceptably on the actual ESP32 target:
  - reconnect with persisted credentials
  - perform the Companion handshake
  - fetch and/or subscribe to now-playing metadata
  - keep a long-running watcher alive without obvious memory or stability problems
- if pairing on-device is straightforward, include it in this gate; if not, start with imported credentials and prove reconnect/watch first
- use the existing compact ESP32 catalogue artifacts if any local title/runtime lookup is needed; do not introduce a second watcher-only database
- this is a hard product gate:
  - if the watcher cannot be made reliable enough on ESP32, stop ATV product work before investing in a custom UI
  - if the watcher works on ESP32 well enough, continue to the custom UI phase

Repo-specific implementation guidance for the ESP gate:

- do not try to transplant the desktop spike wholesale into firmware
- the current ESP32 codebase uses blocking `std` plus dedicated worker threads and `Arc<Mutex<...>>` shared state, not a Tokio-style runtime
- the first embedded watcher should follow that existing pattern:
  - one dedicated background watcher service
  - shared watcher state exposed to the rest of the firmware
  - small debug/inspection surface first, before any product UI
- the first embedded milestone should be narrower than the desktop spike:
  - imported credentials are acceptable
  - selected device ID plus manual host is acceptable
  - reconnect plus watch is the real go/no-go test
- keep the embedded scope single-device as well:
  - one watched Apple TV
  - one stored credential record in active use
  - no multi-ATV selection UX is required for this gate
- do not make Bonjour discovery the first embedded hurdle
- do not make on-device pairing the first embedded hurdle
- once reconnect/watch is proven on the board, discovery and pairing can become follow-up embedded slices

Repo-specific persistence guidance for the ESP gate:

- use NVS for small durable watcher config such as:
  - selected Apple TV device ID
  - paired credential blob
  - small reconnect hints or watcher settings
- use LittleFS for file-like watcher data such as:
  - raw metadata samples
  - debug dumps
  - optional exported logs
- keep the same rough split the firmware already uses elsewhere: NVS for small config, LittleFS for larger file-like state

Repo-specific observability guidance for the ESP gate:

- treat runtime observability as part of the feasibility check, not a later polish task
- expose enough watcher state to answer the real kill-question quickly:
  - connected / reconnecting / failed state
  - last successful metadata time
  - reconnect count
  - last error
  - heap free / heap minimum around watcher activity
- if the watcher appears unstable on ESP32, the first response should be more diagnostics, not more product UI work

Phase 3: minimum custom UI slice

- build the smallest product-owned UI needed for the watcher flow while keeping stock ezBEQ available at `/classic`
- first UI scope:
  - Apple TV discovery screen
  - pair / unpair flow
  - watched-device selection for the single active watched Apple TV
  - watcher connection state
  - current now-playing panel
  - matched movie candidate, match confidence, duration delta, and BEQ variants
  - default "normal" slot or preset selection
  - auto-reset enabled toggle (default on)
  - current movie-session state: armed, pending confirmation, active, grace, disarmed
  - actions such as `Apply`, `Apply And Auto-Reset`, `Reset Slot`, and `Remember This Variant`

Phase 4: safe automation

- keep entry manual: no automatic BEQ apply from Companion matching alone
- automatic reset out is the default behavior after a watcher-owned movie session ends
- allow the user to disable automatic reset out
- tune the grace-period behavior against real pause/menu/reconnect cases

Phase 5: desktop soak testing

- use the full flow on real Infuse and Plex playback over time
- tune the exit rules and grace windows
- confirm the default-slot behavior feels right in daily use
- confirm the narrow custom UI already solves the main workflow cleanly

Phase 6: broader product integration

- only after the desktop and ESP32 watcher flows are stable, decide what pieces to fold into the main product path
- only after that, decide whether a broader main-UI replacement is warranted
- only after that, do the real product integration work rather than keeping ATV in spike-shaped slices

Flash budget for the ESP32 gate: two 3 MB app slots and about 9.9 MB data, with
the ezBEQ bundle about 6.9 MB. Remeasure watcher headroom against that.

Before the custom UI: the desktop watcher is proven end to end, one ESP32 path
proves reconnect and watch on the device, and the shared code, persistence,
reconnect requirements and apply policy are known.

Kill criteria for the spike should stay explicit:

- pairing is too brittle to rely on
- metadata is too weak or inconsistent to match usefully
- the watcher cannot be made acceptably stable or memory-safe on ESP32
- the required implementation path is not something we would ship
