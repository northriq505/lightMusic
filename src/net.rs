//! Blocking HTTP (ureq+rustls) + yt-dlp sidecar. Always called from
//! background threads, never the UI thread.

use crate::innertube;
use crate::model::{ListItem, Session};
use serde_json::Value;
use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(20))
        .timeout_write(Duration::from_secs(10))
        .build()
}

/// Strip URLs from a message before it reaches the log/status.
/// googlevideo URLs carry the user's IP and a signature; InnerTube
/// URLs carry an API key. Neither belongs in startup.log.
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let idx = [rest.find("https://"), rest.find("http://")]
            .into_iter()
            .flatten()
            .min();
        let Some(idx) = idx else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..idx]);
        out.push_str("<url>");
        let tail = &rest[idx..];
        let end = tail
            .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out
}

/// ureq error as a short label with no URL in it (ureq's Display
/// embeds the full request URL, signature and all).
fn ureq_label(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, _) => format!("HTTP {code}"),
        ureq::Error::Transport(t) => format!("transport {:?}", t.kind()),
    }
}

/// Last visitorData seen in any InnerTube response, reused in later
/// contexts exactly like SimpMusic (YouTube.visitorData). Not a
/// credential; never logged.
static VISITOR_DATA: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn visitor_data() -> Option<String> {
    VISITOR_DATA.lock().ok().and_then(|g| g.clone())
}

fn remember_visitor_data(v: &Value) {
    if let Some(vd) = innertube::extract_visitor_data(v) {
        if let Ok(mut g) = VISITOR_DATA.lock() {
            *g = Some(vd);
        }
    }
}

/// POST an InnerTube endpoint; returns (HTTP status, JSON body).
/// Non-2xx is an error carrying the status (and Google's message when
/// present) so the UI/log can say "HTTP 400" instead of failing mute.
fn post_innertube(
    endpoint: &str,
    body: &Value,
    session: Option<&Session>,
) -> Result<(u16, Value), String> {
    let mut req = agent().post(&innertube::endpoint_url(endpoint));
    for (k, v) in innertube::headers(session, epoch_secs()) {
        req = req.set(&k, &v);
    }
    match req.send_json(body.clone()) {
        Ok(resp) => {
            let status = resp.status();
            let v = resp
                .into_json::<Value>()
                .map_err(|e| format!("{endpoint}: HTTP {status}, response is not JSON ({e})"))?;
            remember_visitor_data(&v);
            Ok((status, v))
        }
        Err(ureq::Error::Status(code, resp)) => {
            let msg = resp
                .into_json::<Value>()
                .ok()
                .and_then(|v| {
                    v.pointer("/error/message")
                        .and_then(|m| m.as_str())
                        .map(|s| s.chars().take(120).collect::<String>())
                })
                .unwrap_or_default();
            Err(if msg.is_empty() {
                format!("{endpoint}: HTTP {code}")
            } else {
                format!("{endpoint}: HTTP {code} ({msg})")
            })
        }
        Err(e) => Err(format!("{endpoint}: {}", ureq_label(&e))),
    }
}

pub fn search(query: &str, session: Option<&Session>) -> Result<Vec<crate::model::Song>, String> {
    let (_status, v) = post_innertube(
        "search",
        &innertube::search_body(query, visitor_data().as_deref()),
        session,
    )?;
    Ok(innertube::parse_songs(&v))
}

