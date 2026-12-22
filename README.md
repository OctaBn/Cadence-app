<p align="center">
  <img src="docs/logo.png" width="96" alt="Cadence logo" />
</p>

<h1 align="center">Cadence</h1>

<p align="center">
  A fast, ad-free music player for Android.<br />
  YouTube Music's whole catalogue, your own music files and podcasts, in one clean app.
</p>

<p align="center">
  <a href="https://github.com/OctaBn/Cadence-app/releases/latest"><b>Download for Android</b></a>
  ·
  <a href="#features">Features</a>
  ·
  <a href="#how-it-works">How it works</a>
</p>

<p align="center">
  <img src="docs/screenshots/home.png" width="180" alt="Home" />
  <img src="docs/screenshots/now-playing.png" width="180" alt="Now Playing" />
  <img src="docs/screenshots/search.png" width="180" alt="Search" />
  <img src="docs/screenshots/podcast-page.png" width="180" alt="A podcast" />
</p>

---

## Why Cadence

- **No ads, no account, no tracking.** Nothing to sign up for. Your likes, playlists and history stay on your device, with a backup every week.
- **Everything in one place.** Songs and albums from YouTube Music, the music files already on your phone, and podcasts.
- **Feels like Spotify.** Home with daily mixes and recommendations, a queue, smart shuffle, lyrics, a full-screen player and swipes.
- **Light.** About 40 MB, dark from top to bottom, and it updates itself.

## Features

**Listening**
- Search songs, artists, albums and podcasts. Your own songs (liked, downloaded, in playlists, played a lot) come first.
- Album and artist pages, with every artist of a song a tap away.
- Gapless playback and optional crossfade (up to 12 s), with a 10-band equalizer.
- If a YouTube stream fails, Cadence checks it again after a short wait. If it recovers, playback retries once. If the connection stays down, press Play to retry the same song. Only a song reported unavailable can be skipped automatically after a YouTube error.
- Synced lyrics that follow the song, and lyric cards you can share as a picture.
- Autoplay: when a list ends, similar songs keep going.
- "Don't play this song": radio, mixes and suggestions leave out the songs you're tired of.

**Your library**
- Liked songs, playlists (with your own cover photos), and pinned playlists.
- Import playlists from YouTube, YouTube Music or Spotify links.
- Downloads for offline listening, by hand or automatically (on Wi-Fi, or on mobile data too if you like), in three qualities, all listed in Settings. They keep going with the screen off, and carry on where they stopped after a lost connection or closing the app. Songs YouTube refuses for now stay on the list and are tried again next time you open the app.
- Import the music files already on your phone.
- Find and sort inside any list.
- Backups: one every week by itself in Downloads → Cadence backups (the last four are kept), or whenever you like, and restore them anywhere.

**Made for you**
- Daily mixes built from what you play most.
- Recommendations on Home, and "New from artists you follow".
- Start radio from any song, playlist or artist.
- Smart shuffle: songs like your playlist's are mixed in, marked with a spark.
- Profile: minutes listened, top artists, songs and albums for the week, month, year or all time.
- Your year in music: a story-sized card with your minutes, top artist and top songs, to share.
- Notifications when artists and podcasts you follow put out something new, even with Cadence closed.

