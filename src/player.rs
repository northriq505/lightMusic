//! Direct InnerTube player resolve: ask YouTube for the stream URL
//! ourselves instead of spawning yt-dlp (a Python/PyInstaller process
//! that saturates one core for seconds on every uncached song change
//! and stutters games on a 2-core laptop).
//!
//! Client order follows yt-dlp 2026.12.12 research (2026-12-23):
//! without a JS runtime yt-dlp only uses its `visionos` client
//! (VISIONOS 1.02), which returns plain m4a URLs with no PO-token
//! requirement, while IOS/ANDROID_VR require a GVS PO token for
//! HTTPS and answer 403 selectively per IP (a home IP was rejected
//! live, the VM passed). So VISIONOS is tried first, then IOS,
//! then ANDROID_VR, then the CPU-capped yt-dlp fallback. Whether
//! VISIONOS downloads succeed from that home IP is NOT proven yet;
//! the live test decides.
//!
//! Proven from the build VM 2026-12-23 (no account cookie):
//! VISIONOS 1.02, ANDROID_VR 1.65.10 and IOS 20.10.4 return
//! playabilityStatus OK
//! with plain (non-cipher) audio/mp4 URLs when the request carries a
//! visitorData; without one they answer LOGIN_REQUIRED ("sign in to
//! confirm you're not a bot") from a datacenter IP. ANDROID_MUSIC
//! demands sign-in, WEB_REMIX returns cipher/UNPLAYABLE, and
//! TVHTML5_SIMPLY_EMBEDDED_PLAYER answers HTTP 403. Range GETs on the
//! returned URLs answer 206 with a generic User-Agent from the VM,
//! but live test 2026-12-23 showed the ANDROID_VR URL answering 403
//! from a home IP with that generic UA — so downloads retry with
//! the issuing client's own User-Agent and with range as a query
//! parameter, then try the other client, before yt-dlp. Media
//! Foundation refuses these URLs as a remote
//! source (live test 2026-12-23), so the song is downloaded into
//! the cache first and played from the local copy.
//!
//! No session cookie is sent: these are non-WEB_REMIX clients, the
//! cookie would mismatch, and playback does not need the account
//! (login is only for reading playlists). Any failure here falls
//! back to the embedded yt-dlp (net::resolve_stream_ytdlp).

use crate::quality::Quality;
use serde_json::{json, Value};

pub struct PlayerClient {
    pub name: &'static str,
    pub client_id: &'static str,
    pub version: &'static str,
    pub api_key: &'static str,
    pub user_agent: &'static str,
}

/// Tried in order; yt-dlp (single-process gate, ~20% CPU hard
/// cap) is the final fallback. VISIONOS first: it is the only
/// client yt-dlp 2026.12.12 uses without a JS runtime, its plain
/// m4a URLs carry no PO-token requirement, and VM checks show
/// ranges past 1 MiB answering 206. IOS next (URLs download in
/// full from the VM, but 403 from a home IP — GVS PO token
/// enforcement), ANDROID_VR last (URLs only serve the first
/// 1 MiB, every later range 403 in all variants).
pub const CLIENTS: &[PlayerClient] = &[
    PlayerClient {
        name: "VISIONOS",
        client_id: "101",
        version: "1.02",
        // yt-dlp sends no client-specific key for visionos; the
        // public web InnerTube key already shipped for WEB_REMIX
        // works (VM-verified 2026-12-23, as do the IOS/VR keys).
        api_key: crate::innertube::API_KEY,
        user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
    },
    PlayerClient {
        name: "IOS",
        client_id: "5",
        version: "21.26.4",
        api_key: "AIzaSyB-63vPrdThhKuerbB2N_l7Kwwcxj6yUAc",
        user_agent: "com.google.ios.youtube/21.26.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
    },
    PlayerClient {
        name: "ANDROID_VR",
        client_id: "28",
        version: "1.65.10",
        api_key: "AIzaSyA8eiZmM1FaDVjRy-df2KTyQ_vz_yYM39w",
        user_agent: "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
    },
];

/// A resolved direct stream, remembering which client issued the
/// URL so the download can present that client's User-Agent
/// (googlevideo sometimes 403s a mismatched/generic UA).
pub struct DirectStream {
    pub url: String,
    pub itag: i64,
    pub client: &'static PlayerClient,
}

