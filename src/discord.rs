//! Discord Rich Presence, pure parts: IPC framing, activity
//! payload building, and the update throttle/coalescer. The named
//! pipe plumbing lives in win::discord; this part is unit-tested
//! anywhere.
//!
//! Protocol (Discord desktop local IPC): frames are
//! opcode (u32 LE) + length (u32 LE) + JSON payload. Handshake is
//! opcode 0 with {"v":1,"client_id":"..."}; commands are opcode 1,
//! e.g. SET_ACTIVITY with args {pid, activity}. Discord answers
//! with dispatch frames (READY, PING opcode 3 -> reply PONG 4).
//!
//! The activity uses type 2 (Listening), so the profile reads
//! "Listening to lightMusic" with the song as details. Album art:
//! Discord accepts an external image URL directly in
//! assets.large_image (it proxies it as mp:external/... itself),
//! so the server thumbnail URL is passed as-is; no asset upload
//! to the Discord app is needed for song covers.

use serde_json::{json, Value};

/// Discord Application ID for "lightMusic" (the name shown in
/// "Listening to lightMusic" comes from that Discord app, created
/// 2026-12-23 on Ariq's account). Public identifier, not a secret:
/// Rich Presence IPC needs no token or client secret.
pub const DISCORD_CLIENT_ID: &str = "1585238912559878238";

pub const OP_HANDSHAKE: u32 = 0;
pub const OP_FRAME: u32 = 1;
pub const OP_CLOSE: u32 = 2;
pub const OP_PING: u32 = 3;
pub const OP_PONG: u32 = 4;

/// Discord rate-limits presence updates; sending more often than
/// about once per 15 s gets updates dropped. Rapid changes are
/// coalesced: only the latest one is sent when the window opens.
pub const MIN_UPDATE_INTERVAL_MS: u64 = 15_000;

/// Discord field limits (characters).
const MAX_TEXT_CHARS: usize = 128;
const MAX_IMAGE_CHARS: usize = 256;

/// What the UI wants on the profile right now.
#[derive(Clone, Debug, PartialEq)]
pub struct Presence {
    pub title: String,
    pub artist: String,
    pub video_id: String,
    pub thumbnail_url: Option<String>,
    /// Playback position when this snapshot was taken (seconds).
    pub position_secs: f64,
    /// Song length in seconds; 0 = unknown.
    pub duration_secs: f64,
    pub playing: bool,
    /// Unix epoch seconds when the snapshot was taken. Timestamps
    /// are computed from this, so a throttled/coalesced send a few
    /// seconds later still shows the correct progress.
    pub taken_at_epoch: i64,
}

/// One IPC frame: opcode + length, both little-endian u32, then
/// the JSON payload bytes.
pub fn encode_frame(opcode: u32, payload: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&opcode.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload.as_bytes());
    out
}

/// Incremental frame decoder: pipe reads can split or join frames
/// arbitrarily.
#[derive(Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Next complete frame as (opcode, JSON payload), if buffered.
    pub fn next_frame(&mut self) -> Option<(u32, String)> {
        if self.buf.len() < 8 {
            return None;
        }
        let opcode = u32::from_le_bytes(self.buf[0..4].try_into().ok()?);
        let len = u32::from_le_bytes(self.buf[4..8].try_into().ok()?) as usize;
        // A sane Discord frame is far below this; anything bigger
        // means the stream is desynced, drop the buffer.
        if len > 1024 * 1024 {
            self.buf.clear();
            return None;
        }
        if self.buf.len() < 8 + len {
            return None;
        }
        let payload = String::from_utf8_lossy(&self.buf[8..8 + len]).into_owned();
        self.buf.drain(..8 + len);
        Some((opcode, payload))
    }
}

pub fn handshake_payload(client_id: &str) -> String {
    json!({ "v": 1, "client_id": client_id }).to_string()
}

