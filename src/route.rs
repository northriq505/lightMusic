//! Playback path decisions (pure logic, unit-tested).
//!
//! Live lesson 2026-12-23: a googlevideo URL from a mobile InnerTube
//! client downloads fine with ureq but Media Foundation refuses to
//! play it as a remote source ("Media Foundation error while playing
//! the stream") — MF cannot be given the headers/range behaviour the
//! URL wants. So the direct path never hands a remote URL to MF:
//! resolve directly, download the whole song into the cache, play
//! the local file/bytes. Only the yt-dlp fallback streams remotely
//! (proven in earlier builds), and an MF error on either source
//! retries once through the path not yet tried for that song.

/// URL passed to IMFMediaEngineEx::SetSourceFromByteStream for
/// RAM-cache playback. Per MF source-resolver semantics the URL
/// names the byte stream and its extension selects the byte-stream
/// handler; the bytes still come from the stream. It must NOT be
/// empty: an empty BSTR reaches MF as a null pointer and live
/// playback failed synchronously with E_POINTER (0x80004003,
/// 2026-12-23). The earlier 0x80070002 failures are attributed to
/// the stream being released before MF's async load read it,
/// which the Player now prevents by holding the stream alive.
pub const BYTE_STREAM_URL: &str = "lightmusic.m4a";

/// How a song can be fetched for playback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayPath {
    /// InnerTube resolve + full download to cache, play local.
    DirectDownload,
    /// yt-dlp resolve, play the remote stream, cache in background.
    YtdlpStream,
}

/// What Media Foundation is currently playing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    /// Local cache file / RAM bytes.
    Local,
    /// Remote stream URL from yt-dlp.
    RemoteYtdlp,
}

/// Paths already attempted for the song now being started.
/// Reset on every new play request; each path is tried at most once
/// per song, so MF-error retries can never loop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attempts {
    direct: bool,
    ytdlp: bool,
}

impl Attempts {
    pub fn new() -> Attempts {
        Attempts::default()
    }

    pub fn mark(&mut self, path: PlayPath) {
        match path {
            PlayPath::DirectDownload => self.direct = true,
            PlayPath::YtdlpStream => self.ytdlp = true,
        }
    }

    pub fn tried(&self, path: PlayPath) -> bool {
        match path {
            PlayPath::DirectDownload => self.direct,
            PlayPath::YtdlpStream => self.ytdlp,
        }
    }

    /// Direct resolve/download failed before playback started:
    /// fall back to yt-dlp streaming (unless already tried).
    pub fn on_direct_failure(&self) -> Option<PlayPath> {
        if self.ytdlp {
            None
        } else {
            Some(PlayPath::YtdlpStream)
        }
    }

    /// Media Foundation reported an error for the current source:
    /// retry once through the other path, if it has not been tried
    /// for this song yet.
    pub fn on_mf_error(&self, source: SourceKind) -> Option<PlayPath> {
        match source {
            SourceKind::RemoteYtdlp if !self.direct => Some(PlayPath::DirectDownload),
            SourceKind::Local if !self.ytdlp => Some(PlayPath::YtdlpStream),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_stream_url_is_nonempty_m4a_hint() {
        // Regression: empty URL -> E_POINTER (0x80004003) live.
        assert!(!BYTE_STREAM_URL.is_empty());
        assert!(BYTE_STREAM_URL.ends_with(".m4a"));
    }

    #[test]
    fn direct_failure_falls_back_to_ytdlp_once() {
        let mut a = Attempts::new();
        a.mark(PlayPath::DirectDownload);
        assert_eq!(a.on_direct_failure(), Some(PlayPath::YtdlpStream));
        a.mark(PlayPath::YtdlpStream);
        assert_eq!(a.on_direct_failure(), None);
    }

    #[test]
    fn mf_error_on_remote_retries_direct_if_untried() {
        // yt-dlp was the first path (e.g. direct skipped/failed at
        // resolve time is marked, so use a fresh tracker where only
        // yt-dlp ran): MF error -> direct download retry.
        let mut a = Attempts::new();
        a.mark(PlayPath::YtdlpStream);
        assert_eq!(
            a.on_mf_error(SourceKind::RemoteYtdlp),
            Some(PlayPath::DirectDownload)
        );
        // After that retry both paths are spent: no loop.
        a.mark(PlayPath::DirectDownload);
        assert_eq!(a.on_mf_error(SourceKind::RemoteYtdlp), None);
        assert_eq!(a.on_mf_error(SourceKind::Local), None);
    }

    #[test]
    fn mf_error_on_local_retries_ytdlp_if_untried() {
        // Normal direct path: downloaded, playing local, MF errors
        // (corrupt file?): one yt-dlp stream retry.
        let mut a = Attempts::new();
        a.mark(PlayPath::DirectDownload);
        assert_eq!(
            a.on_mf_error(SourceKind::Local),
            Some(PlayPath::YtdlpStream)
        );
        a.mark(PlayPath::YtdlpStream);
        assert_eq!(a.on_mf_error(SourceKind::Local), None);
    }

    #[test]
    fn cache_hit_mf_error_can_still_try_ytdlp() {
        // Nothing attempted yet (plain cache hit): local MF error
        // may retry via yt-dlp, but a remote error with both paths
        // untried still prefers the direct download.
        let a = Attempts::new();
        assert_eq!(a.on_mf_error(SourceKind::Local), Some(PlayPath::YtdlpStream));
        assert_eq!(
            a.on_mf_error(SourceKind::RemoteYtdlp),
            Some(PlayPath::DirectDownload)
        );
    }
}
