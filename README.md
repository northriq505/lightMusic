# lightMusic (SimpMusic Lite for Windows)

A very lightweight Windows music app based on the
[SimpMusic](https://github.com/maxrave-dev/SimpMusic) protocols
(InnerTube WEB_REMIX and QR Login Sync).
Rust + native Win32 controls — not web/Electron/WebView. The UI is
deliberately simple: plain default controls, no decoration.

Target: under 150 MB RAM on a Celeron N4500 / 8 GB / Windows 10 laptop
(measured around 9–15 MB while playing).

Note: this project is vibecoded — built with an AI assistant, tested
live on real hardware along the way.

## How to use

1. Run `lightMusic.exe`. That is the only file you need: yt-dlp is
   embedded in the app and extracted once to
   `%APPDATA%\lightMusic\bin\yt-dlp.exe` on first run.
2. Search for a song, double-click to play. The queue follows the
   list you opened, in exact server/playlist order. Every song and
   playlist row shows a small album cover; the playing song's cover,
   title, and artist are at the bottom left.
3. Login (optional, for your account playlists): press **QR Login**,
   then scan the QR from SimpMusic on your phone. Phone and laptop
   must be on the same WiFi. Windows Firewall will ask once — choose
   **Private network**.
4. **My Playlists** shows Liked Songs, Mixed for You, and your
   account playlists. Double-click to open, double-click a song to
   play.
5. **Logout** removes the cookie from this laptop.

## Settings

Everything lives behind the **Settings** button:

- **Quality** (Low / Medium / High): stream quality, applies to the
  next song loaded.
- **Cache**: played songs are cached on storage, SimpMusic
  style, in `%APPDATA%\lightMusic\cache\` across restarts. A cached
  song plays instantly with no stream fetching (status shows
  "Playing (cache).").
- **Cache limit** (500 MB / 1 GB / 2 GB / 5 GB): when the cache is
  full, the least recently played songs are removed first. The song
  currently playing is never removed.
- **Theme** (Light / Dark / Device): Device follows the Windows
  app theme and switches live when Windows does. Applies
  immediately, no restart.
- **Discord Rich Presence** (on by default): when the Discord
  desktop app is running on the same PC, your profile shows
  "Listening to lightMusic" with the song title, artist, album
  cover, and progress. It clears on stop/quit and reconnects by
  itself if Discord starts later. Untick to turn it off.
- **Clear cache**: empties the active cache (a song currently
  playing from cache is kept until it ends).

Settings are saved immediately to
`%APPDATA%\lightMusic\config.txt`.

Next to the transport buttons are **Shuffle: On/Off** and
**Repeat: Off/All/One** (also saved in config.txt). Shuffle picks
a random next song, never the same song twice in a row; Repeat
All wraps the queue, Repeat One replays the current song (the
Next button still moves on). Keyboard: Space = play/pause,
Left/Right = previous/next (not while typing in Search).
Double-click a song to play it.

Songs are fetched directly from YouTube's InnerTube player
endpoint (one HTTPS request, no helper process): the song is
downloaded into the cache first and played from the local copy,
because Media Foundation refuses those stream URLs as a remote
source. The direct path asks the VISIONOS InnerTube client
first — the same client yt-dlp uses when no JavaScript runtime
is available, whose plain audio URLs need no PO token — then
IOS, then ANDROID_VR (those two can answer 403 depending on
the IP, because their URLs expect a PO token). Each client's
download tries a few request variants (the issuing client's
User-Agent, range header vs range query parameter).
The embedded yt-dlp is an automatic fallback (its stream is
played remotely, as before), and a Media Foundation error
retries once through the other path. At most one yt-dlp process
ever runs at a time in the whole app, and prefetching never
uses yt-dlp at all. The yt-dlp fallback is also hard-capped at
about 20% of total CPU through a Windows Job Object, because
low priority alone still let it burn a full core on a 2-core
laptop and stutter a game; a song that needs the fallback may
therefore start a little slower. Background work (downloads,
thumbnails, the yt-dlp fallback) runs at low priority, and the
next song is
prefetched into the cache while the current one plays, so song
changes are instant and do not stutter a game running
alongside.

While a song plays, lightMusic appears in the Windows media
panel (lock screen / volume overlay, like a browser) with the
song title, artist and album art; its Play/Pause/Next/Previous
buttons and keyboard media keys control playback.

Note: this app is deliberately simple — plays here are NOT recorded
in Google History/Recap. Login is only used to read your account
playlists.

The login cookie is stored DPAPI-encrypted per user in
`%APPDATA%\lightMusic\session.bin`, never in plain text.
(This app was previously called NorthriqMusic; on first run,
`session.bin` and `config.txt` are copied automatically from
`%APPDATA%\NorthriqMusic\`, and the old folder is left untouched.)

## Embedded yt-dlp

lightMusic embeds the official yt-dlp 2026.12.12
(SHA256 `4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6`)
as a fallback stream resolver; it only runs when the direct
InnerTube download fails (or Media Foundation refuses the local
copy), and exits right after. That is
why `lightMusic.exe` is about 26 MB instead of 2.5 MB — RAM use is
unchanged.

To update yt-dlp manually, put a newer `yt-dlp.exe` in the same
folder as `lightMusic.exe`; that copy takes priority over the
embedded one. Delete it to go back to the embedded version.

yt-dlp is released under the Unlicense (public domain).

## Build

Requires Rust stable. Note: `assets/yt-dlp.exe` is not in this repo
(it is a 23 MB binary). Before building locally, download the
official yt-dlp 2026.12.12 from
<https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.12/yt-dlp.exe>,
verify its SHA256 is
`4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6`,
and place it at `assets/yt-dlp.exe`. The GitHub Actions workflow
does this download and hash check automatically.

On Windows (MSVC):

```powershell
cargo build --release
```

Cross-compile from Linux (mingw-w64):

```bash
rustup target add x86_64-pc-windows-gnu
cargo build --target x86_64-pc-windows-gnu
```

The dev profile uses opt-level 2 without LTO (fast iteration); the
release profile uses thin LTO + strip. The GitHub Actions workflow in
`.github/workflows/build.yml` builds the exe on windows-latest with
dependency caching and uploads it as an artifact.

Logic unit tests (InnerTube parsing, Login Sync seal/open, SAPISIDHASH,
payload, cache, settings, theme, media-panel mapping): `cargo test`
on any host.

The app icon (Ariq's lightning/audio-bars logo, black on a
white rounded tile) is stored as text in `assets/icon-*.png.b64`;
`build.rs` assembles the multi-size `.ico` resource from it, so
no binary icon file lives in the repo. `build.rs` locates the
resource compiler itself (`rc.exe` in the Windows SDK bin folder
for MSVC, `windres` for mingw) and fails the build if the
icon/manifest resources cannot be embedded — after building,
`scripts/check-resources.py dist/lightMusic.exe` verifies them.

## License

GPL-3.0. A derivative project following the SimpMusic protocols
(GPL-3.0, © maxrave-dev and contributors). Not an official SimpMusic
or YouTube app. Embedded yt-dlp is Unlicense (public domain).