/// Browse a page and follow continuations (bounded), returning all items.
pub fn browse(
    browse_id: &str,
    params: Option<&str>,
    session: Option<&Session>,
) -> Result<Vec<ListItem>, String> {
    let mut items: Vec<ListItem> = Vec::new();
    let mut continuation: Option<String> = None;
    // Playlist pages (VL… incl. VLLM Liked Songs) parse strictly from
    // the playlist shelf and follow only its continuation; a generic
    // walk/first-token search leaks recommendation-shelf songs in
    // behind the playlist. Library/mixed pages keep the generic walk.
    let is_playlist = browse_id.starts_with("VL");
    for _page in 0..6 {
        let body = innertube::browse_body(
            browse_id,
            params,
            continuation.as_deref(),
            visitor_data().as_deref(),
        );
        let (_status, v) = post_innertube("browse", &body, session)?;
        // Continuation pages append behind, exact server order.
        let page_items = if is_playlist {
            innertube::parse_playlist_items(&v)
        } else {
            innertube::parse_items(&v)
        };
        innertube::append_items(&mut items, page_items);
        let next = if is_playlist {
            innertube::find_playlist_continuation(&v)
        } else {
            innertube::find_continuation(&v)
        };
        match next {
            Some(tok) if Some(&tok) != continuation.as_ref() => continuation = Some(tok),
            _ => break,
        }
        if items.len() >= 1000 {
            break;
        }
    }
    Ok(items)
}

// ---------------------------------------------------------------- yt-dlp

/// Embedded official yt-dlp 2026.12.12 (Unlicense / public domain),
/// SHA256 4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6.
/// Users only need lightMusic.exe; the embedded copy is extracted once
/// to %APPDATA%\lightMusic\bin\yt-dlp.exe.
#[cfg(windows)]
static EMBEDDED_YTDLP: &[u8] = include_bytes!("../assets/yt-dlp.exe");
#[cfg(not(windows))]
static EMBEDDED_YTDLP: &[u8] = &[];

fn sha1_hex(data: &[u8]) -> String {
    use sha1::{Digest, Sha1};
    Sha1::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Resolve the yt-dlp to run, once per process:
/// 1. yt-dlp.exe beside lightMusic.exe (manual override / update),
/// 2. the embedded copy extracted to %APPDATA%\lightMusic\bin\.
pub fn ensure_ytdlp() -> Result<PathBuf, String> {
    static RESOLVED: std::sync::OnceLock<Result<PathBuf, String>> = std::sync::OnceLock::new();
    RESOLVED
        .get_or_init(|| {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    let p = dir.join("yt-dlp.exe");
                    if p.is_file() {
                        return Ok(p);
                    }
                }
            }
            extract_embedded_ytdlp()
        })
        .clone()
}

fn extract_embedded_ytdlp() -> Result<PathBuf, String> {
    if EMBEDDED_YTDLP.is_empty() {
        return Err("embedded yt-dlp is not available on this platform".into());
    }
    let appdata = std::env::var_os("APPDATA")
        .ok_or("APPDATA not found; cannot extract embedded yt-dlp")?;
    let bin = PathBuf::from(appdata).join("lightMusic").join("bin");
    let dest = bin.join("yt-dlp.exe");
    let up_to_date = dest.is_file()
        && std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0)
            == EMBEDDED_YTDLP.len() as u64
        && std::fs::read(&dest)
            .map(|data| sha1_hex(&data) == sha1_hex(EMBEDDED_YTDLP))
            .unwrap_or(false);
    if up_to_date {
        return Ok(dest);
    }
    std::fs::create_dir_all(&bin)
        .map_err(|e| format!("failed to create {}: {e}", bin.display()))?;
    let part = bin.join("yt-dlp.exe.part");
    std::fs::write(&part, EMBEDDED_YTDLP)
        .map_err(|e| format!("failed to extract embedded yt-dlp: {e}"))?;
    match std::fs::rename(&part, &dest) {
        Ok(()) => Ok(dest),
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            if dest.is_file() {
                // Existing copy is running/locked; use it as-is.
                Ok(dest)
            } else {
                Err(format!("failed to extract embedded yt-dlp: {e}"))
            }
        }
    }
}