/// SET_ACTIVITY command. `activity: None` clears the presence.
pub fn set_activity_payload(pid: u32, activity: Option<Value>, nonce: &str) -> String {
    json!({
        "cmd": "SET_ACTIVITY",
        "args": { "pid": pid, "activity": activity },
        "nonce": nonce,
    })
    .to_string()
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

/// Discord wants details/state between 2 and 128 characters.
fn presence_text(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let mut out = truncate_chars(t, MAX_TEXT_CHARS);
    if out.chars().count() < 2 {
        out.push(' ');
    }
    Some(out)
}

/// Build the activity object for one presence snapshot.
pub fn activity_json(p: &Presence) -> Value {
    let mut activity = json!({ "type": 2 }); // Listening
    if let Some(details) = presence_text(&p.title) {
        activity["details"] = json!(details);
    }
    let state_raw = if p.playing {
        p.artist.clone()
    } else if p.artist.trim().is_empty() {
        "Paused".to_string()
    } else {
        format!("{} (paused)", p.artist.trim())
    };
    if let Some(state) = presence_text(&state_raw) {
        activity["state"] = json!(state);
    }
    if p.playing {
        // Absolute start/end: Discord renders the progress bar
        // itself, so no periodic updates are needed. Paused gets
        // no timestamps, so nothing appears to keep playing.
        let pos = p.position_secs.max(0.0);
        let start = p.taken_at_epoch - pos as i64;
        let mut ts = json!({ "start": start });
        if p.duration_secs > pos {
            ts["end"] = json!(start + p.duration_secs as i64);
        }
        activity["timestamps"] = ts;
    }
    if let Some(url) = &p.thumbnail_url {
        // External URL as-is (Discord proxies it); overlong URLs
        // are dropped rather than rejected by Discord wholesale.
        if (url.starts_with("https://") || url.starts_with("http://"))
            && url.chars().count() <= MAX_IMAGE_CHARS
        {
            let mut assets = json!({ "large_image": url });
            if let Some(text) = presence_text(&p.title) {
                assets["large_text"] = json!(text);
            }
            activity["assets"] = assets;
        }
    }
    if !p.video_id.is_empty() {
        activity["buttons"] = json!([{
            "label": "Listen on YouTube Music",
            "url": format!("https://music.youtube.com/watch?v={}", p.video_id),
        }]);
    }
    activity
}

/// "3:46" / "1:02:03" duration text from InnerTube -> seconds.
/// 0 when unparseable.
pub fn parse_duration_secs(text: &str) -> f64 {
    let mut total = 0f64;
    let mut parts = 0;
    for part in text.trim().split(':') {
        match part.parse::<f64>() {
            Ok(v) if v >= 0.0 => {
                total = total * 60.0 + v;
                parts += 1;
            }
            _ => return 0.0,
        }
    }
    if parts == 0 {
        0.0
    } else {
        total
    }
}

/// Throttle + coalesce presence payloads: at most one send per
/// MIN_UPDATE_INTERVAL_MS, rapid changes collapse to the latest,
/// identical payloads are never resent. Clearing the presence
/// (stop/quit/disable) may bypass the window via `offer_priority`
/// so the profile does not keep showing a stopped song.
#[derive(Default)]
pub struct Coalescer {
    last_sent_ms: Option<u64>,
    last_sent_payload: Option<String>,
    pending: Option<String>,
}

impl Coalescer {
    pub fn new() -> Coalescer {
        Coalescer::default()
    }

    fn window_open(&self, now_ms: u64) -> bool {
        match self.last_sent_ms {
            None => true,
            Some(at) => now_ms.saturating_sub(at) >= MIN_UPDATE_INTERVAL_MS,
        }
    }

    fn send(&mut self, now_ms: u64, payload: String) -> Option<String> {
        self.last_sent_ms = Some(now_ms);
        self.last_sent_payload = Some(payload.clone());
        self.pending = None;
        Some(payload)
    }

    /// Offer a new payload; returns it when it may be sent now.
    pub fn offer(&mut self, now_ms: u64, payload: String) -> Option<String> {
        if self.last_sent_payload.as_deref() == Some(payload.as_str()) {
            self.pending = None;
            return None;
        }
        if self.window_open(now_ms) {
            self.send(now_ms, payload)
        } else {
            self.pending = Some(payload);
            None
        }
    }

    /// Offer a payload that must go out now (clear on stop/quit).
    pub fn offer_priority(&mut self, now_ms: u64, payload: String) -> Option<String> {
        if self.last_sent_payload.as_deref() == Some(payload.as_str()) {
            self.pending = None;
            return None;
        }
        self.send(now_ms, payload)
    }

    /// Send the coalesced payload once the window opens.
    pub fn poll(&mut self, now_ms: u64) -> Option<String> {
        if self.pending.is_some() && self.window_open(now_ms) {
            let payload = self.pending.take().unwrap();
            if self.last_sent_payload.as_deref() == Some(payload.as_str()) {
                return None;
            }
            return self.send(now_ms, payload);
        }
        None
    }

    /// Forget send history (after reconnect: Discord lost the
    /// presence when the pipe dropped, so resend is required).
    pub fn reset(&mut self) {
        self.last_sent_ms = None;
        self.last_sent_payload = None;
        self.pending = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn presence() -> Presence {
        Presence {
            title: "Joyride".into(),
            artist: "Oliver Tree".into(),
            video_id: "abc123".into(),
            thumbnail_url: Some("https://i.ytimg.com/vi/abc123/hqdefault.jpg".into()),
            position_secs: 30.0,
            duration_secs: 226.0,
            playing: true,
            taken_at_epoch: 1_000_000,
        }
    }

    #[test]
    fn frame_roundtrip_split_and_joined() {
        let a = encode_frame(OP_HANDSHAKE, &handshake_payload("123"));
        let b = encode_frame(OP_FRAME, "{\"cmd\":\"SET_ACTIVITY\"}");
        // Header layout: opcode + length, little-endian.
        assert_eq!(&a[0..4], &0u32.to_le_bytes());
        assert_eq!(
            u32::from_le_bytes(a[4..8].try_into().unwrap()) as usize,
            a.len() - 8
        );
        let mut dec = FrameDecoder::default();
        // Feed byte by byte: nothing until the frame completes.
        for (i, byte) in a.iter().enumerate() {
            dec.push(&[*byte]);
            let got = dec.next_frame();
            if i + 1 < a.len() {
                assert!(got.is_none());
            } else {
                let (op, payload) = got.unwrap();
                assert_eq!(op, OP_HANDSHAKE);
                let v: Value = serde_json::from_str(&payload).unwrap();
                assert_eq!(v["v"], 1);
                assert_eq!(v["client_id"], "123");
            }
        }
        // Two frames in one read come out one by one.
        let mut both = b.clone();
        both.extend_from_slice(&b);
        dec.push(&both);
        assert_eq!(dec.next_frame().unwrap().0, OP_FRAME);
        assert_eq!(dec.next_frame().unwrap().0, OP_FRAME);
        assert!(dec.next_frame().is_none());
    }

    #[test]
    fn activity_playing_has_timestamps_art_and_button() {
        let a = activity_json(&presence());
        assert_eq!(a["type"], 2); // Listening
        assert_eq!(a["details"], "Joyride");
        assert_eq!(a["state"], "Oliver Tree");
        // start = taken_at - position, end = start + duration.
        assert_eq!(a["timestamps"]["start"], 1_000_000 - 30);
        assert_eq!(a["timestamps"]["end"], 1_000_000 - 30 + 226);
        assert_eq!(
            a["assets"]["large_image"],
            "https://i.ytimg.com/vi/abc123/hqdefault.jpg"
        );
        assert_eq!(a["assets"]["large_text"], "Joyride");
        assert_eq!(a["buttons"][0]["label"], "Listen on YouTube Music");
        assert_eq!(
            a["buttons"][0]["url"],
            "https://music.youtube.com/watch?v=abc123"
        );
    }

    #[test]
    fn activity_paused_has_no_timestamps() {
        let mut p = presence();
        p.playing = false;
        let a = activity_json(&p);
        assert!(a.get("timestamps").is_none());
        assert_eq!(a["state"], "Oliver Tree (paused)");
        p.artist = String::new();
        assert_eq!(activity_json(&p)["state"], "Paused");
    }

    #[test]
    fn activity_guards_long_and_missing_fields() {
        let mut p = presence();
        p.title = "x".repeat(300);
        p.thumbnail_url = Some(format!("https://example.com/{}.jpg", "y".repeat(300)));
        let a = activity_json(&p);
        assert_eq!(a["details"].as_str().unwrap().chars().count(), 128);
        // Overlong image URL dropped, not truncated into a 404.
        assert!(a.get("assets").is_none());
        p.thumbnail_url = None;
        p.video_id = String::new();
        p.duration_secs = 0.0;
        let a = activity_json(&p);
        assert!(a.get("assets").is_none());
        assert!(a.get("buttons").is_none());
        // Unknown duration: start only, Discord counts up.
        assert!(a["timestamps"].get("end").is_none());
    }

    #[test]
    fn set_activity_payload_shape_and_clear() {
        let v: Value =
            serde_json::from_str(&set_activity_payload(4242, Some(activity_json(&presence())), "n1"))
                .unwrap();
        assert_eq!(v["cmd"], "SET_ACTIVITY");
        assert_eq!(v["args"]["pid"], 4242);
        assert_eq!(v["args"]["activity"]["details"], "Joyride");
        assert_eq!(v["nonce"], "n1");
        let v: Value = serde_json::from_str(&set_activity_payload(4242, None, "n2")).unwrap();
        assert!(v["args"]["activity"].is_null());
    }

    #[test]
    fn duration_text_parsing() {
        assert_eq!(parse_duration_secs("3:46"), 226.0);
        assert_eq!(parse_duration_secs("1:02:03"), 3723.0);
        assert_eq!(parse_duration_secs("0:45"), 45.0);
        assert_eq!(parse_duration_secs(""), 0.0);
        assert_eq!(parse_duration_secs("abc"), 0.0);
    }

    #[test]
    fn coalescer_throttles_and_keeps_latest() {
        let mut c = Coalescer::new();
        // First send goes immediately.
        assert_eq!(c.offer(0, "a".into()).as_deref(), Some("a"));
        // Rapid changes inside the window collapse to the latest.
        assert!(c.offer(1_000, "b".into()).is_none());
        assert!(c.offer(2_000, "c".into()).is_none());
        assert!(c.poll(14_999).is_none());
        assert_eq!(c.poll(15_000).as_deref(), Some("c"));
        // Identical payload is never resent.
        assert!(c.offer(60_000, "c".into()).is_none());
        assert!(c.poll(90_000).is_none());
        // After the window, a new payload sends at once.
        assert_eq!(c.offer(90_000, "d".into()).as_deref(), Some("d"));
    }

    #[test]
    fn coalescer_priority_clear_and_reset() {
        let mut c = Coalescer::new();
        assert_eq!(c.offer(0, "song".into()).as_deref(), Some("song"));
        // Clear bypasses the throttle window.
        assert_eq!(c.offer_priority(1_000, "clear".into()).as_deref(), Some("clear"));
        // But a duplicate clear is still deduped.
        assert!(c.offer_priority(2_000, "clear".into()).is_none());
        // After reconnect, history is forgotten: resend allowed.
        c.reset();
        assert_eq!(c.offer(3_000, "clear".into()).as_deref(), Some("clear"));
    }
}