**Podcasts**
- Search any podcast (from Apple's public podcast directory) and follow it.
- Episodes start right where you stopped, with skip back 15 s, ahead 30 s and speeds from 0.5× to 3×.
- New episodes on Home, and episodes can be downloaded.

**Around the phone**
- Lock-screen and notification controls, a home-screen widget and Android Auto.
- See where the music plays (the Bluetooth speaker's or headphones' name, under the song) and switch with one tap.
- Scroll down in Now Playing for the lyrics (following the song), the artist's bio and more of their songs.
- Subtle animations throughout: Now Playing rises out of the player bar, pages slide, covers fade in (off with Android's "Remove animations").
- Sleep timer, swipe gestures, and a floating tab bar if you like it.
- Share songs, albums and playlists with a link. Friends with Cadence open it straight in the app; everyone else gets a page with YouTube Music.
- Open YouTube and YouTube Music links in Cadence from the share menu.

## Install

### Android

1. Download the latest `Cadence-x.y.z.apk` from [Releases](https://github.com/OctaBn/Cadence-app/releases/latest).
2. Open it and allow your browser or file manager to install apps when Android asks.
3. That's it. Cadence tells you when a new version is out and updates itself.

It works on Android 7 and newer, on 64-bit and older 32-bit phones. Some phones (Xiaomi, for example) close apps in the background to save battery; if the music stops with the screen off, set Cadence's battery setting to "No restrictions".

Cadence used to have a Windows version too (1.1.0 and 1.1.1). It was retired in 1.2.11 so the phone app gets all the attention; copies already installed keep working but get no more updates.

## How it works

Cadence finds music through YouTube Music and plays it through [yt-dlp](https://github.com/yt-dlp/yt-dlp), which turns a song into an audio stream, so there are no ads and no account. On phones, yt-dlp runs inside the app with its own Python (through [youtubedl-android](https://github.com/JunkFood02/youtubedl-android)) and stays loaded between songs, so a new song starts in a few seconds, and songs you're likely to play next are looked up before you tap them.

Podcasts are read straight from each show's RSS feed, so episodes are the publisher's own files. Lyrics come from [LRCLIB](https://lrclib.net).

There's no server behind Cadence and no local web server either: the app streams audio to itself through a private `media://` protocol. Everything you make (likes, playlists, history, downloads) is stored on your device.

```
 Web page (src/)                          Rust core (src-tauri/src/)
 ───────────────                          ──────────────────────────
 search ──────────── invoke("search") ──▶ ytmusic.rs    YouTube Music
 <audio src="media://…/yt/ID"> ─────────▶ media.rs      yt-dlp → audio stream, fetched in ranges
 <audio src="media://…/pod/ID"> ────────▶ media.rs      podcast episode from its feed
 likes, playlists, plays ───────────────▶ db.rs         SQLite
 lyrics ────────────────────────────────▶ lyrics.rs     embedded tags, else LRCLIB
 podcasts ──────────────────────────────▶ podcasts.rs   Apple's directory + RSS
 Android-only parts ────────────────────▶ android-plugin (Kotlin): yt-dlp, media session,
                                           widget, Android Auto, file import, backups,
                                           new release checks
```

For playback and downloads, Cadence asks yt-dlp for the selected audio URL, request headers, file type and size when known.

Android bundles the [OctaBn yt-dlp fork](https://github.com/OctaBn/yt-dlp) based on 2026.12.12. The Python worker loads YouTube in the background at launch and exits after ten idle minutes. Cadence prepares the next track as the queue changes. Playback and downloads share pending lookups. The app keeps up to 64 resolved streams in memory and refreshes them after three hours or a minute before a known URL expiry, whichever comes first. Different audio qualities use separate entries.

For each song the fork asks YouTube's quick `visionos` player first, and `tv_samsung` only when that has nothing to play. If YouTube refuses the stream it gave, the next lookup asks both.

The fork always goes first. Beside it the app keeps the official yt-dlp as a backup: about half a minute after launch, and then once a day while the app runs on an unmetered connection, it looks for a newer stable release on GitHub. Temporary failures are retried after one to six hours. It downloads only from yt-dlp's own releases, checks the file against the release's SHA-256 list (and GitHub's own checksum), makes sure it runs on the phone, and only then puts it in use, keeping the copy before it until the next update. When the fork can't read a song because YouTube changed something (not for network trouble, sign-in or bot checks, or a video that's gone), that one lookup runs once more with the official copy, in a Python of its own and with its own cache. The next lookup starts with the fork again. Settings shows the backup's version and which copy answered the last lookup (`ytdlp/official.rs`).

The fork updates with the app. To refresh it, build the fork's CPython 3.12 Android archive with `devscripts/make_android.py`, replace `src-tauri/android-plugin/android/src/main/res/raw/ytdlp` and update the SHA-256 in `CadencePlugin.kt`. The plugin checks the installed copy at startup so an older download cannot override the bundled version.

It's built with [Tauri 2](https://tauri.app): a Rust core and a plain TypeScript page, no framework.

## Project layout

| Path | What's there |
| --- | --- |
| `src/` | The page: `main.ts` (screens), `player.ts` (queue, gapless, crossfade, shuffle), `podcasts.ts`, `phone.css` (the phone layout) |
| `src-tauri/src/` | The Rust core: YouTube Music, yt-dlp, streaming, database, podcasts, lyrics, downloads, sharing, updates |
| `src-tauri/android-plugin/` | Android-only parts in Kotlin |
| `src-tauri/gen/android/` | The Android project |
| `share-page/` | The page shared links open, published on GitHub Pages |

## A note on YouTube

Cadence isn't affiliated with or endorsed by YouTube, Google, Spotify or Apple. Playing YouTube without its official player goes against YouTube's Terms of Service. Cadence is a personal, non-commercial project for educational use; use it at your own discretion.

## License

Cadence is free software under the [GNU General Public License v3.0](LICENSE). You can use, study, share and change it; if you share a changed version, share its source code too, under the same license.