/// visitorData for the direct player path ONLY, fetched fresh
/// from the youtube.com homepage like yt-dlp gets it from the
/// watch page each run. Deliberately separate from VISITOR_DATA
/// (which comes from authenticated WEB_REMIX search/browse):
/// live 2026-12-23 the reused WEB_REMIX vd worked for hours,
/// then googlevideo 403'd every direct client from that home
/// IP while yt-dlp (fresh vd per run) kept working. Cached
/// 30 minutes so a playlist does not refetch the homepage per
/// song; a download 403 forces one fresh-vd retry.
static PLAYER_VD: std::sync::Mutex<Option<(String, i64)>> = std::sync::Mutex::new(None);
const PLAYER_VD_TTL_SECS: i64 = 30 * 60;

fn player_vd_fresh(fetched_at: i64, now: i64) -> bool {
    now - fetched_at < PLAYER_VD_TTL_SECS
}

fn player_visitor_data(force_fresh: bool) -> Result<String, String> {
    if !force_fresh {
        if let Ok(g) = PLAYER_VD.lock() {
            if let Some((vd, at)) = &*g {
                if player_vd_fresh(*at, epoch_secs()) {
                    return Ok(vd.clone());
                }
            }
        }
    }
    let vd = fetch_visitor_data()?;
    if let Ok(mut g) = PLAYER_VD.lock() {
        *g = Some((vd.clone(), epoch_secs()));
    }
    Ok(vd)
}

fn resolve_direct_client(
    client: &'static crate::player::PlayerClient,
    video_id: &str,
    quality: crate::quality::Quality,
    visitor_data: &str,
) -> Result<crate::player::DirectStream, String> {
    player_request(client, video_id, visitor_data, quality)
}

fn player_request(
    client: &'static crate::player::PlayerClient,
    video_id: &str,
    visitor_data: &str,
    quality: crate::quality::Quality,
) -> Result<crate::player::DirectStream, String> {
    let body = crate::player::player_body(client, video_id, visitor_data);
    let resp = agent()
        .post(&crate::player::player_url(client))
        .set("Content-Type", "application/json")
        .set("User-Agent", client.user_agent)
        .set("X-YouTube-Client-Name", client.client_id)
        .set("X-YouTube-Client-Version", client.version)
        .set("X-Goog-Visitor-Id", visitor_data)
        .set("Origin", "https://www.youtube.com")
        .send_json(body)
        .map_err(|e| format!("{} player: {}", client.name, ureq_label(&e)))?;
    let v = resp
        .into_json::<Value>()
        .map_err(|e| format!("{} player: response is not JSON ({})", client.name, sanitize(&e.to_string())))?;
    crate::player::parse_player_response(&v, quality, client)
        .map_err(|e| format!("{} {e}", client.name))
}

fn fetch_visitor_data() -> Result<String, String> {
    let resp = agent()
        .get("https://www.youtube.com/")
        .set("User-Agent", innertube::USER_AGENT)
        .call()
        .map_err(|e| format!("visitorData fetch: {}", ureq_label(&e)))?;
    let mut html = String::new();
    resp.into_reader()
        .take(3 * 1024 * 1024)
        .read_to_string(&mut html)
        .map_err(|e| format!("visitorData read: {}", sanitize(&e.to_string())))?;
    let vd = crate::player::extract_visitor_data_from_html(&html)
        .ok_or("visitorData not found on homepage")?;
    Ok(vd)
}

/// Global gate: at most ONE yt-dlp process in the whole app at any
/// time. Live lesson 2026-12-23: play + retry + skipped songs each
/// spawned their own yt-dlp (5 processes, 56% CPU, 282 MB) — worse
/// than the stutter it was meant to fix. Prefetch never uses
/// yt-dlp at all (direct path only, silent on failure).
static YTDLP_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Hard CPU cap for the yt-dlp fallback process, as a percent of
/// TOTAL system CPU capacity (all cores). Live lesson 2026-12-23:
/// below-normal priority does not cap usage — one yt-dlp still
/// burned a full core (~50-70% total on the 2-core Celeron N4500)
/// and stuttered a foreground game whenever the direct path was
/// rejected (403 from the user's home IP) and the fallback ran.
/// A Windows Job Object CPU rate hard cap is the interim brake
/// until the direct path works everywhere; the trade-off is a
/// slower resolve while the cap bites.
const YTDLP_CPU_CAP_PERCENT: u32 = 20;

