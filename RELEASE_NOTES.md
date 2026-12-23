lightMusic v0.1 — first public build under the new version numbering.

A very lightweight Windows music app (Rust + native Win32, about 9-15 MB RAM while playing), QR Login Sync compatible with SimpMusic. Unofficial.

Features:
- Search and play, with album art on every song and playlist row.
- QR Login with SimpMusic on your phone (same WiFi) to play your account playlists, in exact playlist order with no recommendation songs mixed in.
- Songs play instantly without yt-dlp (direct stream), so CPU stays at 1-10% when changing songs. yt-dlp remains embedded only as a CPU-capped fallback.
- Song cache in Storage with a settable size limit and a Clear cache button; replaying a cached song is instant. Next song is prefetched in the background.
- Quality setting: Low / Medium / High.
- Theme: Light / Dark / Device (Device follows Windows), plus the app icon.
- Windows media panel support: title, artist, and album art on the lock screen and volume overlay, with working prev/pause/next and keyboard media keys.
- Discord Rich Presence: your profile shows "Listening to lightMusic" with song, artist, cover, and progress while Discord desktop is running. Can be turned off in Settings.
- Shuffle and Repeat (Off / All / One) next to the play controls, plus Space for play/pause and arrow keys for prev/next.

Download lightMusic.exe below — that's the only file you need. QR Login needs SimpMusic on your phone on the same WiFi.