/// Debug never prints the URL (it carries IP + signature).
impl std::fmt::Debug for DirectStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DirectStream {{ client: {}, itag: {}, url: <url> }}", self.client.name, self.itag)
    }
}

/// How one download attempt asks googlevideo for byte ranges.
/// Tried in order per client; if every variant of one client
/// fails, the next client is resolved and tried the same way,
/// then yt-dlp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadVariant {
    /// Client User-Agent + HTTP Range header.
    ClientUaRangeHeader,
    /// Client User-Agent + `&range=start-end` query parameter
    /// (mobile-client googlevideo URLs often require this form).
    ClientUaRangeParam,
    /// Client User-Agent + one plain full GET, no Range at all
    /// (what yt-dlp's downloader effectively does). Last resort
    /// per client: googlevideo may throttle it, but a throttled
    /// download still beats a 403 when range requests are being
    /// rejected selectively (live 2026-12-23: every range variant
    /// 403 from a home IP while yt-dlp's URL streamed fine).
    ClientUaFullGet,
}

impl DownloadVariant {
    pub fn label(self) -> &'static str {
        match self {
            DownloadVariant::ClientUaRangeHeader => "client-ua+range-header",
            DownloadVariant::ClientUaRangeParam => "client-ua+range-param",
            DownloadVariant::ClientUaFullGet => "client-ua+full-get",
        }
    }
}

pub const DOWNLOAD_VARIANTS: &[DownloadVariant] = &[
    DownloadVariant::ClientUaRangeHeader,
    DownloadVariant::ClientUaRangeParam,
    DownloadVariant::ClientUaFullGet,
];

/// Append a range query parameter to a googlevideo URL.
pub fn range_param_url(url: &str, start: u64, end: u64) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}range={start}-{end}")
}

pub fn player_url(client: &PlayerClient) -> String {
    format!(
        "https://www.youtube.com/youtubei/v1/player?prettyPrint=false&key={}",
        client.api_key
    )
}

pub fn player_body(client: &PlayerClient, video_id: &str, visitor_data: &str) -> Value {
    // Exactly yt-dlp's _extract_context: client fields + hl +
    // timeZone/utcOffsetMinutes. visitorData is NOT in the
    // context (yt-dlp sends it only as X-Goog-Visitor-Id header)
    // and there is no "gl". Live 2026-12-23: our old body
    // (visitorData+gl in context, vd reused from authenticated
    // WEB_REMIX search/browse) started getting googlevideo 403
    // on every client from a home IP while yt-dlp, same IP and
    // client, kept working.
    let _ = visitor_data;
    let mut c = json!({
        "clientName": client.name,
        "clientVersion": client.version,
        "userAgent": client.user_agent,
        "hl": "en",
        "timeZone": "UTC",
        "utcOffsetMinutes": 0,
    });
    match client.name {
        // Context fields exactly as yt-dlp's visionos client
        // (yt_dlp/extractor/youtube/_base.py INNERTUBE_CLIENTS).
        "VISIONOS" => {
            c["deviceMake"] = json!("Apple");
            c["deviceModel"] = json!("RealityDevice17,1");
            c["osName"] = json!("visionOS");
            c["osVersion"] = json!("26.5.23O471");
        }
        "ANDROID_VR" => {
            c["deviceMake"] = json!("Oculus");
            c["deviceModel"] = json!("Quest 3");
            c["androidSdkVersion"] = json!(32);
            c["osName"] = json!("Android");
            c["osVersion"] = json!("12L");
        }
        "IOS" => {
            c["deviceMake"] = json!("Apple");
            c["deviceModel"] = json!("iPhone16,2");
            c["osName"] = json!("iPhone");
            c["osVersion"] = json!("18.3.2.22D82");
        }
        _ => {}
    }
    json!({
        "context": { "client": c },
        "videoId": video_id,
        "playbackContext": {
            "contentPlaybackContext": { "html5Preference": "HTML5_PREF_WANTS" }
        },
        "contentCheckOk": true,
        "racyCheckOk": true,
    })
}

/// visitorData from the youtube.com homepage HTML (the same value a
/// fresh browser gets). Used when no InnerTube response has provided
/// one yet, or the stored one stops working.
pub fn extract_visitor_data_from_html(html: &str) -> Option<String> {
    let marker = "\"visitorData\":\"";
    let start = html.find(marker)? + marker.len();
    let rest = &html[start..];
    let end = rest.find('"')?;
    let vd = &rest[..end];
    if vd.is_empty() {
        None
    } else {
        Some(vd.to_string())
    }
}