/// Job Object CpuRate units: hundredths of a percent of total
/// system CPU capacity, valid range 1..=10000.
fn cpu_rate_for_percent(percent: u32) -> u32 {
    (percent.clamp(1, 100)) * 100
}

/// Owns a Job Object handle; closing it after the child exits is
/// fine (the job has no kill-on-close limit set).
#[cfg(windows)]
struct JobGuard(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for JobGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// Put the just-spawned yt-dlp into a Job Object with a CPU rate
/// hard cap. Assigned immediately after spawn (std::process does
/// not expose the main thread handle a CREATE_SUSPENDED resume
/// would need; the tiny race only covers PyInstaller startup).
/// Any failure is logged and yt-dlp simply runs uncapped, exactly
/// as before — the cap must never break playback.
#[cfg(windows)]
fn cap_ytdlp_cpu(child: &std::process::Child, log: &dyn Fn(&str)) -> Option<JobGuard> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectCpuRateControlInformation,
        SetInformationJobObject, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION,
        JOB_OBJECT_CPU_RATE_CONTROL_ENABLE, JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
    };
    let job = match unsafe { CreateJobObjectW(None, windows::core::PCWSTR::null()) } {
        Ok(job) => JobGuard(job),
        Err(e) => {
            log(&format!(
                "yt-dlp cpu cap unavailable (CreateJobObjectW: {e}), running uncapped"
            ));
            return None;
        }
    };
    let mut info = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION::default();
    info.ControlFlags =
        JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP;
    info.Anonymous.CpuRate = cpu_rate_for_percent(YTDLP_CPU_CAP_PERCENT);
    let set = unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectCpuRateControlInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
        )
    };
    if let Err(e) = set {
        log(&format!(
            "yt-dlp cpu cap unavailable (SetInformationJobObject: {e}), running uncapped"
        ));
        return None;
    }
    let process = HANDLE(child.as_raw_handle() as *mut core::ffi::c_void);
    match unsafe { AssignProcessToJobObject(job.0, process) } {
        Ok(()) => {
            log(&format!(
                "yt-dlp cpu cap {YTDLP_CPU_CAP_PERCENT}% of total CPU (job object hard cap)"
            ));
            Some(job)
        }
        Err(e) => {
            log(&format!(
                "yt-dlp cpu cap unavailable (AssignProcessToJobObject: {e}), running uncapped"
            ));
            None
        }
    }
}

