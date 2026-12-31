# Apple TV companion

The plan: watch one Apple TV on the LAN, find out which film it plays, match it to the
ezBEQ catalogue and let the user choose the BEQ variant. The watcher only observes. It
doesn't need remote control, touch, keyboard, Siri, starting playback or AirPlay.

A desktop experiment in [atv-companion-spike](../atv-companion-spike/) works for Infuse
and Plex titles. Nothing runs on the board yet. Next are the session rules in phase 1
and the [test on the board](#phase-2-test-on-the-board), which decides whether the work
goes on.

## What is known

- Apple has no public API that shows what an Apple TV on the LAN is playing. Its own remotes use the private frameworks `Rapport` (transport and sessions), `TVRemoteCore` (remote client) and `MediaRemote` (playback data).
- Independent clients do it over the Companion Link protocol: pair once, then verify the pairing, encrypt the session and subscribe to events. Apple Home isn't needed.
- Without pairing there is no title on tvOS 26 and newer. AirPlay's Bonjour records only tell not playing, local media and receiving AirPlay apart. Old `DMAP` Home Sharing can expose credentials in its Zeroconf properties.
- Captured traffic shows discovery, frame headers, timing and lengths only. To read it you need the session keys, as a client or a proxy has them.

### Protocol

- Service `_companion-link._tcp.local.`; a frame is one type byte and three length bytes.
- Order: discover, pair (pair-setup) and store the credentials; then for each connection pair-verify, `_systemInfo`, `_sessionStart`, `_interest` for now-playing and system status. After pair-verify everything is encrypted. `FetchCurrentNowPlayingInfoEvent` and `FetchUpNextInfoEvent` are optional.
- Useful fields: title, episode title, season and episode, duration, elapsed time, playback state and rate, timestamp, bundle ID, canonical ID, iTunes Store identifier, program ID, show ID, product page URL, artwork. Films mainly need title, duration, and bundle, canonical, program or store ID.
- Newer tvOS versions look at the identity in `_systemInfo`, and there is a report of pairing trouble on tvOS 26.3. Keep the client's identity and credentials stable, offer to pair again, and log the start of a connection.

### Checked with a real Apple TV

| App | What arrives |
|---|---|
| Infuse, Plex | Title and duration. No reliable app or program identity and no progress. The UUIDs belong to the item, not the app |
| Prime Video | App and content identifiers. No program, show or episode fields in the captured film |
| Apple TV app | Also program and store identifiers and progress |
| Netflix | Empty metadata, also after the attention-state checks |

- Useful metadata comes in later events. The answer to a direct fetch is almost empty.
- Up Next can be old or fail, so it isn't a source for other apps.
- The Apple TV's address changes. Reconnecting has to work without pairing again.
- Of six captured titles, three matched several catalogue entries and three none.

## Matching

- The normalized title must be equal, and the duration within 15 minutes (900 s).
- Stronger identifiers (bundle, canonical, program, store or provider content ID) win where they exist. Infuse and Plex have none, so title and duration decide. Netflix isn't supported.
- Results are grouped by film and list its BEQ variants.
- The [experiment's matcher](../atv-companion-spike/src/matcher.rs) uses title and duration only, and lists variants without grouping them.
- **A variant is never applied by itself, even if only one is left.** The catalogue has entries with the same title for different audio mixes and editions, with similar runtimes. A BEQ has to fit the actual mix; a wrong one can be risky, and the watcher can't see codec or mix.
- The ezBEQ catalogue from `tools/build-catalogue.py` stays the only source. If the watcher needs more search fields (normalized and original title, duration, year, content type, digest), add them to the compact index that the board already gets. No second database.

## Automation

The user applies a variant. Only the way back is automatic:

- The automatic reset to a default preset or slot, which the user chooses, is on by default and can be turned off.
- It is armed only when the user applies a variant from the detected film.
- The session becomes active when the same film is seen again after that, and lasts while it matches.
- The reset comes only after the film has been gone for a longer grace period, never after one empty or changed message. A lost connection, idle and unknown metadata count as weak signs under the same period. This covers pause screens, menus and short reconnects.
- It is disarmed at once when the user changes the preset or slot, clears the BEQ or applies another variant.

## Phases

Scope: one Apple TV per MiniDSP. ezBEQ stays available at `/classic`, without a rewrite. The page for the watcher starts from the film that is playing, not from the catalogue.

### Phase 1: desktop

- Backend state: the Apple TV, the detected film, its variants, the chosen one, the default slot or preset, the state of the automatic reset.
- The automation rules above.
- Polling and reconnecting are good enough for daily use.

### Phase 2: test on the board

The smallest watcher that answers one question: does it reconnect and keep watching on the ESP32, for a long time and without memory problems? If not, the Apple TV work stops here, before any page is built.

- Imported credentials, a chosen device ID and a fixed host are enough. Bonjour and pairing on the board come later.
- One background thread with shared state behind `Arc<Mutex<...>>`, like the firmware's other services. Don't port the desktop experiment, which uses Tokio.
- One Apple TV, one stored credential.
- NVS holds the device ID, credentials and reconnect hints. LittleFS holds samples, dumps and logs.
- A debug route shows the state (connected, reconnecting, failed), the time of the last metadata, the number of reconnects, the last error, and free and lowest heap. If the watcher is unstable, add diagnostics before anything else.
- Flash: two app slots of 3 MB and about 9.9 MB for data, of which the ezBEQ bundle takes about 6.9 MB. Measure again.

### Phase 3: a small page

Find, pair and unpair an Apple TV; connection state; what is playing; the matched film with confidence, difference in duration and BEQ variants; the default slot or preset; a switch for the automatic reset; the session's state (armed, waiting for confirmation, active, grace period, disarmed); the actions Apply, Apply And Auto-Reset, Reset Slot and Remember This Variant.

### Phases 4 to 6

4. The automatic reset, tuned with real pauses, menus and reconnects.
5. Daily use on desktop with Infuse and Plex over a longer time.
6. Then decide what moves into the main product, and whether the main page changes.

Stop the project if pairing is too brittle, the metadata is too weak to match, the
watcher isn't stable on the board, or it needs an implementation we wouldn't ship.

## Where the code stays

The watcher has its own crate and isn't part of `protocol`, `daemon` or `app-esp32` until
it has proved itself. It must stay portable, not only for macOS. The now-playing model,
matching with its confidence, the rules for applying and the configuration may be shared
later; discovery, pairing, credentials and reconnecting may not be.

Its state is in the ignored folder `.scratch/atv-companion/`: `devices.json`,
`credentials.json`, `metadata.jsonl`, `matches.jsonl` and `debug/`. The format for the
product isn't decided. Commands: `scan`, `pair`, `watch` and `match`, for example
`cargo run -p atv-companion-spike -- scan`.

## Sources

Other implementations, to learn the behaviour from. Write our own code.

- [apple-protocols](https://github.com/basmilius/apple-protocols) (TypeScript, `packages/companion-link/src/{messages,pairing,protocol}.ts`): the first place to look for the messages above.
- [pyatv](https://github.com/postlund/pyatv): pairing, reconnecting, storage, edge cases. [Companion protocol](https://pyatv.dev/documentation/protocols/#companion-link), [connecting](https://pyatv.dev/development/scan_pair_and_connect/), [features](https://pyatv.dev/documentation/supported_features/), [FAQ](https://pyatv.dev/support/faq/). Its [atvproxy](https://pyatv.dev/documentation/atvproxy/) sits between a remote and an Apple TV and logs the decrypted messages. Issues about newer tvOS: 2325, 2461, 2656, 2837; about old Home Sharing: 214.
- [AppleTVr](https://github.com/LaurentVoillot/AppleTVr) (macOS; `ATVDiscovery.swift`, `CompanionConnection.swift`, `SRPClient.swift`, `OPACK.swift`; SRP and ChaCha20-Poly1305): to compare framing and sessions.
- [mediaremotetv-protocol](https://github.com/jeanregisser/mediaremotetv-protocol) (the older MRP) and [AirPlay discovery](https://openairplay.github.io/airplay-spec/service_discovery.html): history only.

Apple:

- Remotes: [iPhone and iPad](https://support.apple.com/en-ca/108778) (same WiFi, four-digit code), [Watch](https://support.apple.com/en-ca/guide/tv/atvb701cadc1/26/tvos/26) (the setting Remote App and Devices), [InSight](https://support.apple.com/en-ca/guide/tv/atvb7944597f/26/tvos/26).
- Developers: [Bonjour](https://developer.apple.com/bonjour/), [its programming guide](https://developer.apple.com/library/archive/documentation/Cocoa/Conceptual/NetServices/Articles/programming.html), [remote interactions](https://developer.apple.com/documentation/avfoundation/supporting-remote-interactions-in-tvos), [WWDC 2017, 251](https://developer.apple.com/videos/play/wwdc2017/251/) (apps publish Now Playing, the remote shows it), [WWDC 2022, 110338](https://developer.apple.com/videos/play/wwdc2022/110338/) (`MPNowPlayingSession`, `MPNowPlayingInfoCenter`, `MPRemoteCommandCenter`).
- Security: [Ed25519 identities and encrypted HAP sessions](https://support.apple.com/en-ca/guide/security/sec3a881ccb1/web), [keys for each session with `HKDF-SHA512`](https://support.apple.com/en-ca/guide/security/sec5d283419e/web).
- Captures: [recording](https://developer.apple.com/documentation/network/recording-a-packet-trace), [analysing](https://developer.apple.com/documentation/network/troubleshooting-packet-traces).

Names in Apple's private frameworks, for searching. The `.tbd` files are in
`/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX26.2.sdk/System/Library/PrivateFrameworks/{TVRemoteCore,MediaRemote,Rapport}.framework/Versions/A/`,
runtime headers in
`https://raw.githubusercontent.com/qingralf/iOS18-Runtime-Headers/master/PrivateFrameworks/`.

| Where | Names |
|---|---|
| `TVRemoteCore` | `TVRCFetchAttentionState`, `TVRCFetchCurrentNowPlayingInfoEvent`, `TVRCFetchUpNextInfoEvent`, `TVRCNowPlayingInfoEvent`, `TVRCSystemStatus`, `TVRCNowPlayingInfo`, `TVRCPINEntryAttributes`, `TVRCRapportDeviceImpl`, `TVRCRapportDeviceQuery` |
| `TVRCRPCompanionLinkClientWrapper.h` | `_mediaManager`, `_nowPlayingInfo`, `_fetchTVSystemStatusAndStartMonitoring`, `_startMonitoringNowPlayingInfo`, `_startMonitoringTVSystemStatus`, `registerEvent:options:handler:`, `sendEvent:options:response:`, `fetchUpNextInfoWithPaginationToken:completion:`, `markAsWatchedWithMediaIdentifier:completion:`, `playItem:completion:` |
| `TVRCDevice.h`, `../protocols/TVRCDeviceDelegate.h` | `nowPlayingInfo`, `device:updatedNowPlayingInfo:` |
| `TVRCNowPlayingMetadata.h` | `bundleID`, `canonicalID`, `duration`, `episodeNumber`, `episodeTitle`, `extendedDescription`, `genre`, `iTunesStoreIdentifier`, `mainContentStartTime`, `productPageURL`, `programID`, `releaseDate`, `seasonNumber`, `showID`, `showProductPageURL`, `timeOffset`, `timestamp`, `title` |
| `TVRCRapportMediaEventsManager.h` | `RPMediaControlSession * _mediaSession`, `sendMediaEvent:`, `supportedMediaCommands`, `volumeSupported` |
| `MediaRemote` | `MRRapportTransport` (`RPCompanionLinkDevice *targetDevice`), `MRNowPlayingClientProtobuf._bundleIdentifier`, `MRNowPlayingInfoProtobuf` with `_title`, `_artist`, `_album`, `_duration`, `_elapsedTime`, `_playbackRate`, `_timestamp`, `_artworkDataDigest` |
| `Rapport` | `RPCompanionLinkDevice.h`: pairing and session properties |

Metadata from other places: Infuse has [playback links](https://support.firecore.com/hc/en-us/articles/215090997-API-for-Third-Party-Apps-Services)
with TMDB IDs and [server sync](https://support.firecore.com/hc/en-us/articles/4405110679447-Media-Server-Sync),
but no "now playing". Plex and Trakt are in [their own plan](TODO3-Plex-Trakt-Int.md).