/// Pick the m4a/AAC stream URL for `quality` from a player response.
/// Only plain URLs count (signatureCipher formats are rejected so the
/// caller falls back to yt-dlp), stereo only (itag 256/258 are
/// 6-channel surround), Media Foundation must be able to decode it.
pub fn parse_player_response(
    v: &Value,
    quality: Quality,
    client: &'static PlayerClient,
) -> Result<DirectStream, String> {
    let status = v
        .pointer("/playabilityStatus/status")
        .and_then(|s| s.as_str())
        .unwrap_or("");
    if status != "OK" {
        let reason = v
            .pointer("/playabilityStatus/reason")
            .and_then(|s| s.as_str())
            .unwrap_or("");
        return Err(format!("player status {status} {reason}").trim().to_string());
    }
    let formats = v
        .pointer("/streamingData/adaptiveFormats")
        .and_then(|f| f.as_array())
        .ok_or("player response has no adaptiveFormats")?;
    let mut candidates: Vec<(i64, i64, &str)> = formats
        .iter()
        .filter(|f| {
            f.get("mimeType")
                .and_then(|m| m.as_str())
                .map(|m| m.starts_with("audio/mp4"))
                .unwrap_or(false)
        })
        .filter(|f| {
            f.get("audioChannels")
                .and_then(|c| c.as_i64())
                .map(|c| c <= 2)
                .unwrap_or(true)
        })
        .filter_map(|f| {
            let url = f.get("url").and_then(|u| u.as_str())?;
            if !url.starts_with("http") {
                return None;
            }
            let bitrate = f.get("bitrate").and_then(|b| b.as_i64()).unwrap_or(0);
            let itag = f.get("itag").and_then(|b| b.as_i64()).unwrap_or(0);
            Some((bitrate, itag, url))
        })
        .collect();
    if candidates.is_empty() {
        return Err("player response has no plain m4a URL".into());
    }
    candidates.sort_by_key(|(bitrate, _, _)| *bitrate);
    let cap = match quality {
        Quality::Low => Some(96_000),
        Quality::Medium => Some(160_000),
        Quality::High => None,
    };
    let picked = match cap {
        // Best at or under the cap; if everything is above it, the
        // smallest available (mirrors the yt-dlp selector fallbacks).
        Some(cap) => candidates
            .iter()
            .rev()
            .find(|(bitrate, _, _)| *bitrate <= cap)
            .unwrap_or(&candidates[0]),
        None => candidates.last().unwrap(),
    };
    Ok(DirectStream {
        url: picked.2.to_string(),
        itag: picked.1,
        client,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(formats: Value) -> Value {
        json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": { "adaptiveFormats": formats }
        })
    }

    fn fmt(itag: i64, mime: &str, bitrate: i64, url: Option<&str>) -> Value {
        let mut f = json!({
            "itag": itag, "mimeType": mime, "bitrate": bitrate, "audioChannels": 2
        });
        match url {
            Some(u) => f["url"] = json!(u),
            None => f["signatureCipher"] = json!("s=abc&sp=sig&url=https://example.invalid"),
        }
        f
    }

    #[test]
    fn picks_itag_per_quality() {
        let v = fixture(json!([
            fmt(251, "audio/webm; codecs=\"opus\"", 144_000, Some("https://x/251")),
            fmt(140, "audio/mp4; codecs=\"mp4a.40.2\"", 131_000, Some("https://x/140")),
            fmt(139, "audio/mp4; codecs=\"mp4a.40.5\"", 50_000, Some("https://x/139")),
        ]));
        assert_eq!(parse_player_response(&v, Quality::Low, &CLIENTS[0]).unwrap().url, "https://x/139");
        assert_eq!(parse_player_response(&v, Quality::Medium, &CLIENTS[0]).unwrap().url, "https://x/140");
        assert_eq!(parse_player_response(&v, Quality::High, &CLIENTS[0]).unwrap().url, "https://x/140");
    }

    #[test]
    fn high_skips_surround_and_low_falls_to_smallest() {
        let mut surround = fmt(258, "audio/mp4; codecs=\"mp4a.40.2\"", 390_000, Some("https://x/258"));
        surround["audioChannels"] = json!(6);
        let v = fixture(json!([
            surround,
            fmt(140, "audio/mp4; codecs=\"mp4a.40.2\"", 131_000, Some("https://x/140")),
        ]));
        assert_eq!(parse_player_response(&v, Quality::High, &CLIENTS[0]).unwrap().url, "https://x/140");
        // Nothing under the Low cap: smallest stereo m4a wins.
        assert_eq!(parse_player_response(&v, Quality::Low, &CLIENTS[0]).unwrap().url, "https://x/140");
    }

    #[test]
    fn cipher_only_and_error_status_are_rejected() {
        let cipher = fixture(json!([
            fmt(140, "audio/mp4; codecs=\"mp4a.40.2\"", 131_000, None)
        ]));
        assert!(parse_player_response(&cipher, Quality::High, &CLIENTS[0]).is_err());

        let login = json!({
            "playabilityStatus": { "status": "LOGIN_REQUIRED", "reason": "Please sign in" }
        });
        let err = parse_player_response(&login, Quality::High, &CLIENTS[0]).unwrap_err();
        assert!(err.contains("LOGIN_REQUIRED"), "{err}");
    }

    #[test]
    fn stream_remembers_client_and_itag() {
        let v = fixture(json!([
            fmt(140, "audio/mp4; codecs=\"mp4a.40.2\"", 131_000, Some("https://x/140")),
        ]));
        let s = parse_player_response(&v, Quality::High, &CLIENTS[0]).unwrap();
        assert_eq!(s.client.name, "VISIONOS");
        assert_eq!(s.itag, 140);
    }

    #[test]
    fn download_variant_order_and_range_param() {
        // Client UA first, range-as-query-parameter second; the
        // other client is tried only after both variants fail.
        assert_eq!(
            DOWNLOAD_VARIANTS,
            &[
                DownloadVariant::ClientUaRangeHeader,
                DownloadVariant::ClientUaRangeParam,
                DownloadVariant::ClientUaFullGet
            ]
        );
        assert_eq!(
            range_param_url("https://rr.example/videoplayback?a=1", 0, 99),
            "https://rr.example/videoplayback?a=1&range=0-99"
        );
        assert_eq!(
            range_param_url("https://rr.example/videoplayback", 5, 9),
            "https://rr.example/videoplayback?range=5-9"
        );
    }

    #[test]
    fn visitor_data_from_html() {
        let html = r#"{"responseContext":{"visitorData":"Cgtabc123"}}"#;
        assert_eq!(extract_visitor_data_from_html(html).unwrap(), "Cgtabc123");
        assert!(extract_visitor_data_from_html("<html></html>").is_none());
        assert!(extract_visitor_data_from_html(r#""visitorData":"""#).is_none());
    }

    #[test]
    fn client_order_visionos_first() {
        let names: Vec<&str> = CLIENTS.iter().map(|c| c.name).collect();
        assert_eq!(names, ["VISIONOS", "IOS", "ANDROID_VR"]);
        assert_eq!(CLIENTS[0].client_id, "101");
        assert_eq!(CLIENTS[0].version, "1.02");
    }

    #[test]
    fn visionos_body_matches_ytdlp_context() {
        let body = player_body(&CLIENTS[0], "dQw4w9WgXcQ", "VD123");
        let c = &body["context"]["client"];
        assert_eq!(c["clientName"], "VISIONOS");
        assert_eq!(c["clientVersion"], "1.02");
        assert_eq!(c["deviceMake"], "Apple");
        assert_eq!(c["deviceModel"], "RealityDevice17,1");
        assert_eq!(c["osName"], "visionOS");
        assert_eq!(c["osVersion"], "26.5.23O471");
        assert!(c["userAgent"].as_str().unwrap().contains("Safari/605.1.15"));
        assert!(c.get("visitorData").is_none(), "vd is header-only, like yt-dlp");
        assert!(c.get("gl").is_none());
        assert_eq!(c["timeZone"], "UTC");
        assert_eq!(c["utcOffsetMinutes"], 0);
        assert_eq!(body["contentCheckOk"], true);
        assert_eq!(body["racyCheckOk"], true);
    }

    #[test]
    fn body_carries_visitor_data_and_client() {
        let body = player_body(&CLIENTS[2], "dQw4w9WgXcQ", "VD123");
        assert_eq!(body["videoId"], "dQw4w9WgXcQ");
        assert_eq!(body["context"]["client"]["clientName"], "ANDROID_VR");
        assert!(body["context"]["client"].get("visitorData").is_none());
        assert_eq!(body["contentCheckOk"], true);
    }
}