/// Resolve a direct m4a/AAC stream URL via the yt-dlp sidecar
/// (fallback path; its URL may be streamed remotely by Media
/// Foundation, as in earlier builds). Waits for the global gate;
/// `still_wanted` is polled while waiting so a song the user has
/// already skipped never spawns a process. The process exits as
/// soon as it prints the URL; nothing stays resident.
pub fn resolve_stream_ytdlp(
    video_id: &str,
    quality: crate::quality::Quality,
    still_wanted: &dyn Fn() -> bool,
    log: &dyn Fn(&str),
) -> Result<String, String> {
    let _gate = loop {
        match YTDLP_GATE.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                if !still_wanted() {
                    return Err("superseded by a newer song".into());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    if !still_wanted() {
        return Err("superseded by a newer song".into());
    }
    let url = format!("https://music.youtube.com/watch?v={video_id}");
    let mut cmd = std::process::Command::new(ensure_ytdlp()?);
    cmd.args([
        "--no-playlist",
        "--no-warnings",
        "-f",
        quality.format_selector(),
        "-g",
        &url,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // yt-dlp (Python/PyInstaller) burns CPU for a few seconds;
        // below-normal priority keeps it from stuttering a game or
        // other foreground app on a 2-core laptop.
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("yt-dlp could not be run ({e})."))?;
    // Hard-cap yt-dlp at ~20% of total CPU via a Job Object; the
    // guard keeps the job alive until the child has exited.
    #[cfg(windows)]
    let _job = cap_ytdlp_cpu(&child, log);
    #[cfg(not(windows))]
    let _ = log;
    let mut out = String::new();
    if let Some(mut so) = child.stdout.take() {
        let _ = so.read_to_string(&mut out);
    }
    let mut err = String::new();
    if let Some(mut se) = child.stderr.take() {
        let _ = se.read_to_string(&mut err);
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let stream = out.lines().next().unwrap_or("").trim().to_string();
    if !status.success() || !stream.starts_with("http") {
        let tail: String = err.chars().rev().take(300).collect::<String>().chars().rev().collect();
        return Err(format!("yt-dlp failed to get the stream. {}", sanitize(tail.trim())));
    }
    Ok(stream)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RangeMode {
    Header,
    Param,
    Full,
}

/// Download `url` in 1 MiB range chunks with the given
/// User-Agent. googlevideo throttles plain full-file GETs from
/// some clients; sequential range requests keep it fast.
/// Errors carry a status code only, never the URL.
fn download_chunks(
    url: &str,
    user_agent: &str,
    mode: RangeMode,
    max_bytes: u64,
    writer: &mut impl std::io::Write,
) -> Result<u64, String> {
    const CHUNK: u64 = 1024 * 1024;
    let mut offset: u64 = 0;
    loop {
        if offset > max_bytes {
            return Err("cache download exceeds the limit".into());
        }
        let end = offset + CHUNK - 1;
        let req_url;
        let mut req = match mode {
            RangeMode::Header => agent().get(url).set("Range", &format!("bytes={offset}-{end}")),
            RangeMode::Param => {
                req_url = crate::player::range_param_url(url, offset, end);
                agent().get(&req_url)
            }
            RangeMode::Full => agent().get(url),
        };
        req = req.set("User-Agent", user_agent);
        let resp = match req.call() {
            Ok(r) => r,
            // 416 after some bytes: we already have the whole file.
            Err(ureq::Error::Status(416, _)) if offset > 0 => break,
            Err(e) => return Err(format!("cache download: {}", ureq_label(&e))),
        };
        let status = resp.status();
        let content_length = resp
            .header("Content-Length")
            .and_then(|h| h.trim().parse::<u64>().ok());
        // Total size from Content-Range ("bytes a-b/total") if given.
        let total = resp
            .header("Content-Range")
            .and_then(|h| h.rsplit('/').next())
            .and_then(|t| t.trim().parse::<u64>().ok());
        if let Some(total) = total {
            if total > max_bytes {
                return Err("cache download exceeds the limit".into());
            }
        }
        if status == 200 && offset > 0 && mode == RangeMode::Header {
            // Server ignored Range mid-download; appending a fresh
            // full body would corrupt the file.
            return Err("cache download: range request ignored".into());
        }
        if status == 200 && offset > 0 && mode == RangeMode::Param
            && content_length.map(|l| l > CHUNK).unwrap_or(false)
        {
            // Range parameter ignored mid-download (full body again).
            return Err("cache download: range request ignored".into());
        }
        // A 200 whose body is bigger than one chunk on the first
        // request is the whole file in one response: take it all.
        let full_body = status == 200
            && offset == 0
            && (mode == RangeMode::Full
                || content_length.map(|l| l > CHUNK).unwrap_or(mode == RangeMode::Header));
        let take = if full_body {
            max_bytes + 1
        } else {
            CHUNK.min(max_bytes + 1 - offset.min(max_bytes + 1))
        };
        let mut reader = resp.into_reader().take(take);
        let written =
            std::io::copy(&mut reader, writer).map_err(|e| format!("cache write: {}", sanitize(&e.to_string())))?;
        offset += written;
        if full_body {
            break;
        }
        if let Some(total) = total {
            if offset >= total {
                break;
            }
        }
        if written < CHUNK {
            break; // short chunk (or zero) = EOF
        }
    }
    if offset > max_bytes {
        return Err("cache download exceeds the limit".into());
    }
    if offset < crate::cache::MIN_CACHE_BYTES {
        return Err("cache download too small".into());
    }
    Ok(offset)
}

/// Where a direct download lands; reset between variant attempts
/// so a failed attempt never leaves partial bytes behind.
enum Sink {
    File(Option<std::fs::File>, PathBuf),
    Bytes(Vec<u8>),
}

impl Sink {
    fn reset(&mut self) -> Result<(), String> {
        match self {
            Sink::File(handle, path) => {
                *handle = Some(
                    std::fs::File::create(path).map_err(|e| format!("cache file: {e}"))?,
                );
                Ok(())
            }
            Sink::Bytes(v) => {
                v.clear();
                Ok(())
            }
        }
    }
}

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Sink::File(Some(f), _) => f.write(buf),
            Sink::File(None, _) => Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "cache file not open",
            )),
            Sink::Bytes(v) => {
                v.extend_from_slice(buf);
                Ok(buf.len())
            }
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Sink::File(Some(f), _) => f.flush(),
            _ => Ok(()),
        }
    }
}

