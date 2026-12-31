# Plex and Trakt

What Plex and Trakt could add to the [Apple TV companion](TODO2-ATV-Companion.md), and
what has to be checked first. The server and the firmware have no Plex or Trakt code.

## Decisions

- The Apple TV companion is the main path, and its matching rules apply. Plex and Trakt can add better identifiers or serve as a fallback. The first version doesn't wait for them.
- It doesn't have to tell Infuse from Plex: a good title and duration are enough for a suggestion.
- Trakt only enriches the data until its timing has been measured.
- None of the three shows the audio mix reliably, so none of them applies a BEQ by itself.

## Comparison

| | Apple TV companion | Plex webhook | Trakt |
|---|---|---|---|
| Sees | Infuse, Plex, Prime Video, Apple TV app; not Netflix | What plays through a Plex server | What Infuse or Plex reports to it |
| Identifiers | Title and duration for Infuse and Plex, more for the others | `guid`, `ratingKey`, `key` | Records linked to TMDB and IMDb |
| Timing | Live, on the LAN | Live | From Infuse probably seconds to tens of seconds, not measured. From Plex Sync every hour |
| Needs | Pairing | Plex Pass | A Trakt account, over the Internet |

## Plex

- [Webhooks](https://support.plex.tv/articles/115002267687-webhooks/) post a multipart HTTP request to a URL. Events: `media.play`, `media.pause`, `media.resume`, `media.stop`, `media.scrobble`, `playback.started`.
- Fields: `event`, `user`, `owner`; `Account` (`id`, `title`); `Server` (`title`, `uuid`); `Player` (`title`, `uuid`, `local`, `publicAddress`); `Metadata` (`ratingKey`, `key`, `guid`, `type`, `title`, parent and grandparent fields for episodes).
- [Server API](https://developer.plex.tv/pms/): `GET /status/sessions`, and the event stream `/:/events`. There is a WebSocket too; its path isn't confirmed.

## Trakt

- [API](https://trakt.docs.apiary.io/reference/notes): `POST https://api.trakt.tv/scrobble/start`, `/scrobble/pause` and `/scrobble/stop`. Headers, body and login still have to be read from the current documentation.
- [Infuse](https://support.firecore.com/hc/en-us/articles/4405098078743-Trakt-Sync) sends watched history, the position in unfinished items, ratings and comments. The user has to link the account and turn on scrobbling. Firecore doesn't say how soon Trakt shows it.
- [Plex Sync](https://forums.trakt.tv/t/plex-sync/69047) runs every hour and copies history, library and ratings. It doesn't show what is playing now; Trakt recommends the Plex webhook for that.
- [Apps that work with Trakt](https://trakt.tv/apps).

## Open

- [ ] Capture a Plex webhook from an Apple TV, for a film and an episode. Write down the fields that really arrive, and whether they lead to a TMDB, IMDb or catalogue entry without comparing titles.
- [ ] Find the path of the Plex server's WebSocket.
- [ ] Confirm what the three Trakt scrobble routes expect and answer.
- [ ] Measure the delay from the start of playback: Infuse to Trakt (until "watching now" shows it), Plex webhook to a receiver on the LAN, Plex Sync to Trakt.
- [ ] Then decide whether Plex and Trakt only enrich the data, are a second trigger, or are preferred where they exist.