/// Direct path, end to end: for each client (VISIONOS, then
/// IOS, then ANDROID_VR) resolve a stream URL and try to
/// download the whole song,
/// first with the client's own User-Agent + Range header, then
/// with range as a query parameter. Only when every client and
/// variant fails does the caller fall back to yt-dlp.
///
/// Live lesson 2026-12-23: from a home IP the ANDROID_VR URL
/// answered 403 to a generic UA, and VM checks show ANDROID_VR
/// URLs only serve the first 1 MiB at all (later ranges 403 in
/// every variant) while IOS URLs download in full from the VM
/// but 403 from that home IP (GVS PO-token enforcement on
/// IOS/ANDROID_VR). VISIONOS — the only client yt-dlp uses
/// without a JS runtime, no PO-token requirement — goes first
/// now; UA/range variants per client. Each attempt is
/// logged as stem/client/itag/variant/status — never the URL.
/// Returns (bytes written, file extension).
fn download_direct_inner(
    video_id: &str,
    quality: crate::quality::Quality,
    max_bytes: u64,
    stem: &str,
    log: &dyn Fn(&str),
    sink: &mut Sink,
) -> Result<(u64, String), String> {
    let mut last_err = String::from("direct download not attempted");
    // Round 0 uses the cached player vd; if the first client
    // (VISIONOS) is 403'd on download, round 1 retries it once
    // with a brand-new vd before moving to IOS/ANDROID_VR —
    // a stale/"dirty" vd is the prime suspect when yt-dlp
    // (fresh vd every run) works from the same IP.
    for vd_round in 0..2 {
        let vd = match player_visitor_data(vd_round == 1) {
            Ok(vd) => vd,
            Err(e) => {
                last_err = e;
                break;
            }
        };
        for (idx, client) in crate::player::CLIENTS.iter().enumerate() {
            if vd_round == 1 && idx > 0 {
                break; // fresh-vd retry is VISIONOS only
            }
            let stream = match resolve_direct_client(client, video_id, quality, &vd) {
                Ok(s) => s,
                Err(e) => {
                    log(&format!("direct attempt {stem} client={} resolve -> {}", client.name, sanitize(&e)));
                    last_err = e;
                    continue;
                }
            };
            let mut client_403 = false;
            for variant in crate::player::DOWNLOAD_VARIANTS {
                sink.reset()?;
                let mode = match variant {
                    crate::player::DownloadVariant::ClientUaRangeHeader => RangeMode::Header,
                    crate::player::DownloadVariant::ClientUaRangeParam => RangeMode::Param,
                    crate::player::DownloadVariant::ClientUaFullGet => RangeMode::Full,
                };
                match download_chunks(&stream.url, client.user_agent, mode, max_bytes, sink) {
                    Ok(bytes) => {
                        log(&format!(
                            "direct attempt {stem} client={} itag={} variant={} -> ok {bytes} bytes",
                            client.name,
                            stream.itag,
                            variant.label()
                        ));
                        return Ok((bytes, crate::cache::ext_from_stream_url(&stream.url).to_string()));
                    }
                    Err(e) => {
                        if e.contains("403") {
                            client_403 = true;
                        }
                        log(&format!(
                            "direct attempt {stem} client={} itag={} variant={} -> {}",
                            client.name,
                            stream.itag,
                            variant.label(),
                            sanitize(&e)
                        ));
                        last_err = e;
                    }
                }
            }
            if vd_round == 0 && idx == 0 && client_403 {
                log(&format!("direct attempt {stem} client={} 403 -> retry once with fresh visitorData", client.name));
                break; // go to vd_round 1 (VISIONOS, fresh vd), then IOS/VR never tried with old vd... see below
            }
        }
        if vd_round == 0 && !last_err.contains("403") {
            break;
        }
        if vd_round == 1 {
            // Fresh-vd VISIONOS also failed: fall through to the
            // remaining clients with the fresh vd.
            for client in &crate::player::CLIENTS[1..] {
                let stream = match resolve_direct_client(client, video_id, quality, &vd) {
                    Ok(s) => s,
                    Err(e) => {
                        log(&format!("direct attempt {stem} client={} resolve -> {}", client.name, sanitize(&e)));
                        last_err = e;
                        continue;
                    }
                };
                for variant in crate::player::DOWNLOAD_VARIANTS {
                    sink.reset()?;
                    let mode = match variant {
                        crate::player::DownloadVariant::ClientUaRangeHeader => RangeMode::Header,
                        crate::player::DownloadVariant::ClientUaRangeParam => RangeMode::Param,
                        crate::player::DownloadVariant::ClientUaFullGet => RangeMode::Full,
                    };
                    match download_chunks(&stream.url, client.user_agent, mode, max_bytes, sink) {
                        Ok(bytes) => {
                            log(&format!(
                                "direct attempt {stem} client={} itag={} variant={} -> ok {bytes} bytes",
                                client.name, stream.itag, variant.label()
                            ));
                            return Ok((bytes, crate::cache::ext_from_stream_url(&stream.url).to_string()));
                        }
                        Err(e) => {
                            log(&format!(
                                "direct attempt {stem} client={} itag={} variant={} -> {}",
                                client.name, stream.itag, variant.label(), sanitize(&e)
                            ));
                            last_err = e;
                        }
                    }
                }
            }
        }
    }
    Err(format!("direct download failed ({})", sanitize(&last_err)))
}

/// Direct-download a song to a `.part` file for the Storage
/// cache. Caller renames atomically on success and deletes the
/// part file on any failure. Background threads only.
pub fn download_direct_to_file(
    video_id: &str,
    quality: crate::quality::Quality,
    part_path: &std::path::Path,
    max_bytes: u64,
    stem: &str,
    log: &dyn Fn(&str),
) -> Result<(u64, String), String> {
    let mut sink = Sink::File(None, part_path.to_path_buf());
    download_direct_inner(video_id, quality, max_bytes, stem, log, &mut sink)
}

/// Direct-download a song into memory for the RAM cache.
/// Returns (bytes, file extension).
pub fn download_direct_bytes(
    video_id: &str,
    quality: crate::quality::Quality,
    max_bytes: u64,
    stem: &str,
    log: &dyn Fn(&str),
) -> Result<(Vec<u8>, String), String> {
    let mut sink = Sink::Bytes(Vec::new());
    let (_n, ext) = download_direct_inner(video_id, quality, max_bytes, stem, log, &mut sink)?;
    match sink {
        Sink::Bytes(v) => Ok((v, ext)),
        Sink::File(..) => unreachable!(),
    }
}

/// Download a yt-dlp-resolved stream URL to a `.part` file for
/// the song cache (background caching of the fallback stream;
/// these URLs accept a generic UA + Range header, as proven in
/// earlier builds). Caller renames atomically on success.
pub fn download_stream_to_file(
    url: &str,
    part_path: &std::path::Path,
    max_bytes: u64,
) -> Result<u64, String> {
    let mut file = std::fs::File::create(part_path).map_err(|e| format!("cache file: {e}"))?;
    download_chunks(url, innertube::USER_AGENT, RangeMode::Header, max_bytes, &mut file)
}

/// Download a yt-dlp-resolved stream URL into memory (RAM cache).
pub fn download_stream_bytes(url: &str, max_bytes: u64) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    download_chunks(url, innertube::USER_AGENT, RangeMode::Header, max_bytes, &mut buf)?;
    Ok(buf)
}

/// Download a thumbnail image (bounded). Background threads only.
pub fn fetch_bytes(url: &str) -> Result<Vec<u8>, String> {
    let resp = agent()
        .get(url)
        .set("User-Agent", innertube::USER_AGENT)
        .call()
        .map_err(|e| format!("thumbnail: {}", ureq_label(&e)))?;
    let mut buf = Vec::new();
    resp.into_reader()
        .take(2 * 1024 * 1024)
        .read_to_end(&mut buf)
        .map_err(|e| format!("thumbnail: {}", sanitize(&e.to_string())))?;
    if buf.is_empty() {
        return Err("empty thumbnail".into());
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_urls_with_signature_and_ip() {
        let msg = "cache download: https://rr4---sn.example.googlevideo.com/videoplayback?ip=1.2.3.4&sig=SECRET&itag=140: status code 403";
        let out = sanitize(msg);
        assert!(!out.contains("googlevideo"), "{out}");
        assert!(!out.contains("SECRET"), "{out}");
        assert!(!out.contains("1.2.3.4"), "{out}");
        assert!(out.contains("403"), "{out}");
        assert_eq!(sanitize("plain error"), "plain error");
        assert_eq!(
            sanitize("see http://a.example/x and https://b.example/y done"),
            "see <url> and <url> done"
        );
    }

    #[test]
    fn ytdlp_gate_is_single_and_superseded_waiters_skip() {
        // Hold the gate, then a waiter whose song was skipped must
        // give up instead of spawning a second yt-dlp afterwards.
        let held = YTDLP_GATE.lock().unwrap();
        let err = resolve_stream_ytdlp(
            "dQw4w9WgXcQ",
            crate::quality::Quality::High,
            &|| false,
            &|_| {},
        )
        .unwrap_err();
        assert!(err.contains("superseded"), "{err}");
        drop(held);
    }

    #[test]
    fn player_vd_ttl() {
        assert!(player_vd_fresh(1000, 1000));
        assert!(player_vd_fresh(1000, 1000 + PLAYER_VD_TTL_SECS - 1));
        assert!(!player_vd_fresh(1000, 1000 + PLAYER_VD_TTL_SECS));
    }

    #[test]
    fn cpu_rate_units_are_hundredths_of_total_percent() {
        // Job Object CpuRate: 10000 = 100% of total system CPU.
        assert_eq!(cpu_rate_for_percent(20), 2000);
        assert_eq!(cpu_rate_for_percent(100), 10000);
        assert_eq!(cpu_rate_for_percent(1), 100);
        // Out-of-range inputs clamp into the valid 1..=10000 span.
        assert_eq!(cpu_rate_for_percent(0), 100);
        assert_eq!(cpu_rate_for_percent(250), 10000);
    }
}
